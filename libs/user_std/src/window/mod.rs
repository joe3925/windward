mod raw;

use crate::Error;
use crate::io::Events;
use crate::object::Endpoint;
use crate::process::open_process;
use crate::service::Result;
use crate::session::{self, SessionInfo};
use alloc::vec::Vec;
use core::time::Duration;
pub use raw::RawInput;
use user_api::Handle;
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig, Received};
use user_api::user_types::object::QueueOwner;
pub use windward_protocol::input::{
    DEVICE_CHANGES, EXCLUSIVE_POINTER, NO_LEGACY, RAW_KEYBOARD, RAW_POINTER,
};
use windward_protocol::window;
pub use windward_protocol::window::{
    ALT, Bounds, CAPS_LOCK, CTRL, Event, META, NUM_LOCK, SCROLL_LOCK, SHIFT,
};

const DESKTOP_EXIT: u64 = 1;
const MESSAGE: u64 = 2;
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Window {
    manager: Handle,
    pid: u64,
    id: u64,
    queue: MessageQueue,
    events: Option<Events>,
}

fn wait(port: &mut Option<Events>, queue: &MessageQueue, timeout: Option<Duration>) -> Result<()> {
    let events = port.as_mut().ok_or(Error::SessionUnavailable)?;
    events.queue(MESSAGE, queue)?;
    match events.next(timeout)? {
        Some(MESSAGE) => Ok(()),
        None => {
            events.cancel(MESSAGE)?;
            Err(Error::SessionTimeout.into())
        }
        Some(_) => {
            *port = None;
            Err(Error::SessionUnavailable.into())
        }
    }
}

fn receive(queue: &mut MessageQueue, pid: u64) -> Result<Option<Received<'_>>> {
    let Some(message) = queue.receive()? else {
        return Ok(None);
    };
    let descriptor = message.descriptor();
    if descriptor.sender != pid || descriptor.count != 0 || descriptor.flags != 0 {
        return Err(Error::InvalidData.into());
    }
    Ok(Some(message))
}

impl Window {
    pub fn create(bounds: Bounds) -> Result<Self> {
        Self::create_in(session::info()?, bounds)
    }

    pub fn create_in(session: SessionInfo, bounds: Bounds) -> Result<Self> {
        if bounds.width == 0
            || bounds.height == 0
            || bounds.width > i32::MAX as u32
            || bounds.height > i32::MAX as u32
        {
            return Err(Error::InvalidArgument.into());
        }
        let manager = Endpoint::WindowManager.open(session.session_id)?;
        let pid = manager.query::<QueueOwner>()?.pid;
        if pid == 0 || pid != session.desktop_pid {
            return Err(Error::SessionUnavailable.into());
        }
        let mut queue = MessageQueue::create(QueueConfig {
            max_pending_messages: 256,
            max_pending_bytes: 65536,
            ..QueueConfig::new(128, 65536)
        })?;
        let mut port = Events::new(&IoDomain::new(0)?, 2)?;
        port.process(DESKTOP_EXIT, &open_process(pid)?)?;
        let mut events = Some(port);
        Message::new(
            window::CREATE,
            &bounds.to_le_bytes(),
            &[Grant::queue(queue.handle())],
        )?
        .try_send(&manager)?;
        wait(&mut events, &queue, Some(TIMEOUT))?;
        let reply = receive(&mut queue, pid)?.ok_or(Error::InvalidData)?;
        if reply.descriptor().kind != window::CREATED {
            return Err(Error::InvalidData.into());
        }
        let id = u64::from_le_bytes(reply.payload().try_into()?);
        reply.finish(false)?;
        if id == 0 {
            return Err(Error::SessionAccessDenied.into());
        }
        Ok(Self {
            manager,
            pid,
            id,
            queue,
            events,
        })
    }

    pub fn draw_gray8(&self, width: u8, height: u8, scale: u8, pixels: &[u8]) -> Result<()> {
        if width == 0
            || height == 0
            || !(1..=4).contains(&scale)
            || pixels.len() != usize::from(width) * usize::from(height)
        {
            return Err(Error::InvalidArgument.into());
        }
        let mut data = Vec::with_capacity(11 + pixels.len());
        data.extend_from_slice(&self.id.to_le_bytes());
        data.extend_from_slice(&[width, height, scale]);
        data.extend_from_slice(pixels);
        Message::new(window::BITMAP, &data, &[])?.try_send(&self.manager)?;
        Ok(())
    }

    pub fn capture_pointer(&self, capture: bool) -> Result<()> {
        let kind = if capture {
            window::CAPTURE
        } else {
            window::RELEASE
        };
        Message::new(kind, &self.id.to_le_bytes(), &[])?.try_send(&self.manager)?;
        Ok(())
    }

    pub fn poll_event(&mut self) -> Result<Option<Event>> {
        let Some(message) = receive(&mut self.queue, self.pid)? else {
            return Ok(None);
        };
        if message.descriptor().kind != window::EVENT {
            return Err(Error::InvalidData.into());
        }
        let event =
            Event::from_le_bytes(message.payload().try_into()?).ok_or(Error::InvalidData)?;
        message.finish(false)?;
        Ok(Some(event))
    }

    pub fn next_event(&mut self) -> Result<Event> {
        loop {
            if let Some(event) = self.poll_event()? {
                return Ok(event);
            }
            wait(&mut self.events, &self.queue, None)?;
        }
    }
}

impl AsRef<MessageQueue> for Window {
    fn as_ref(&self) -> &MessageQueue {
        &self.queue
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Ok(message) = Message::new(window::DESTROY, &self.id.to_le_bytes(), &[]) {
            let _ = message.send(&self.manager);
        }
    }
}
