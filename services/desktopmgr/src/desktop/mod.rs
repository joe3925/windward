mod cursor;
mod output;

use self::cursor::Cursor;
use crate::input::{Seat, notify};
use crate::{DesktopManager, Frame, LOGIN_EXIT, PRESENTATION, WINDOW_EXIT};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::time::Duration;
use user_api::Handle;
use user_api::message::{Message, QueueConfig};
use user_api::object::Principal;
use user_api::user_types::object::QueueOwner;
use user_rt::Dispatcher;
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::Result;
use user_std::session::member;
use windward_protocol::input;
use windward_protocol::session::GRAY8_BITMAP;
use windward_protocol::window::{self, Bounds, Event};

pub(crate) const MAX_WINDOWS: usize = 256;

pub(crate) struct Bitmap {
    width: usize,
    height: usize,
    scale: usize,
    pixels: Vec<u8>,
}

impl Bitmap {
    fn decode(payload: &[u8]) -> Option<Self> {
        let (&[width, height, scale], pixels) = payload.split_first_chunk::<3>()?;
        if width == 0
            || height == 0
            || !(1..=4).contains(&scale)
            || pixels.len() != usize::from(width) * usize::from(height)
        {
            return None;
        }
        Some(Self {
            width: width.into(),
            height: height.into(),
            scale: scale.into(),
            pixels: pixels.to_vec(),
        })
    }
}

#[derive(Default)]
pub(crate) struct Desktop {
    pub windows: Vec<Window>,
    pub seat: Seat,
    pub redraw: bool,
    background: Option<Arc<Bitmap>>,
    cursor: Option<Cursor>,
}

pub(crate) struct Window {
    pub id: u64,
    pub pid: u64,
    pub bounds: Bounds,
    pub events: Handle,
    pub raw: Option<Subscription>,
    pub reset: bool,
    pub retry_at: Duration,
    bitmap: Option<Arc<Bitmap>>,
}

pub(crate) struct Subscription {
    pub queue: Handle,
    pub flags: u32,
    pub sequence: u64,
    pub reset: bool,
}

impl Desktop {
    pub fn window(&mut self, id: u64) -> Option<&mut Window> {
        self.windows.iter_mut().rev().find(|w| w.id == id)
    }

    fn remove(&mut self, pid: u64, id: Option<u64>) {
        self.windows
            .retain(|window| window.pid != pid || id.is_some_and(|id| id != window.id));
        self.redraw = true;
        if self
            .seat
            .focus
            .is_some_and(|id| !self.windows.iter().any(|window| window.id == id))
        {
            self.focus(None);
        }
        self.hover();
    }
}

