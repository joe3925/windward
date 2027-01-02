use crate::{Display, WRITER_BASE};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::time::Duration;
use user_api::io::BlockingQueue;
use user_api::memory::Section;
use user_api::message::Message;
use user_api::{Error, Handle};
use user_rt::Dispatcher;
use user_std::graphics::{
    Adapter, HEADLESS, ImageDesc, MONITOR_ACTIVE, MONITOR_CONNECTED, ModeTiming, enumerate,
};
use user_std::log;
use user_std::process::open_process;
use user_std::service::Result;
use windward_protocol::display;

pub const MAX_OUTPUTS: usize = 64;

pub struct Activation {
    pub desktop: u64,
    pub session: u64,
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
    pub image: Option<ImageDesc>,
    pub slots: u32,
    pub capture: Option<(Duration, u64, bool, Handle)>,
    pub raw: Option<Section>,
    pub raw_mapped: bool,
    pub visible: bool,
}

pub struct Output {
    pub mode: ModeTiming,
    pub mode_index: u32,
    pub adapter: Adapter,
    pub active: Option<Writer>,
    pub pending: Option<(Duration, Activation)>,
    id: u64,
}

impl Output {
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
        }
        self.adapter.clear()
    }

    pub fn finish_switch(&mut self, dispatcher: &mut Dispatcher<Display>) -> Result<()> {
        let next = self.pending.take();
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
            return self.adapter.clear();
        }
        self.active = Some(Writer {
            activation,
            notifications: None,
            image: None,
            slots: 0,
            capture: None,
            raw: None,
            raw_mapped: false,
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
    fallback: Option<u64>,
}

impl Displays {
    pub fn refresh(
        &mut self,
        io: &mut BlockingQueue,
        dispatcher: &mut Dispatcher<Display>,
    ) -> Result<()> {
        let (mut inventory, mut outputs) = enumerate(io)?;
        if !outputs
            .iter()
            .any(|o| o.record.flags & MONITOR_CONNECTED != 0)
        {
            if let Some(headless) = outputs.iter().find(|o| o.record.flags & HEADLESS != 0) {
                Adapter::open(headless)?.connect(true)?;
                self.fallback = Some(headless.record.id);
                (inventory, outputs) = enumerate(io)?;
            }
        } else if let Some(id) = self.fallback
            && outputs
                .iter()
                .any(|o| o.record.id != id && o.record.flags & MONITOR_CONNECTED != 0)
        {
            if let Some(headless) = outputs
                .iter()
                .find(|o| o.record.id == id && o.record.flags & HEADLESS != 0)
            {
                Adapter::open(headless)?.connect(false)?;
                (inventory, outputs) = enumerate(io)?;
            }
            self.fallback = None;
        }
        self.inventory = inventory;
        self.connected.clear();
        let mut active = BTreeMap::new();
        for info in outputs {
            let record = info.record;
            if record.flags & MONITOR_CONNECTED == 0 || info.modes.is_empty() {
                continue;
            }
            if record.id > u64::MAX - WRITER_BASE - 2 {
                return Err(Error::InvalidData.into());
            }
            if record.flags & MONITOR_ACTIVE == 0 {
                if let Ok(mut adapter) = Adapter::open(&info) {
                    let _ = adapter.commit(record.current.min(record.mode_count - 1), 0, &[]);
                }
                continue;
            }
            let mode = *info
                .modes
                .get(record.current as usize)
                .ok_or(Error::InvalidData)?;
            active.insert(record.id, (info, mode));
        }
        self.outputs.retain(|id, output| {
            if active.get(id).is_some_and(|(info, mode)| {
                info.record.generation == output.adapter.caps.generation && *mode == output.mode
            }) {
                return true;
            }
            let _ = output.revoke(dispatcher);
            false
        });
        for (id, (info, mode)) in active {
            if self.outputs.len() >= MAX_OUTPUTS || self.outputs.contains_key(&id) {
                continue;
            }
            let Ok(mut adapter) = Adapter::open(&info) else {
                continue;
            };
            if adapter.clear().is_ok() {
                log!("display: output {id} {}x{}", mode.width, mode.height);
                self.outputs.insert(
                    id,
                    Output {
                        id,
                        mode,
                        mode_index: info.record.current,
                        adapter,
                        active: None,
                        pending: None,
                    },
                );
            }
        }
        self.connected.extend(self.outputs.keys().copied());
        Ok(())
    }

    pub fn invalidate(&mut self, dispatcher: &mut Dispatcher<Display>) {
        self.lock(dispatcher);
        self.outputs.clear();
        self.connected.clear();
        self.inventory.clear();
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
