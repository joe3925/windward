#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

use alloc::collections::{BTreeMap, btree_map::Entry};
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::ptr::write_volatile;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use user_api::Handle;
use user_api::memory::View;
use user_api::message::{Grant, Message, MessageQueue};
use user_api::object::Principal;
use user_api::user_types::device::display::DisplayMode;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::ipc::{Packet, words};
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent};
use user_std::session::member;
use windward_protocol::display;
use windward_protocol::session::{
    ACTIVATE, CLOSE_DESKTOP, CREATE_DESKTOP, DESKTOP_CLOSED, DESKTOP_READY, GRAY8_BITMAP,
    MAX_DESKTOPS,
};

user_rt::service_entry!(run);

const DISPLAY_EXIT: u64 = 3;
const MANAGER_EXIT: u64 = 4;
const LOGIN_EXIT: u64 = 5;
const CONTROL: u64 = 6;
const PRESENTATION: u64 = 7;
const WINDOWS: u64 = 8;

struct Bitmap {
    width: usize,
    height: usize,
    scale: usize,
    pixels: Vec<u8>,
}

struct Output {
    session: Option<NonZeroU64>,
    generation: u64,
    token: [u8; 16],
    presentation: Handle,
    frame: Frame,
    view: Option<View>,
}

enum Frame {
    Connecting,
    Waiting(DisplayMode),
    Mapping(DisplayMode),
    Ready(DisplayMode),
    Presented(DisplayMode),
}

#[derive(Default)]
struct DesktopManager {
    outputs: BTreeMap<u64, Output>,
    desktops: BTreeMap<NonZeroU64, Option<Bitmap>>,
    login: Option<Bitmap>,
    display_pid: u64,
    manager_pid: u64,
    login_pid: u64,
}

fn run(_startup: Startup<'_>, service: Service) -> Result<()> {
    let mut dispatcher = Dispatcher::<DesktopManager>::new(MAX_DESKTOPS + WINDOWS as usize)?;
    let replies = MessageQueue::create(128, 8192)?;
    let control = Endpoint::DesktopControl.publish(0, Principal::Everyone)?;
    dispatcher.on_queue(PRESENTATION, replies, DesktopManager::presentation)?;
    dispatcher.on_message(CONTROL, control, DesktopManager::control)?;
    DesktopManager::open_windows(&mut dispatcher, WINDOWS, None)?;
    dispatcher.on_service(service, |_, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            dispatcher.stop();
        }
        Ok(())
    })?;
    dispatcher.before_wait(DesktopManager::render);
    dispatcher.spawn(DesktopManager::default())?;
    Ok(())
}

impl DesktopManager {
    fn watch_owner(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        key: u64,
        queue: &Handle,
        pid: u64,
    ) -> Result<bool> {
        if pid == 0
            || !queue
                .query::<QueueOwner>()
                .is_ok_and(|owner| owner.pid == pid)
        {
            return Ok(false);
        }
        let current = match key {
            DISPLAY_EXIT => self.display_pid,
            MANAGER_EXIT => self.manager_pid,
            LOGIN_EXIT => self.login_pid,
            _ => unreachable!(),
        };
        if current == pid {
            return Ok(true);
        }
        let Ok(process) = open_process(pid) else {
            return Ok(false);
        };
        if current != 0 {
            dispatcher.cancel(key)?;
        }
        dispatcher.on_process(key, &process, move |manager, dispatcher, _| {
            manager.replace_owner(dispatcher, key, 0)
        })?;
        self.replace_owner(dispatcher, key, pid)?;
        Ok(true)
    }

