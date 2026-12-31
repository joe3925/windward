use crate::{Display, WRITER_BASE};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ptr::write_volatile;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use user_api::io::{BlockingQueue, ioctl};
use user_api::memory::{Protection, Section, View};
use user_api::message::Message;
use user_api::object::{ObjectRights, ObjectTag};
use user_api::user_types::device::display::{
    DisplayMode, IOCTL_MONITOR_ACQUIRE, IOCTL_MONITOR_CONFIGURE, IOCTL_MONITOR_LIST,
    MONITOR_ACTIVE, MONITOR_CONNECTED, MONITOR_INTERFACE, MonitorAcquire, MonitorConfigure,
    MonitorRecord,
};
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::DeviceInfo;
use user_api::user_types::status::{CommonErr, SyscallError};
use user_api::{Error, Handle};
use user_rt::Dispatcher;
use user_std::log;
use user_std::object::monitor_path;
use user_std::process::open_process;
use user_std::service::Result;
use windward_protocol::display;

pub const MAX_OUTPUTS: usize = 64;

fn take<const N: usize>(records: &mut &[u8]) -> Result<[u8; N]> {
    let (bytes, rest) = records.split_first_chunk().ok_or(Error::InvalidData)?;
    *records = rest;
    Ok(*bytes)
}

pub struct Activation {
    pub desktop: u64,
    pub fullscreen: u64,
    pub token: [u8; 16],
    pub request: u64,
    pub manager: Handle,
}

impl Activation {
    pub fn writer(&self) -> u64 {
        if self.fullscreen == 0 {
            self.desktop
        } else {
            self.fullscreen
        }
    }

    pub fn notify(&self, kind: u32) -> bool {
        let mut response = [0; 24];
        response[..16].copy_from_slice(&self.token);
        response[16..].copy_from_slice(&self.request.to_le_bytes());
        Message::new(kind, &response, &[])
            .and_then(|message| message.send(&self.manager))
            .is_ok()
    }
}

pub struct Writer {
    pub activation: Activation,
    pub notifications: Option<Handle>,
    pub desktop_input: Option<Handle>,
    pub view: Option<Handle>,
    pub visible: bool,
}

pub struct Output {
    pub mode: DisplayMode,
    pub scanout: Section,
    pub active: Option<Writer>,
    pub pending: Option<(Duration, Activation)>,
    id: u64,
    clear_view: View,
}

impl Output {
    fn clear(&self) -> Result<()> {
        let view = &self.clear_view;
        let bytes = self.scanout.map(view.handle(), Protection::ReadWrite)?;
        if bytes != view.size() {
            self.scanout.unmap(view.handle())?;
            return Err(Error::InvalidData.into());
        }
        let pixels = view.as_ptr().cast::<u64>();
        for offset in 0..bytes / size_of::<u64>() {
            unsafe { write_volatile(pixels.add(offset), 0) };
        }
        fence(Ordering::SeqCst);
        self.scanout.unmap(view.handle())?;
        Ok(())
    }

    pub fn revoke(&mut self, dispatcher: &mut Dispatcher<Display>) -> Result<()> {
        if let Some((_, displaced)) = self.pending.take() {
            displaced.notify(display::LOST);
        }
        if let Some(writer) = self.active.take() {
            if let Some(queue) = writer.notifications.as_ref() {
                let _ = Message::new(display::LOST, &writer.activation.token, &[])?.send(queue);
            }
            writer.activation.notify(display::LOST);
            dispatcher.cancel(WRITER_BASE + self.id)?;
            if let Some(view) = writer.view {
                self.scanout.unmap(&view)?;
            }
        }
        self.clear()
    }

    pub fn finish_switch(&mut self, dispatcher: &mut Dispatcher<Display>) -> Result<()> {
        let next = self.pending.take();
        let desktop_input = match (&next, &mut self.active) {
            (Some((_, next)), Some(current))
                if next.fullscreen != 0 && next.desktop == current.activation.desktop =>
            {
                if current.activation.fullscreen == 0 {
                    current.notifications.take()
                } else {
                    current.desktop_input.take()
                }
            }
            _ => None,
        };
        if let Err(error) = self.revoke(dispatcher) {
            if let Some((_, activation)) = next {
                activation.notify(display::LOST);
            }
            return Err(error);
        }
        let Some((_, activation)) = next else {
            return Ok(());
        };
        if activation.desktop == 0 {
            activation.notify(display::CLEARED);
            return Ok(());
        }
        let Ok(program) = open_process(activation.writer()) else {
            activation.notify(display::LOST);
            return Ok(());
        };
        let id = self.id;
        dispatcher.on_process(WRITER_BASE + id, &program, move |state, dispatcher, _| {
            state.displays.finish_switch(id, dispatcher);
            Ok(())
        })?;
        if !activation.notify(display::CLEARED) {
            dispatcher.cancel(WRITER_BASE + self.id)?;
            return Ok(());
        }
        self.active = Some(Writer {
            activation,
            notifications: None,
            desktop_input,
            view: None,
            visible: false,
        });
        Ok(())
    }
}

#[derive(Default)]
pub struct Displays {
    pub outputs: BTreeMap<u64, Output>,
    pub connected: BTreeSet<u64>,
    pub inventory: Vec<u8>,
    device: Option<Handle>,
    device_seen: bool,
}