impl DesktopManager {
    pub(crate) fn open_windows(
        dispatcher: &mut Dispatcher<Self>,
        key: u64,
        session: Option<NonZeroU64>,
    ) -> Result<()> {
        let config = QueueConfig {
            max_pending_messages: 32,
            max_pending_bytes: 262144,
            ..QueueConfig::new(128, 65536)
        };
        let windows = match session {
            Some(id) => Endpoint::WindowManager.publish(id.get(), Principal::Everyone, config)?,
            None => Endpoint::LoginDesktop.publish(
                0,
                Principal::Everyone,
                QueueConfig::new(128, 65536),
            )?,
        };
        dispatcher.on_queue(key, windows, move |manager, dispatcher, windows| {
            if dispatcher.service()?.inbox.peek()?.is_some()
                || dispatcher.queue(PRESENTATION)?.peek()?.is_some()
            {
                return Ok(());
            }
            let Some(d) = windows.peek()? else {
                return Ok(());
            };
            if d.sender == 0 || d.flags != 0 || d.count > 1 {
                windows.discard()?;
                return Ok(());
            }
            if d.kind == GRAY8_BITMAP && d.count == 0 {
                let valid = match session {
                    Some(id) => member(id.get(), d.sender).unwrap_or(false),
                    None => match Endpoint::Login.open(0) {
                        Ok(login) => {
                            manager.watch_owner(dispatcher, LOGIN_EXIT, &login, d.sender)?
                        }
                        Err(_) => false,
                    },
                };
                let Some(message) = windows.receive()? else {
                    return Ok(());
                };
                if valid && let Some(bitmap) = Bitmap::decode(message.payload()) {
                    match session {
                        Some(id) => {
                            if let Some(desktop) = manager.desktops.lock().sessions.get_mut(&id) {
                                desktop.background = Some(Arc::new(bitmap));
                                desktop.redraw = true;
                            }
                        }
                        None => {
                            manager.desktops.lock().login.background = Some(Arc::new(bitmap));
                            for output in manager.outputs.values_mut() {
                                if output.session.is_none()
                                    && let Frame::Presented(mode) = output.frame
                                {
                                    output.frame = Frame::Ready(mode);
                                }
                            }
                        }
                    }
                }
                return Ok(());
            }
            let Some(session) = session else {
                windows.discard()?;
                return Ok(());
            };
            if d.count != u16::from(matches!(d.kind, window::CREATE | input::SUBSCRIBE)) {
                windows.discard()?;
                return Ok(());
            }
            let pending = windows.receive();
            if pending.is_err() {
                drop(pending);
                windows.discard()?;
                return Ok(());
            }
            let Some(mut message) = pending? else {
                return Ok(());
            };
            let queue = message.attachments[0].take();
            if queue.as_ref().is_some_and(|q| {
                !q.query::<QueueOwner>()
                    .is_ok_and(|owner| owner.pid == d.sender)
            }) {
                return Ok(());
            }
            let data = message.payload();
            if d.kind == window::CREATE {
                let Some(events) = queue else {
                    return Ok(());
                };
                let Some(bounds) = data.try_into().ok().map(Bounds::from_le_bytes) else {
                    return Ok(());
                };
                if d.sender >= WINDOW_EXIT - 2
                    || bounds.width == 0
                    || bounds.height == 0
                    || bounds.width > i32::MAX as u32
                    || bounds.height > i32::MAX as u32
                    || manager
                        .desktops
                        .lock()
                        .sessions
                        .values()
                        .map(|s| s.windows.len())
                        .sum::<usize>()
                        >= MAX_WINDOWS
                    || !member(session.get(), d.sender).unwrap_or(false)
                {
                    let _ =
                        Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?.try_send(&events);
                    return Ok(());
                }
                let id = manager.next_window + 1;
                if id >= WINDOW_EXIT - 2 {
                    return Ok(());
                }
                manager.next_window = id;
                let pid = d.sender;
                let desks = manager.desktops.lock();
                let Some(desktop) = desks.sessions.get(&session) else {
                    return Ok(());
                };
                let first = !desktop.windows.iter().any(|window| window.pid == pid);
                drop(desks);
                if first {
                    let Ok(process) = open_process(pid) else {
                        let _ = Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?
                            .try_send(&events);
                        return Ok(());
                    };
                    if dispatcher
                        .on_process(WINDOW_EXIT + pid, &process, move |manager, _, _| {
                            if let Some(desktop) =
                                manager.desktops.lock().sessions.get_mut(&session)
                            {
                                desktop.remove(pid, None);
                            }
                            Ok(())
                        })
                        .is_err()
                    {
                        let _ = Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?
                            .try_send(&events);
                        return Ok(());
                    }
                }
                let mut desks = manager.desktops.lock();
                let Some(desktop) = desks.sessions.get_mut(&session) else {
                    return Ok(());
                };
                if Message::new(window::CREATED, &id.to_le_bytes(), &[])?
                    .try_send(&events)
                    .is_err()
                {
                    drop(desks);
                    if first {
                        dispatcher.cancel(WINDOW_EXIT + pid)?;
                    }
                    return Ok(());
                }
                desktop.windows.push(Window {
                    id,
                    pid: d.sender,
                    bounds,
                    events,
                    raw: None,
                    reset: false,
                    retry_at: Duration::ZERO,
                    bitmap: None,
                });
                desktop.redraw = true;
                if desktop.seat.focus.is_none() {
                    desktop.focus(None);
                }
                desktop.hover();
                return Ok(());
            }
            let Some((id, body)) = data.split_first_chunk::<8>() else {
                return Ok(());
            };
            let id = u64::from_le_bytes(*id);
            let bitmap = if d.kind == window::BITMAP {
                Bitmap::decode(body).map(Arc::new)
            } else {
                None
            };
            if d.kind == input::SUBSCRIBE && !member(session.get(), d.sender).unwrap_or(false) {
                if let Some(queue) = queue {
                    let _ = Message::new(input::REJECTED, &[], &[])?.try_send(&queue);
                }
                return Ok(());
            }
            let mut desks = manager.desktops.lock();
            let Some(desktop) = desks.sessions.get_mut(&session) else {
                return Ok(());
            };
            if matches!(d.kind, input::SUBSCRIBE | input::UNSUBSCRIBE) {
                desktop.flush_motion();
            }
            let focused = desktop.seat.focus == Some(id);
            let Some(window) = desktop.window(id).filter(|window| window.pid == d.sender) else {
                if let Some(queue) = queue {
                    let _ = Message::new(input::REJECTED, &[], &[])?.try_send(&queue);
                }
                return Ok(());
            };
            match d.kind {
                window::DESTROY if body.is_empty() => {
                    desktop.remove(d.sender, Some(id));
                    if !desktop.windows.iter().any(|window| window.pid == d.sender) {
                        drop(desks);
                        dispatcher.cancel(WINDOW_EXIT + d.sender)?;
                    }
                }
                window::CAPTURE if body.is_empty() && focused => {
                    desktop.seat.capture = true;
                    desktop.hover();
                }
                window::RELEASE if body.is_empty() && focused => {
                    desktop.seat.capture = false;
                    desktop.hover();
                }
                window::BITMAP => {
                    if let Some(bitmap) = bitmap {
                        window.bitmap = Some(bitmap);
                        desktop.redraw = true;
                    }
                }
                input::SUBSCRIBE => {
                    let Some(queue) = queue else {
                        return Ok(());
                    };
                    let flags = body.try_into().ok().map(u32::from_le_bytes).unwrap_or(0);
                    if window.raw.is_some() || !input::valid_subscription(flags) {
                        let _ = Message::new(input::REJECTED, &[], &[])?.try_send(&queue);
                    } else if Message::new(input::SUBSCRIBED, &[], &[])?
                        .try_send(&queue)
                        .is_ok()
                    {
                        window.raw = Some(Subscription {
                            queue,
                            flags,
                            sequence: 0,
                            reset: false,
                        });
                        if focused {
                            window.event(Event::InputReset);
                            desktop.seat.keyboard.cancel_repeat();
                            desktop.hover();
                            if flags & input::EXCLUSIVE_POINTER != 0 {
                                notify(&manager.input_wake)?;
                            }
                        }
                    }
                }
                input::UNSUBSCRIBE if body.is_empty() => {
                    let exclusive = window
                        .raw
                        .take()
                        .is_some_and(|raw| raw.flags & input::EXCLUSIVE_POINTER != 0);
                    if focused {
                        window.event(Event::InputReset);
                        desktop.hover();
                        if exclusive {
                            notify(&manager.input_wake)?;
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })
    }
}
