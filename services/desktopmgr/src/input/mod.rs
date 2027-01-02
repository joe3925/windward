mod delivery;
pub(crate) mod keyboard;
pub(crate) mod stream;

use self::keyboard::Keyboard;
use crate::DesktopManager;
use crate::desktop::Desktop;
use core::num::NonZeroU64;
use core::time::Duration;
use user_api::message::Message;
use user_api::user_types::device::input::InputState;
use user_api::user_types::status::{MsgErr, SyscallError};
use user_api::{Error, Handle};
use user_std::service::Result;
use windward_protocol::input::EXCLUSIVE_POINTER;
use windward_protocol::window::{Bounds, Event, WindowRole};

pub(crate) struct Binding {
    pub session: Option<NonZeroU64>,
    pub token: [u8; 16],
    pub started: bool,
    pub fullscreen: u64,
}

#[derive(Default)]
pub(crate) struct Seat {
    pub login_input: Option<(Handle, [u8; 16])>,
    pub keyboard: Keyboard,
    pub pointer: (i32, i32),
    pub pointer_max: (i32, i32),
    pub focus: Option<u64>,
    pub capture: bool,
    hover: Option<u64>,
    pub active: bool,
    pub fullscreen: u64,
    state: Option<InputState>,
    blocked: [u64; 4],
    masked_keys: [u64; 4],
    masked_buttons: u32,
    pub drag: Option<u64>,
    pub interaction: Option<(u64, u8, (i32, i32), Bounds)>,
    motion: Option<(u64, i32, i32)>,
    motion_at: Duration,
}

impl Desktop {
    pub(crate) fn exclusive(&self) -> bool {
        self.seat.focus.is_some_and(|id| {
            self.windows
                .iter()
                .rev()
                .any(|w| w.id == id && w.flags() & EXCLUSIVE_POINTER != 0)
        })
    }

    pub(crate) fn flush_motion(&mut self) {
        if let Some((id, x, y)) = self.seat.motion.take()
            && let Some(window) = self.window(id)
        {
            window.event(Event::PointerMoved { x, y });
        }
    }

    pub(crate) fn focus(&mut self, target: Option<u64>) {
        let next = if !self.seat.active {
            None
        } else if self.seat.fullscreen != 0 {
            self.windows
                .iter()
                .rev()
                .find(|w| {
                    target.is_none_or(|id| id == w.id)
                        && self.direct.as_ref().is_some_and(|d| d.window == w.id)
                        && w.pid == self.seat.fullscreen
                        && !w.minimized
                        && w.role == WindowRole::Application
                })
                .map(|w| w.id)
        } else {
            target.or_else(|| {
                self.windows
                    .iter()
                    .rev()
                    .find(|w| !w.minimized && w.role == WindowRole::Application)
                    .map(|w| w.id)
            })
        };
        if self.seat.focus == next {
            return;
        }
        self.flush_motion();
        if let Some(prev) = self.seat.focus
            && let Some(window) = self.window(prev)
        {
            window.reset_input();
            window.event(Event::FocusLost);
        }
        self.seat.focus = next;
        self.seat.capture = false;
        self.seat.drag = None;
        self.seat.interaction = None;
        self.seat.keyboard.reset();
        self.seat.blocked = self.seat.state.map_or([0; 4], |state| state.pressed);
        if let Some(id) = next
            && let Some(window) = self.window(id)
        {
            window.event(Event::FocusGained);
        }
        self.changed();
    }

    pub(crate) fn hover(&mut self) {
        let (x, y) = self.seat.pointer;
        let target = if !self.seat.active || self.exclusive() {
            None
        } else if self.seat.fullscreen != 0 || self.seat.capture {
            self.seat.focus
        } else if let Some(id) = self.seat.drag
            && self.windows.iter().any(|w| w.id == id && !w.minimized)
        {
            Some(id)
        } else {
            self.seat.drag = None;
            self.seat.interaction = None;
            self.windows
                .iter()
                .rev()
                .find(|window| {
                    let rect = window.bounds;
                    !window.minimized
                        && x >= rect.x
                        && y >= rect.y
                        && x.abs_diff(rect.x) < rect.width
                        && y.abs_diff(rect.y) < rect.height
                })
                .map(|w| w.id)
        };
        if self.seat.hover != target {
            self.flush_motion();
            if let Some(old) = self.seat.hover
                && let Some(window) = self.window(old)
            {
                window.event(Event::PointerLeft);
            }
            self.seat.hover = target;
            if let Some(id) = target
                && let Some(window) = self.window(id)
            {
                window.event(Event::PointerEntered);
            }
        }
    }

    fn reset(&mut self) {
        self.seat.motion = None;
        self.seat.keyboard.reset();
        self.seat.capture = false;
        self.seat.drag = None;
        self.seat.interaction = None;
        self.seat.blocked = [0; 4];
        self.seat.state = None;
        if let Some(id) = self.seat.focus
            && let Some(window) = self.window(id)
        {
            window.reset_input();
        }
        self.hover();
    }

    pub(crate) fn tick(&mut self, now: Duration) -> Option<Duration> {
        if let Some((usage, text)) = self.seat.keyboard.repeat(now)
            && let Some(id) = self.seat.focus
        {
            let modifiers = self.seat.keyboard.modifiers();
            if let Some(window) = self.window(id) {
                window.key(usage, modifiers, true, text);
            }
        }
        let mut deadline = self.seat.keyboard.deadline();
        if self.seat.motion.is_some() {
            if now >= self.seat.motion_at {
                self.flush_motion();
                self.seat.motion_at = now.saturating_add(Duration::from_millis(4));
            } else {
                deadline =
                    Some(deadline.map_or(self.seat.motion_at, |d| d.min(self.seat.motion_at)));
            }
        }
        self.recover(now, deadline)
    }

    pub(crate) fn recover(
        &mut self,
        now: Duration,
        mut deadline: Option<Duration>,
    ) -> Option<Duration> {
        for window in &mut self.windows {
            if let Some(retry) = window.recover(now, self.seat.focus == Some(window.id)) {
                deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
            }
        }
        deadline
    }
}

pub(crate) fn notify(queue: &Handle) -> Result<()> {
    match Message::new(0, &[], &[])?.try_send(queue) {
        Ok(()) | Err(Error::Syscall(SyscallError::Message(MsgErr::QueueFull, _))) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl DesktopManager {
    pub(crate) fn stop_input(&mut self) -> Result<()> {
        if let Some(binding) = self.seat.take()
            && binding.started
        {
            let mut desks = self.desktops.lock();
            desks.active = None;
            desks.epoch = desks.epoch.wrapping_add(1);
            if let Some(desktop) = desks.desktop_mut(binding.session) {
                desktop.seat.active = false;
                desktop.seat.fullscreen = 0;
                desktop.seat.motion = None;
                desktop.focus(None);
                desktop.reset();
            }
            drop(desks);
            notify(&self.input_wake)?;
        }
        Ok(())
    }
}
