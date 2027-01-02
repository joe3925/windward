mod fullscreen;
mod raw;
mod surface;

use self::fullscreen::Fullscreen;
use self::surface::{Buffers, cancel};
pub use self::surface::{DoubleBuffer, PresentError, SingleBuffer, Surface};
use crate::Error;
use crate::graphics::{DamageRect, ImageDesc, Snapshot};
use crate::io::Events;
use crate::object::Endpoint;
use crate::process::open_process;
use crate::service::Result;
use crate::session::{self, SessionInfo};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::time::Duration;
pub use raw::RawInput;
use user_api::Handle;
use user_api::io::IoDomain;
use user_api::memory::{Protection, Section, View};
use user_api::message::{Grant, Message, MessageQueue, QueueConfig, Received};
use user_api::object::ObjectRights;
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use windward_protocol::display;
pub use windward_protocol::input::{
    DEVICE_CHANGES, EXCLUSIVE_POINTER, NO_LEGACY, RAW_KEYBOARD, RAW_POINTER,
};
use windward_protocol::session::REGISTER;
pub use windward_protocol::surface::Buffering;
use windward_protocol::surface::{BIND, DIRECT, INVALIDATE, SwapchainDesc, VERSION};
use windward_protocol::window;
pub use windward_protocol::window::{
    ALT, Bounds, CAPS_LOCK, CTRL, Edge, Event, META, NUM_LOCK, Output, SCROLL_LOCK, SHIFT,
    WindowInfo, WindowMode, WindowRequest, WindowRole,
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
    buffers: Buffers,
    session_pid: u64,
    direct: Option<Fullscreen>,
    desc: SwapchainDesc,
    stream_queue: Option<Weak<Handle>>,
    owns_window: bool,
    release: Option<u64>,
    raw_request: u8,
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

fn create(
    manager: &Handle,
    pid: u64,
    bounds: Bounds,
    role: WindowRole,
    shared: bool,
    buffering: Buffering,
) -> Result<(u64, MessageQueue, Option<Events>)> {
    if matches!(role,WindowRole::Decoration{parent} if parent==0 || parent>=1<<63) {
        return Err(Error::InvalidArgument.into());
    }
    if bounds.width == 0
        || bounds.height == 0
        || bounds.width > i32::MAX as u32
        || bounds.height > i32::MAX as u32
    {
        return Err(Error::InvalidArgument.into());
    }
    let mut queue = MessageQueue::create(if shared {
        QueueConfig::new(4, 1024)
    } else {
        QueueConfig {
            max_pending_messages: 256,
            max_pending_bytes: 65536,
            ..QueueConfig::new(128, 65536)
        }
    })?;
    let mut port = Events::new(&IoDomain::new(0)?, 2)?;
    port.process(DESKTOP_EXIT, &open_process(pid)?)?;
    let mut events = Some(port);
    let mut data = [0; 32];
    data[..16].copy_from_slice(&bounds.to_le_bytes());
    data[16..24].copy_from_slice(&role.encode().to_le_bytes());
    data[24..].copy_from_slice(
        &SwapchainDesc {
            buffers: buffering as u8,
            ..SwapchainDesc::default()
        }
        .encode()
        .to_le_bytes(),
    );
    Message::new(
        if shared {
            window::CREATE_SURFACE
        } else {
            window::CREATE
        },
        &data,
        &[Grant::queue(queue.handle())],
    )?
    .try_send(manager)?;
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
    Ok((id, queue, events))
}

fn request(endpoint: &Handle, id: u64, request: WindowRequest) -> Result<()> {
    let mut data = [0; 9];
    data[..8].copy_from_slice(&id.to_le_bytes());
    data[8] = request as u8;
    Message::new(window::REQUEST, &data, &[])?.try_send(endpoint)?;
    Ok(())
}

impl Window {
    pub fn create(bounds: Bounds) -> Result<Self> {
        Self::create_in(session::info()?, bounds)
    }

    pub fn create_in(session: SessionInfo, bounds: Bounds) -> Result<Self> {
        Self::create_surface(session, bounds, WindowRole::Application)
    }

    pub fn with_buffering(bounds: Bounds, buffering: Buffering) -> Result<Self> {
        Self::create_buffered(session::info()?, bounds, WindowRole::Application, buffering)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn create_surface(session: SessionInfo, bounds: Bounds, role: WindowRole) -> Result<Self> {
        Self::create_buffered(session, bounds, role, Buffering::Double)
    }

    pub fn create_buffered(
        session: SessionInfo,
        bounds: Bounds,
        role: WindowRole,
        buffering: Buffering,
    ) -> Result<Self> {
        let manager = Endpoint::WindowManager.open(session.session_id)?;
        let pid = manager.query::<QueueOwner>()?.pid;
        if pid == 0 || pid != session.desktop_pid {
            return Err(Error::SessionUnavailable.into());
        }
        let (id, queue, events) = create(&manager, pid, bounds, role, false, buffering)?;
        Ok(Self {
            manager,
            pid,
            id,
            queue,
            events,
            buffers: Buffers::default(),
            session_pid: session.manager_pid,
            direct: None,
            desc: SwapchainDesc {
                buffers: buffering as u8,
                ..SwapchainDesc::default()
            },
            stream_queue: None,
            owns_window: true,
            release: None,
            raw_request: 0,
        })
    }

    pub fn create_swapchain(&mut self, desc: SwapchainDesc) -> Result<Swapchain> {
        if self.direct.is_some() || self.stream_queue.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(Error::SessionBusy.into());
        }
        let desc = SwapchainDesc::decode(desc.encode())
            .filter(|d| d.buffers >= 2)
            .ok_or(Error::Unsupported)?;
        let queue = MessageQueue::create(QueueConfig::new(128, 65536))?;
        let mut events = Events::new(&IoDomain::new(0)?, 2)?;
        events.process(DESKTOP_EXIT, &open_process(self.pid)?)?;
        let manager = self.manager.duplicate(ObjectRights::SUBMIT)?;
        let sender = Arc::new(
            queue
                .handle()
                .duplicate(ObjectRights::SUBMIT | ObjectRights::TRANSFER)?,
        );
        let data = [self.id, desc.encode()].map(u64::to_le_bytes);
        Message::new(BIND, data.as_flattened(), &[Grant::queue(queue.handle())])?
            .try_send(&self.manager)?;
        self.stream_queue = Some(Arc::downgrade(&sender));
        self.buffers = Buffers::default();
        Ok(Swapchain {
            _sender: sender,
            window: Self {
                manager,
                pid: self.pid,
                id: self.id,
                queue,
                events: Some(events),
                buffers: Buffers::default(),
                session_pid: self.session_pid,
                direct: None,
                desc,
                stream_queue: None,
                owns_window: false,
                release: None,
                raw_request: 0,
            },
            notices: VecDeque::new(),
            closed: false,
            stats: PresentationStats::default(),
        })
    }

    pub fn begin_paint(&mut self) -> Result<Surface<'_, SingleBuffer>> {
        self.buffers.single(&self.manager)
    }

    pub fn prepared(&mut self) -> Option<Surface<'_, DoubleBuffer>> {
        self.buffers.double(&self.manager)
    }

    pub fn dirty_bounds(&self) -> Option<Bounds> {
        self.buffers.dirty
    }

    pub fn invalidate(&self, rect: Bounds) -> Result<()> {
        let mut data = [0; 24];
        data[..8].copy_from_slice(&self.id.to_le_bytes());
        data[8..].copy_from_slice(&rect.to_le_bytes());
        Message::new(INVALIDATE, &data, &[])?.send(&self.manager)?;
        Ok(())
    }

    pub fn request(&self, action: WindowRequest) -> Result<()> {
        if action == WindowRequest::Fullscreen {
            if self.direct.is_some() {
                return Err(Error::SessionBusy.into());
            }
            let session = Endpoint::SessionInformation.open(0)?;
            let sender = self.stream_queue.as_ref().and_then(Weak::upgrade);
            let grants = [Grant::queue(
                sender.as_deref().unwrap_or(self.queue.handle()),
            )];
            Message::new(REGISTER, &self.id.to_le_bytes(), &grants)?.send(&session)?;
            return Ok(());
        }
        request(&self.manager, self.id, action)
    }

    pub fn configuration(&mut self) -> Result<WindowInfo> {
        let mut queue = MessageQueue::create(QueueConfig::new(4, 1024))?;
        Message::new(
            window::QUERY,
            &self.id.to_le_bytes(),
            &[Grant::queue(queue.handle())],
        )?
        .try_send(&self.manager)?;
        wait(&mut self.events, &queue, Some(TIMEOUT))?;
        let message = receive(&mut queue, self.pid)?.ok_or(Error::InvalidData)?;
        if message.descriptor().kind != window::QUERY {
            return Err(Error::InvalidData.into());
        }
        Ok(WindowInfo::decode(message.payload().try_into()?).ok_or(Error::InvalidData)?)
    }

    pub fn set_title(&self, title: &str) -> Result<()> {
        if title.len() > window::TITLE_BYTES || title.as_bytes().contains(&0) {
            return Err(Error::InvalidArgument.into());
        }
        let mut data = [0; 8 + window::TITLE_BYTES];
        data[..8].copy_from_slice(&self.id.to_le_bytes());
        data[8..8 + title.len()].copy_from_slice(title.as_bytes());
        Message::new(window::TITLE, &data[..8 + title.len()], &[])?.try_send(&self.manager)?;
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
        cancel(&self.manager, &mut self.buffers.cancel)?;
        if let Some(id) = self.release.take() {
            return Ok(Some(Event::Released(id)));
        }
        loop {
            let Some(mut message) = self.queue.receive()? else {
                break;
            };
            let descriptor = message.descriptor();
            let kind = descriptor.kind;
            let sender = descriptor.sender;
            if descriptor.count != if kind == display::STREAM { 2 } else { 0 }
                || descriptor.flags != 0
            {
                continue;
            }
            if sender != self.pid || kind == DIRECT {
                let data = message.payload().to_vec();
                let adapter = message.attachments[0].take();
                let section = message.attachments[1].take();
                message.finish(false)?;
                if let Some(event) = self.presentation(sender, kind, &data, adapter, section)? {
                    return Ok(Some(event));
                }
                continue;
            }
            if kind == window::REQUEST && message.payload() == [WindowRequest::Fullscreen as u8] {
                message.finish(false)?;
                self.request(WindowRequest::Fullscreen)?;
                continue;
            }
            if self.stream_queue.is_some() && kind != window::EVENT {
                continue;
            }
            let event = if kind == window::EVENT {
                Some(
                    Event::from_le_bytes(message.payload().try_into()?)
                        .ok_or(Error::InvalidData)?,
                )
            } else {
                self.buffers
                    .receive(&self.manager, self.id, kind, message.payload())?
            };
            message.finish(false)?;
            if event.is_some() {
                return Ok(event);
            }
        }
        if let Some(direct) = self.buffers.direct.as_mut().filter(|d| d.stream.pending) {
            let id = direct.stream.sequence | (1 << 63);
            match direct.stream.poll(Some(Duration::ZERO)) {
                Ok(false) => {}
                Err(_) => {
                    direct.first = true;
                    return Ok(Some(Event::PresentationFailed(id)));
                }
                Ok(true) => {
                    if let Some(f) = self.direct.as_mut().filter(|f| !f.visible)
                        && let Some(presentation) = &f.presentation
                    {
                        Message::new(display::FIRST_PRESENT, &f.token, &[])?.send(presentation)?;
                        f.visible = true;
                    }
                    self.buffers.completion_time = monotonic()?.as_nanos() as u64;
                    self.release = Some(id);
                    return Ok(Some(Event::Presented(id)));
                }
            }
        }
        Ok(None)
    }

    pub fn process_events(&mut self) -> Result<bool> {
        while let Some(event) = self.poll_event()? {
            if event == Event::CloseRequested {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn next_event(&mut self) -> Result<Event> {
        loop {
            if let Some(event) = self.poll_event()? {
                return Ok(event);
            }
            if self
                .buffers
                .direct
                .as_ref()
                .is_some_and(|d| d.stream.pending)
            {
                if let Err(error) = wait(
                    &mut self.events,
                    &self.queue,
                    Some(Duration::from_millis(1)),
                ) && error.downcast_ref::<Error>() != Some(&Error::SessionTimeout)
                {
                    return Err(error);
                }
            } else {
                wait(&mut self.events, &self.queue, None)?;
            }
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct PresentationStats {
    pub last_presented: u64,
    pub completion_time_ns: u64,
    pub presented: u64,
    pub discarded: u64,
    pub failed: u64,
    pub released: u64,
}

pub struct Swapchain {
    _sender: Arc<Handle>,
    stats: PresentationStats,
    window: Window,
    notices: VecDeque<Event>,
    closed: bool,
}

impl Swapchain {
    pub fn stats(&self) -> PresentationStats {
        self.stats
    }

    fn next_notice(&mut self) -> Result<Option<Event>> {
        let event = self.window.poll_event()?;
        match event {
            Some(Event::Presented(id)) => {
                self.stats.last_presented = id;
                self.stats.completion_time_ns = self.window.buffers.completion_time;
                self.stats.presented += 1;
            }
            Some(Event::Released(_)) => self.stats.released += 1,
            Some(Event::PresentationFailed(_)) => self.stats.failed += 1,
            Some(Event::Discarded(_)) => self.stats.discarded += 1,
            Some(Event::CloseRequested) => self.closed = true,
            _ => {}
        }
        Ok(event)
    }

    pub fn descriptor(&self) -> SwapchainDesc {
        self.window.desc
    }

    pub fn poll_event(&mut self) -> Result<Option<Event>> {
        if let Some(event) = self.notices.pop_front() {
            return Ok(Some(event));
        }
        self.next_notice()
    }

    pub fn try_acquire(&mut self) -> Result<Option<Surface<'_, DoubleBuffer>>> {
        self.acquire_timeout(Duration::ZERO)
    }

    pub fn acquire(&mut self) -> Result<Surface<'_, DoubleBuffer>> {
        self.acquire_timeout(Duration::MAX)?
            .ok_or_else(|| Error::SessionUnavailable.into())
    }

    pub fn acquire_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<Surface<'_, DoubleBuffer>>> {
        let end = monotonic()?.saturating_add(timeout);
        loop {
            if self.closed {
                return Err(Error::SessionClosing.into());
            }
            while let Some(event) = self.next_notice()? {
                match event {
                    Event::CloseRequested => {
                        self.closed = true;
                        return Err(Error::SessionClosing.into());
                    }
                    Event::SurfaceFailed => return Err(Error::SessionUnavailable.into()),
                    Event::Prepare => {}
                    event => {
                        if self.notices.len() == 256 {
                            self.notices.pop_front();
                        }
                        self.notices.push_back(event);
                    }
                }
            }
            if self.window.buffers.ready() {
                return Ok(self.window.prepared());
            }
            let remaining = end.saturating_sub(monotonic()?);
            if remaining.is_zero() {
                return Ok(None);
            }
            let duration = if self.window.buffers.direct.is_some() {
                Some(remaining.min(Duration::from_millis(1)))
            } else if timeout == Duration::MAX {
                None
            } else {
                Some(remaining)
            };
            if let Err(error) = wait(&mut self.window.events, &self.window.queue, duration)
                && error.downcast_ref::<Error>() != Some(&Error::SessionTimeout)
            {
                return Err(error);
            }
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
        if !self.owns_window {
            if self.direct.is_some() {
                let _ = request(&self.manager, self.id, WindowRequest::Restore);
            }
            return;
        }
        if let Ok(message) = Message::new(window::DESTROY, &self.id.to_le_bytes(), &[]) {
            let _ = message.send(&self.manager);
        }
    }
}

pub enum DesktopEvent {
    Snapshot(DesktopSnapshot),
    Input { surface: u64, event: Event },
}

pub struct DesktopSnapshot {
    revision: u64,
    pub outputs: Vec<Output>,
    pub manager: u64,
    pub windows: Vec<WindowInfo>,
}

pub struct Desktop {
    endpoint: Handle,
    buffers: BTreeMap<u64, Buffers>,
    pid: u64,
    queue: MessageQueue,
    events: Option<Events>,
}

pub struct CaptureStream {
    endpoint: Handle,
    pid: u64,
    output: Output,
    cursor: bool,
    events: Option<Events>,
    last: Option<Snapshot>,
}

impl CaptureStream {
    pub fn next_frame(&mut self) -> Result<&Snapshot> {
        let output = self.output;
        let mut queue = MessageQueue::create(QueueConfig::new(4, 1024))?;
        let mut data = [output.id, output.generation]
            .map(u64::to_le_bytes)
            .as_flattened()
            .to_vec();
        data.push(self.cursor as u8);
        Message::new(display::CAPTURE, &data, &[Grant::queue(queue.handle())])?
            .try_send(&self.endpoint)?;
        wait(&mut self.events, &queue, Some(TIMEOUT))?;
        let mut message = queue.receive()?.ok_or(Error::SessionTimeout)?;
        let d = message.descriptor();
        if d.sender != self.pid || d.kind != display::CAPTURE_RESULT || d.count != 1 || d.flags != 0
        {
            return Err(Error::SessionAccessDenied.into());
        }
        let section =
            Section::from_handle(message.attachments[0].take().ok_or(Error::InvalidData)?);
        let body = message
            .payload()
            .strip_prefix(&data[..16])
            .ok_or(Error::InvalidData)?;
        let (timestamp, description) = body.split_first_chunk().ok_or(Error::InvalidData)?;
        let image = ImageDesc::from_le_bytes(description.try_into()?);
        let bytes = image.allocation_bytes(1).ok_or(Error::InvalidData)?;
        if image.pitch % 4 != 0 || image.bytes_per_pixel != 4 {
            return Err(Error::InvalidData.into());
        }
        let view = View::reserve(bytes)?;
        if section.map(view.handle(), Protection::ReadOnly)? < bytes {
            return Err(Error::InvalidData.into());
        }
        let mut next = Snapshot {
            image,
            timestamp_ns: u64::from_le_bytes(*timestamp),
            output: output.id,
            generation: output.generation,
            view,
            _section: section,
            damage: Some(DamageRect {
                x: 0,
                y: 0,
                width: image.width,
                height: image.height,
            }),
        };
        if let Some(previous) = self.last.as_ref().filter(|frame| frame.image == image) {
            let (mut left, mut top, mut right, mut bottom) = (image.width, image.height, 0, 0);
            for (y, (old, new)) in previous.rows().zip(next.rows()).enumerate() {
                if old == new {
                    continue;
                }
                let first = old.iter().zip(new).position(|(a, b)| a != b).unwrap() as u32;
                let last = old.iter().zip(new).rposition(|(a, b)| a != b).unwrap() as u32;
                left = left.min(first);
                right = right.max(last + 1);
                top = top.min(y as u32);
                bottom = y as u32 + 1;
            }
            next.damage = (right > left).then(|| DamageRect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            });
        }
        Ok(self.last.insert(next))
    }
}

impl Desktop {
    pub fn subscribe() -> Result<Self> {
        let endpoint = session::window_manager()?;
        let pid = endpoint.query::<QueueOwner>()?.pid;
        let queue = MessageQueue::create(QueueConfig::new(256, 131072))?;
        let mut events = Events::new(&IoDomain::new(0)?, 2)?;
        events.process(DESKTOP_EXIT, &open_process(pid)?)?;
        Message::new(window::WATCH, &[], &[Grant::queue(queue.handle())])?.try_send(&endpoint)?;
        let mut events = Some(events);
        wait(&mut events, &queue, Some(TIMEOUT))?;
        if !queue
            .peek()?
            .is_some_and(|d| d.sender == pid && d.kind == window::SNAPSHOT)
        {
            return Err(Error::SessionAccessDenied.into());
        }
        Ok(Self {
            endpoint,
            buffers: BTreeMap::new(),
            pid,
            queue,
            events,
        })
    }

    pub fn configure_outputs(&self, snapshot: &DesktopSnapshot, outputs: &[Output]) -> Result<()> {
        if outputs.len() != snapshot.outputs.len() || outputs.is_empty() {
            return Err(Error::InvalidArgument.into());
        }
        let mut data = snapshot.revision.to_le_bytes().to_vec();
        for output in outputs {
            if !(500..=4000).contains(&output.scale_milli)
                || output.transform > 7
                || output.bounds.x < 0
                || output.bounds.y < 0
                || !snapshot
                    .outputs
                    .iter()
                    .any(|o| o.id == output.id && o.generation == output.generation)
            {
                return Err(Error::InvalidArgument.into());
            }
            data.extend_from_slice(&output.encode());
        }
        Message::new(window::OUTPUT_LAYOUT, &data, &[])?.try_send(&self.endpoint)?;
        Ok(())
    }

    pub fn capture(&self, output: &Output, cursor: bool) -> Result<Snapshot> {
        let mut stream = self.capture_stream(output, cursor)?;
        stream.next_frame()?;
        stream.last.take().ok_or_else(|| Error::InvalidData.into())
    }

    pub fn capture_stream(&self, output: &Output, cursor: bool) -> Result<CaptureStream> {
        let endpoint = Endpoint::DisplayPresentation.open(0)?;
        let pid = endpoint.query::<QueueOwner>()?.pid;
        let mut events = Events::new(&IoDomain::new(0)?, 2)?;
        events.process(DESKTOP_EXIT, &open_process(pid)?)?;
        Ok(CaptureStream {
            endpoint,
            pid,
            output: *output,
            cursor,
            events: Some(events),
            last: None,
        })
    }

    pub fn create_surface(&mut self, bounds: Bounds, role: WindowRole) -> Result<u64> {
        self.create_buffered(bounds, role, Buffering::Double)
    }

    pub fn create_buffered(
        &mut self,
        bounds: Bounds,
        role: WindowRole,
        buffering: Buffering,
    ) -> Result<u64> {
        if role == WindowRole::Application {
            return Err(Error::InvalidArgument.into());
        }
        let (id, _, _) = create(&self.endpoint, self.pid, bounds, role, true, buffering)?;
        self.buffers.insert(id, Buffers::default());
        Ok(id)
    }

    pub fn begin_paint(&mut self, id: u64) -> Result<Surface<'_, SingleBuffer>> {
        self.buffers
            .get_mut(&id)
            .ok_or(Error::InvalidArgument)?
            .single(&self.endpoint)
    }

    pub fn prepared(&mut self, id: u64) -> Option<Surface<'_, DoubleBuffer>> {
        self.buffers.get_mut(&id)?.double(&self.endpoint)
    }

    pub fn destroy_surface(&mut self, id: u64) -> Result<()> {
        Message::new(window::DESTROY, &id.to_le_bytes(), &[])?.try_send(&self.endpoint)?;
        self.buffers.remove(&id);
        Ok(())
    }

    pub fn next_event(&mut self) -> Result<DesktopEvent> {
        for buffers in self.buffers.values_mut() {
            cancel(&self.endpoint, &mut buffers.cancel)?;
        }
        loop {
            if let Some(message) = receive(&mut self.queue, self.pid)? {
                if message.descriptor().kind == window::EVENT {
                    let (id, body) = message
                        .payload()
                        .split_first_chunk::<8>()
                        .ok_or(Error::InvalidData)?;
                    let surface = u64::from_le_bytes(*id);
                    let event = Event::from_le_bytes(body.try_into()?).ok_or(Error::InvalidData)?;
                    message.finish(false)?;
                    return Ok(DesktopEvent::Input { surface, event });
                }
                if message.descriptor().kind != window::SNAPSHOT {
                    let id = u64::from_le_bytes(
                        *message.payload().first_chunk().ok_or(Error::InvalidData)?,
                    );
                    if let Some(buffers) = self.buffers.get_mut(&id)
                        && let Some(event) = buffers.receive(
                            &self.endpoint,
                            id,
                            message.descriptor().kind,
                            message.payload(),
                        )?
                    {
                        return Ok(DesktopEvent::Input { surface: id, event });
                    }
                    continue;
                }
                let bytes = message.payload();
                let (header, body) = bytes.split_first_chunk::<32>().ok_or(Error::InvalidData)?;
                if u64::from_le_bytes(header[..8].try_into()?) != VERSION {
                    return Err(Error::Unsupported.into());
                }
                let count = u64::from_le_bytes(header[8..16].try_into()?);
                if count > 64 {
                    return Err(Error::InvalidData.into());
                }
                let (outputs, body) = body
                    .split_at_checked(count as usize * Output::SIZE)
                    .ok_or(Error::InvalidData)?;
                let (records, tail) = body.as_chunks::<{ WindowInfo::SIZE }>();
                if !tail.is_empty() {
                    return Err(Error::InvalidData.into());
                }
                let snapshot = DesktopSnapshot {
                    outputs: outputs
                        .as_chunks()
                        .0
                        .iter()
                        .map(Output::decode)
                        .collect::<Option<Vec<_>>>()
                        .ok_or(Error::InvalidData)?,
                    manager: u64::from_le_bytes(header[16..24].try_into()?),
                    revision: u64::from_le_bytes(header[24..].try_into()?),
                    windows: records
                        .iter()
                        .map(WindowInfo::decode)
                        .collect::<Option<Vec<_>>>()
                        .ok_or(Error::InvalidData)?,
                };
                message.finish(false)?;
                return Ok(DesktopEvent::Snapshot(snapshot));
            }
            wait(&mut self.events, &self.queue, None)?;
        }
    }

    pub fn request(&self, id: u64, action: WindowRequest) -> Result<()> {
        request(&self.endpoint, id, action)
    }

    pub fn configure(&self, snapshot: &DesktopSnapshot, changes: &[(u64, Bounds)]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut data = Vec::with_capacity(8 + 24 * changes.len());
        data.extend_from_slice(&snapshot.revision.to_le_bytes());
        for (id, bounds) in changes {
            data.extend_from_slice(&id.to_le_bytes());
            data.extend_from_slice(&bounds.to_le_bytes());
        }
        Message::new(window::CONFIGURE, &data, &[])?.try_send(&self.endpoint)?;
        Ok(())
    }

    pub fn begin_drag(&self, parent: u64, resize_edges: &[Edge]) -> Result<()> {
        let mut data = [0; 9];
        data[..8].copy_from_slice(&parent.to_le_bytes());
        for edge in resize_edges {
            data[8] |= 1 << *edge as u8;
        }
        if data[8] & 3 == 3 || data[8] & 12 == 12 {
            return Err(Error::InvalidArgument.into());
        }
        Message::new(window::BEGIN_DRAG, &data, &[])?.try_send(&self.endpoint)?;
        Ok(())
    }

    pub fn manager_ready(&self) -> Result<()> {
        Message::new(window::MANAGER_READY, &[], &[])?
            .try_send(&Endpoint::SessionInformation.open(0)?)?;
        Ok(())
    }

    pub fn set_window_manager(path: &str) -> Result<()> {
        let control = Endpoint::SessionInformation.open(0)?;
        let pid = control.query::<QueueOwner>()?.pid;
        let mut queue = MessageQueue::create(QueueConfig::new(4, 128))?;
        let mut events = Events::new(&IoDomain::new(0)?, 2)?;
        events.process(DESKTOP_EXIT, &open_process(pid)?)?;
        Message::new(
            window::SET_MANAGER,
            path.as_bytes(),
            &[Grant::queue(queue.handle())],
        )?
        .try_send(&control)?;
        wait(&mut Some(events), &queue, Some(Duration::from_secs(120)))?;
        let reply = receive(&mut queue, pid)?.ok_or(Error::InvalidData)?;
        if reply.descriptor().kind != window::SET_MANAGER {
            return Err(Error::InvalidData.into());
        }
        Error::check(u64::from_le_bytes(reply.payload().try_into()?), 0)?;
        Ok(())
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if let Ok(message) = Message::new(window::UNWATCH, &[], &[]) {
            let _ = message.try_send(&self.endpoint);
        }
    }
}