impl Displays {
    pub fn refresh(
        &mut self,
        io: &mut BlockingQueue,
        dispatcher: &mut Dispatcher<Display>,
    ) -> Result<()> {
        if self.device.is_none() {
            let device = match Handle::open(
                &monitor_path()?,
                ObjectTag::Device,
                ObjectRights::OBSERVE | ObjectRights::CONFIGURE | ObjectRights::ACQUIRE_MEMORY,
            ) {
                Ok(device) => device,
                Err(Error::Syscall(SyscallError::Common(CommonErr::InvalidHandle, 0)))
                    if !self.device_seen =>
                {
                    self.inventory.resize(4, 0);
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            self.device_seen = true;
            if device.query::<DeviceInfo>()?.interface_id.as_str() != MONITOR_INTERFACE {
                return Err(Error::InvalidData.into());
            }
            self.device = Some(device);
        }
        let device = self.device.as_ref().ok_or(Error::Closed)?;
        self.inventory.resize(
            self.inventory
                .capacity()
                .clamp(4096, MAX_MESSAGE_BYTES as usize),
            0,
        );
        let (used, _) = loop {
            match ioctl(io, device, IOCTL_MONITOR_LIST, &[], &mut self.inventory) {
                Err(Error::BufferTooSmall(n))
                    if n > self.inventory.len() && n <= MAX_MESSAGE_BYTES as usize =>
                {
                    self.inventory.resize(n, 0);
                }
                result => break result?,
            }
        };
        self.inventory.truncate(used);
        let mut records = self.inventory.as_slice();
        let count = u32::from_le_bytes(take(&mut records)?);
        let mut modes = BTreeMap::new();
        self.connected.clear();
        for _ in 0..count {
            let record = MonitorRecord::from_le_bytes(take(&mut records)?);
            let _ = records
                .split_off(..record.path_len as usize)
                .ok_or(Error::InvalidData)?;
            let length = (record.mode_count as usize)
                .checked_mul(DisplayMode::SIZE)
                .ok_or(Error::Overflow)?;
            let list = records.split_off(..length).ok_or(Error::InvalidData)?;
            if record.flags & MONITOR_CONNECTED == 0 {
                continue;
            }
            if !self.connected.insert(record.id) {
                return Err(Error::InvalidData.into());
            }
            if record.mode_count == 0 {
                continue;
            }
            if record.flags & MONITOR_ACTIVE == 0 {
                let config = MonitorConfigure {
                    id: record.id,
                    mode: if record.current < record.mode_count {
                        record.current
                    } else {
                        0
                    },
                    active: 1,
                };
                let _ = ioctl(
                    io,
                    device,
                    IOCTL_MONITOR_CONFIGURE,
                    &config.to_le_bytes(),
                    &mut [],
                );
                continue;
            }
            let Some(bytes) = list
                .as_chunks::<{ DisplayMode::SIZE }>()
                .0
                .get(record.current as usize)
            else {
                return Err(Error::InvalidData.into());
            };
            let mode = DisplayMode::from_le_bytes(*bytes);
            if mode.size == 0
                || mode.size > isize::MAX as u64
                || !mode.size.is_multiple_of(8)
                || u64::from(mode.height) * u64::from(mode.pitch) > mode.size
                || u64::from(mode.width) * u64::from(mode.bytes_per_pixel) > u64::from(mode.pitch)
                || record.id > u64::MAX - WRITER_BASE - 2
                || modes.insert(record.id, mode).is_some()
            {
                return Err(Error::InvalidData.into());
            }
        }
        if !records.is_empty() {
            return Err(Error::InvalidData.into());
        }
        self.outputs.retain(|id, output| {
            if modes.get(id) == Some(&output.mode) {
                return true;
            }
            let _ = output.revoke(dispatcher);
            false
        });
        for (id, mode) in modes {
            if self.outputs.len() == MAX_OUTPUTS || self.outputs.contains_key(&id) {
                continue;
            }
            let request = MonitorAcquire { id }.to_le_bytes();
            let Ok((_, Some(scanout))) =
                ioctl(io, device, IOCTL_MONITOR_ACQUIRE, &request, &mut [])
            else {
                continue;
            };
            let output = Output {
                id,
                mode,
                scanout,
                clear_view: View::reserve(mode.size as usize)?,
                active: None,
                pending: None,
            };
            if output.clear().is_ok() {
                log!("display: output {id} {}x{}", mode.width, mode.height);
                self.outputs.insert(id, output);
            }
        }
        Ok(())
    }

    pub fn invalidate(&mut self, dispatcher: &mut Dispatcher<Display>) {
        self.lock(dispatcher);
        self.outputs.clear();
        self.connected.clear();
        self.inventory.clear();
        self.device = None;
    }

    pub fn lock(&mut self, dispatcher: &mut Dispatcher<Display>) {
        self.outputs
            .retain(|_, output| output.revoke(dispatcher).is_ok());
    }

    pub fn finish_switch(&mut self, id: u64, dispatcher: &mut Dispatcher<Display>) {
        if let Some(output) = self.outputs.get_mut(&id)
            && let Err(error) = output.finish_switch(dispatcher)
        {
            log!("display: output {id} unavailable ({error})");
            self.outputs.remove(&id);
        }
    }
}