    fn replace_owner(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        key: u64,
        pid: u64,
    ) -> Result<()> {
        match key {
            DISPLAY_EXIT => {
                self.outputs.clear();
                self.display_pid = pid;
            }
            MANAGER_EXIT => {
                self.outputs.clear();
                for id in self.desktops.keys() {
                    dispatcher.cancel(WINDOWS + id.get())?;
                }
                self.desktops.clear();
                self.manager_pid = pid;
            }
            LOGIN_EXIT => {
                self.login = None;
                if self.login_pid != 0 {
                    self.outputs.retain(|_, output| output.session.is_some());
                }
                self.login_pid = pid;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn control(&mut self, dispatcher: &mut Dispatcher<Self>, packet: Packet) -> Result<()> {
        if packet.attachment.is_some()
            || !matches!(packet.kind, CREATE_DESKTOP | CLOSE_DESKTOP | ACTIVATE)
        {
            return Ok(());
        }
        let Ok(control) = Endpoint::SessionControl.open(0) else {
            return Ok(());
        };
        if !self.watch_owner(dispatcher, MANAGER_EXIT, &control, packet.sender)? {
            return Ok(());
        }
        match packet.kind {
            CREATE_DESKTOP | CLOSE_DESKTOP => {
                let Some([id]) = words(&packet.data) else {
                    return Ok(());
                };
                let Some(key) = WINDOWS.checked_add(id) else {
                    return Ok(());
                };
                let Some(session) = NonZeroU64::new(id) else {
                    return Ok(());
                };
                let reply = if packet.kind == CREATE_DESKTOP {
                    let full = self.desktops.len() >= MAX_DESKTOPS;
                    if let Entry::Vacant(entry) = self.desktops.entry(session) {
                        if full || Self::open_windows(dispatcher, key, Some(session)).is_err() {
                            return Ok(());
                        }
                        entry.insert(None);
                    }
                    DESKTOP_READY
                } else {
                    dispatcher.cancel(key)?;
                    self.outputs
                        .retain(|_, output| output.session != Some(session));
                    self.desktops.remove(&session);
                    DESKTOP_CLOSED
                };
                let _ = Message::new(reply, &packet.data, &[])?.send(&control);
            }
            ACTIVATE => {
                let Some([id, generation, pid, session]) = words(&packet.data) else {
                    return Ok(());
                };
                let session = NonZeroU64::new(session);
                if pid == 0
                    || generation == 0
                    || session.is_some_and(|s| !self.desktops.contains_key(&s))
                {
                    return Ok(());
                }
                let Ok(presentation) = Endpoint::DisplayPresentation.open(0) else {
                    return Ok(());
                };
                if !self.watch_owner(dispatcher, DISPLAY_EXIT, &presentation, pid)?
                    || self
                        .outputs
                        .get(&id)
                        .is_some_and(|current| generation <= current.generation)
                {
                    return Ok(());
                }
                let token: [u8; 16] = packet.data[..16].try_into()?;
                let grant = [Grant::queue(dispatcher.queue(PRESENTATION)?.handle())];
                if Message::new(display::CONNECT, &token, &grant)?
                    .send(&presentation)
                    .is_ok()
                {
                    self.outputs.insert(
                        id,
                        Output {
                            session,
                            generation,
                            token,
                            presentation,
                            frame: Frame::Connecting,
                            view: None,
                        },
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn open_windows(
        dispatcher: &mut Dispatcher<Self>,
        key: u64,
        session: Option<NonZeroU64>,
    ) -> Result<()> {
        let windows = match session {
            Some(id) => Endpoint::WindowManager.publish(id.get(), Principal::Everyone)?,
            None => Endpoint::LoginDesktop.publish(0, Principal::Everyone)?,
        };
        dispatcher.on_queue(key, windows, move |manager, dispatcher, windows| {
            if dispatcher.service()?.inbox.peek()?.is_some()
                || dispatcher.queue(PRESENTATION)?.peek()?.is_some()
            {
                return Ok(());
            }
            if let Some(d) = windows.peek()?
                && d.kind == GRAY8_BITMAP
                && d.flags == 0
                && d.count == 0
                && (4..=3 + 255 * 255).contains(&d.length)
                && match session {
                    Some(id) => member(id.get(), d.sender).unwrap_or(false),
                    None => match Endpoint::Login.open(0) {
                        Ok(login) => {
                            manager.watch_owner(dispatcher, LOGIN_EXIT, &login, d.sender)?
                        }
                        Err(_) => false,
                    },
                }
            {
                let target = match session {
                    Some(id) => manager.desktops.get_mut(&id).ok_or("missing desktop")?,
                    None => &mut manager.login,
                };
                let message = windows.receive()?.ok_or("missing bitmap")?;
                if let Some((&[width, height, scale], pixels)) =
                    message.payload().split_first_chunk::<3>()
                    && width != 0
                    && height != 0
                    && (1..=4).contains(&scale)
                    && pixels.len() == usize::from(width) * usize::from(height)
                {
                    *target = Some(Bitmap {
                        width: usize::from(width),
                        height: usize::from(height),
                        scale: usize::from(scale),
                        pixels: pixels.to_vec(),
                    });
                    for output in manager.outputs.values_mut() {
                        if output.session == session
                            && let Frame::Presented(mode) = output.frame
                        {
                            output.frame = Frame::Ready(mode);
                        }
                    }
                }
            } else {
                windows.discard()?;
            }
            Ok(())
        })
    }

    fn presentation(
        &mut self,
        _dispatcher: &mut Dispatcher<Self>,
        replies: &mut MessageQueue,
    ) -> Result<()> {
        while let Some(message) = replies.receive()? {
            let desc = message.descriptor();
            if self.display_pid == 0
                || desc.sender != self.display_pid
                || desc.count != 0
                || desc.flags != 0
            {
                continue;
            }
            let Some((token, data)) = message.payload().split_first_chunk::<16>() else {
                continue;
            };
            let id = u64::from_le_bytes(token[..8].try_into()?);
            let Some(output) = self
                .outputs
                .get_mut(&id)
                .filter(|output| output.token == *token)
            else {
                if desc.kind == display::STOP
                    && data.is_empty()
                    && let Ok(presentation) = Endpoint::DisplayPresentation.open(0)
                {
                    let _ = Message::new(display::STOPPED, token, &[])?.send(&presentation);
                }
                continue;
            };
            match desc.kind {
                display::STOP | display::LOST if data.is_empty() => {
                    output.view = None;
                    if desc.kind == display::STOP {
                        let _ = Message::new(display::STOPPED, &output.token, &[])?
                            .send(&output.presentation);
                    }
                    self.outputs.remove(&id);
                }
                display::MODE
                    if matches!(output.frame, Frame::Connecting)
                        && data.len() == DisplayMode::SIZE =>
                {
                    let mode = DisplayMode::from_le_bytes(data.try_into()?);
                    if mode.width != 0
                        && mode.height != 0
                        && (1..=4).contains(&mode.bytes_per_pixel)
                        && mode.size <= isize::MAX as u64
                        && u64::from(mode.width) * u64::from(mode.bytes_per_pixel)
                            <= u64::from(mode.pitch)
                        && u64::from(mode.height) * u64::from(mode.pitch) <= mode.size
                    {
                        output.frame = Frame::Waiting(mode);
                    }
                }
                display::MAPPED if data.is_empty() => {
                    if let Frame::Mapping(mode) = output.frame {
                        output.frame = Frame::Ready(mode);
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn render(&mut self, dispatcher: &mut Dispatcher<Self>) -> Result<Option<Duration>> {
        let service = dispatcher.service()?;
        let replies = dispatcher.queue(PRESENTATION)?;
        for output in self.outputs.values_mut() {
            if service.inbox.peek()?.is_some() || replies.peek()?.is_some() {
                break;
            }
            let bitmap = match output.session {
                Some(id) => {
                    let Some(bitmap) = self.desktops.get(&id) else {
                        continue;
                    };
                    bitmap.as_ref()
                }
                None => {
                    let Some(bitmap) = self.login.as_ref() else {
                        continue;
                    };
                    Some(bitmap)
                }
            };
            if let Frame::Waiting(mode) = output.frame {
                let view = View::reserve(mode.size as usize)?;
                let grant = [Grant::view(view.handle())];
                if Message::new(display::MAP, &output.token, &grant)?
                    .send(&output.presentation)
                    .is_ok()
                {
                    output.view = Some(view);
                    output.frame = Frame::Mapping(mode);
                }
                continue;
            }
            let (Frame::Ready(mode), Some(view)) = (&output.frame, &output.view) else {
                continue;
            };
            if let Some(bitmap) = bitmap {
                let scale = bitmap
                    .scale
                    .min(mode.width as usize / bitmap.width)
                    .min(mode.height as usize / bitmap.height);
                let left = (mode.width as usize - bitmap.width * scale) / 2;
                let top = (mode.height as usize - bitmap.height * scale) / 2;
                let bpp = mode.bytes_per_pixel as usize;
                for y in 0..bitmap.height * scale {
                    let row = (top + y) * mode.pitch as usize + left * bpp;
                    for x in 0..bitmap.width * scale {
                        let color = bitmap.pixels[(y / scale) * bitmap.width + x / scale];
                        let offset = row + x * bpp;
                        for component in 0..bpp.min(3) {
                            unsafe { write_volatile(view.as_ptr().add(offset + component), color) };
                        }
                    }
                }
            }
            fence(Ordering::SeqCst);
            output.frame = Frame::Presented(*mode);
            let _ = Message::new(display::FRAME, &output.token, &[])?.send(&output.presentation);
        }
        Ok(None)
    }
}
