use crate::desktop::{Subscription, Window};
use core::time::Duration;
use user_api::Error;
use user_api::message::Message;
use user_api::user_types::device::input::InputEvent;
use user_api::user_types::status::{MsgErr, SyscallError};
use windward_protocol::input;
use windward_protocol::window::{self, Event};

impl Subscription {
    pub(super) fn report(&mut self, event: InputEvent) {
        let sequence = self.sequence;
        self.sequence = sequence.wrapping_add(1);
        if self.reset {
            return;
        }
        let mut bytes = [0; 8 + InputEvent::SIZE];
        bytes[..8].copy_from_slice(&sequence.to_le_bytes());
        bytes[8..].copy_from_slice(&event.to_le_bytes());
        self.reset = Message::new(input::RAW, &bytes, &[])
            .and_then(|message| message.try_send(&self.queue))
            .is_err();
    }
}

impl Window {
    pub(super) fn flags(&self) -> u32 {
        self.raw.as_ref().map_or(0, |raw| raw.flags)
    }

    pub(crate) fn event(&mut self, event: Event) {
        if self.reset {
            return;
        }
        let mut bytes = [0; 8 + Event::SIZE];
        bytes[..8].copy_from_slice(&self.id.to_le_bytes());
        bytes[8..].copy_from_slice(&event.to_le_bytes());
        if event == Event::CloseRequested
            && let Some(endpoint) = self.buffers.endpoint.as_ref()
        {
            let _ = Message::new(window::EVENT, &bytes[8..], &[]).and_then(|m| m.send(endpoint));
        }
        let payload = if self.shared { &bytes[..] } else { &bytes[8..] };
        self.reset = matches!(
            Message::new(window::EVENT, payload, &[])
                .and_then(|message| message.try_send(&self.events)),
            Err(Error::Syscall(SyscallError::Message(MsgErr::QueueFull, _)))
        );
    }

    pub(super) fn key(&mut self, usage: u16, modifiers: u16, repeat: bool, text: Option<char>) {
        self.event(Event::KeyDown {
            usage,
            modifiers,
            repeat,
        });
        if let Some(ch) = text {
            self.event(Event::TextInput(ch));
        }
    }

    pub(super) fn reset_input(&mut self) {
        self.event(Event::InputReset);
        self.reset_raw();
    }

    fn reset_raw(&mut self) {
        let Some(raw) = &mut self.raw else {
            return;
        };
        match Message::new(input::RESET, &raw.sequence.to_le_bytes(), &[])
            .and_then(|message| message.try_send(&raw.queue))
        {
            Ok(()) => raw.reset = false,
            Err(Error::Syscall(SyscallError::Message(MsgErr::QueueFull, _))) => raw.reset = true,
            Err(_) => self.raw = None,
        }
    }

    pub(crate) fn recover(&mut self, now: Duration, focused: bool) -> Option<Duration> {
        if !self.reset && !self.raw.as_ref().is_some_and(|raw| raw.reset) {
            return None;
        }
        if now < self.retry_at {
            return Some(self.retry_at);
        }
        if self.reset {
            self.reset = false;
            self.event(Event::InputReset);
            self.event(if focused {
                Event::FocusGained
            } else {
                Event::FocusLost
            });
        }
        if self.raw.as_ref().is_some_and(|raw| raw.reset) {
            self.reset_raw();
        }
        if self.reset || self.raw.as_ref().is_some_and(|raw| raw.reset) {
            self.retry_at = now.saturating_add(Duration::from_millis(16));
            return Some(self.retry_at);
        }
        self.retry_at = Duration::ZERO;
        None
    }
}
