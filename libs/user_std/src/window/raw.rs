use super::{TIMEOUT, Window, receive, wait};
use crate::Error;
use crate::service::Result;
use user_api::Handle;
use user_api::message::{Grant, Message, MessageQueue, NO_OVERFLOW, QueueConfig};
use user_api::object::ObjectRights;
use user_api::user_types::device::input::{
    DEVICE_REMOVED, InputEvent, InputState, KEY, POINTER, RESET,
};
use windward_protocol::input;

const SLOTS: u32 = 1024;

pub struct RawInput {
    manager: Handle,
    pid: u64,
    id: u64,
    queue: MessageQueue,
    state: InputState,
    down: [u64; 4],
    up: [u64; 4],
    pub reset: bool,
    pub motion: (i64, i64),
    pub scroll: (i64, i64),
}

impl Window {
    pub fn subscribe_raw(&mut self, flags: u32) -> Result<RawInput> {
        if !input::valid_subscription(flags) {
            return Err(Error::InvalidArgument.into());
        }
        let mut queue = MessageQueue::create(QueueConfig {
            flags: NO_OVERFLOW,
            ..QueueConfig::new(SLOTS, 65536)
        })?;
        let manager = self.manager.duplicate(ObjectRights::SUBMIT)?;
        let mut data = [0; 12];
        data[..8].copy_from_slice(&self.id.to_le_bytes());
        data[8..].copy_from_slice(&flags.to_le_bytes());
        Message::new(input::SUBSCRIBE, &data, &[Grant::queue(queue.handle())])?
            .try_send(&manager)?;
        wait(&mut self.events, &queue, Some(TIMEOUT))?;
        let reply = receive(&mut queue, self.pid)?.ok_or(Error::InvalidData)?;
        if !reply.payload().is_empty() {
            return Err(Error::InvalidData.into());
        }
        match reply.descriptor().kind {
            input::SUBSCRIBED => {}
            input::REJECTED => return Err(Error::SessionAccessDenied.into()),
            _ => return Err(Error::InvalidData.into()),
        }
        reply.finish(false)?;
        Ok(RawInput {
            manager,
            pid: self.pid,
            id: self.id,
            queue,
            state: InputState::default(),
            down: [0; 4],
            up: [0; 4],
            reset: false,
            motion: (0, 0),
            scroll: (0, 0),
        })
    }
}

impl RawInput {
    pub fn poll_report(&mut self) -> Result<Option<InputEvent>> {
        let Some(message) = receive(&mut self.queue, self.pid)? else {
            return Ok(None);
        };
        let (seq, payload) = message
            .payload()
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidData)?;
        let sequence = u64::from_le_bytes(*seq);
        let event = match message.descriptor().kind {
            input::RAW => InputEvent::from_le_bytes(payload.try_into()?),
            input::RESET if payload.is_empty() => InputEvent {
                kind: RESET,
                ..InputEvent::default()
            },
            _ => return Err(Error::InvalidData.into()),
        };
        if sequence != self.state.sequence || matches!(event.kind, RESET | DEVICE_REMOVED) {
            self.state.pressed = [0; 4];
            self.state.buttons = 0;
            self.down = [0; 4];
            self.up = [0; 4];
            self.motion = (0, 0);
            self.scroll = (0, 0);
            self.reset = true;
        }
        self.state.sequence = sequence;
        if message.descriptor().kind == input::RAW {
            if event.kind == KEY && event.data[0] < 256 {
                let index = event.data[0] as usize / 64;
                let mask = 1u64 << (event.data[0] % 64);
                let held = self.state.pressed[index] & mask;
                if event.data[1] != 0 {
                    self.down[index] |= mask & !held;
                } else {
                    self.up[index] |= held;
                }
            } else if event.kind == POINTER {
                let [dx, dy, sx, sy, ..] = event.data;
                self.motion.0 = self.motion.0.wrapping_add(dx as i32 as i64);
                self.motion.1 = self.motion.1.wrapping_add(dy as i32 as i64);
                self.scroll.0 = self.scroll.0.wrapping_add(sx as i32 as i64);
                self.scroll.1 = self.scroll.1.wrapping_add(sy as i32 as i64);
            }
            self.state.apply(&event);
        }
        message.finish(false)?;
        Ok(Some(event))
    }

    pub fn update(&mut self) -> Result<()> {
        self.down = [0; 4];
        self.up = [0; 4];
        self.reset = false;
        self.motion = (0, 0);
        self.scroll = (0, 0);
        for _ in 0..SLOTS {
            if self.poll_report()?.is_none() {
                break;
            }
        }
        Ok(())
    }

    pub fn state(&self) -> &InputState {
        &self.state
    }

    pub fn pressed(&self, usage: u16) -> bool {
        usage < 256 && self.state.pressed[usize::from(usage / 64)] & (1 << (usage % 64)) != 0
    }

    pub fn just_pressed(&self, usage: u16) -> bool {
        usage < 256 && self.down[usize::from(usage / 64)] & (1 << (usage % 64)) != 0
    }

    pub fn just_released(&self, usage: u16) -> bool {
        usage < 256 && self.up[usize::from(usage / 64)] & (1 << (usage % 64)) != 0
    }
}

impl AsRef<MessageQueue> for RawInput {
    fn as_ref(&self) -> &MessageQueue {
        &self.queue
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        if let Ok(message) = Message::new(input::UNSUBSCRIBE, &self.id.to_le_bytes(), &[]) {
            let _ = message.send(&self.manager);
        }
    }
}
