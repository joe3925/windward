mod cursor;
pub(crate) mod damage;
mod direct;
mod output;
mod surface;

pub(crate) use self::cursor::Cursor;
use self::direct::{Direct, Phase};
use self::surface::Buffers;
use crate::input::{Seat, notify};
use crate::{DesktopManager, Frame, LOGIN_EXIT, PRESENTATION, WINDOW_EXIT};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use core::time::Duration;
use core::{convert::Infallible, result};
use embedded_graphics::{
    pixelcolor::Gray8,
    prelude::{DrawTarget, GrayColor, OriginDimensions, Pixel, Size},
};
use user_api::Handle;
use user_api::memory::{Protection, Section, View};
use user_api::message::{Message, MessageQueue, QueueConfig};
use user_api::object::Principal;
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use user_rt::Dispatcher;
use user_std::graphics::{FORMAT_BGR, ImageDesc};
use user_std::ipc::words;
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, identity};
use user_std::session::member;
use windward_protocol::input;
use windward_protocol::session::{BACKGROUND_IMAGE, LOGIN_VIEW};
use windward_protocol::surface::{
    BIND, CANCEL, COMPLETE, DIRECT, FAILED, INVALIDATE, Layout, MAP, MAX_SLOTS, RELEASED,
    SwapchainDesc, VERSION,
};
use windward_protocol::window::{
    self, Bounds, Event, WindowInfo, WindowMode, WindowRequest, WindowRole,
};

pub(crate) const MAX_WINDOWS: usize = 256;

pub(crate) struct Bitmap {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) scale: usize,
    pub(crate) pixels: Vec<u32>,
}

impl OriginDimensions for Bitmap {
    fn size(&self) -> Size {
        Size::new(self.width as u32, self.height as u32)
    }
}

impl DrawTarget for Bitmap {
    type Color = Gray8;
    type Error = Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Gray8>>>(
        &mut self,
        pixels: I,
    ) -> result::Result<(), Infallible> {
        for Pixel(point, color) in pixels {
            let (x, y) = (point.x as usize, point.y as usize);
            if x < self.width && y < self.height {
                self.pixels[y * self.width + x] = u32::from(color.luma()) * 0x010101;
            }
        }
        Ok(())
    }
}

impl Bitmap {
    fn decode(payload: &[u8], handle: Handle) -> Option<Self> {
        let (scale, data) = payload.split_first_chunk()?;
        let scale = u32::from_le_bytes(*scale);
        let image = ImageDesc::from_le_bytes(data.try_into().ok()?);
        if !(1..=4).contains(&scale)
            || image.format != FORMAT_BGR
            || image.bytes_per_pixel != 4
            || image.pitch % 4 != 0
            || image.size > 128 * 1024 * 1024
        {
            return None;
        }
        let bytes = image.allocation_bytes(1)?;
        let view = View::reserve(bytes).ok()?;
        let section = Section::from_handle(handle);
        if section.map(view.handle(), Protection::ReadOnly).ok()? < bytes {
            return None;
        }
        let (width, height) = (image.width as usize, image.height as usize);
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(width * height).ok()?;
        for row in 0..height {
            let src = unsafe { view.as_ptr().add(row * image.pitch as usize).cast::<u32>() };
            for x in 0..width {
                pixels.push(unsafe { src.add(x).read_volatile() });
            }
        }
        Some(Self {
            width,
            height,
            scale: scale as usize,
            pixels,
        })
    }
}

#[derive(Default)]
pub(crate) struct Desktop {
    pub user: u64,
    topology: Vec<window::Output>,
    pub windows: Vec<Window>,
    pub seat: Seat,
    pub(crate) direct: Option<Direct>,
    pub redraw: bool,
    next_sample: Duration,
    pub manager: u64,
    pub(crate) observers: Vec<Observer>,
    changed: bool,
    revision: u64,
    pub(crate) notice: Option<(u64, Arc<Bitmap>)>,
    background: Option<Arc<Bitmap>>,
}

pub(crate) struct Observer {
    pub(crate) pid: u64,
    queue: Arc<Handle>,
    pending: bool,
}

pub(crate) struct Window {
    pub role: WindowRole,
    title: [u8; window::TITLE_BYTES],
    pub normal_bounds: Bounds,
    pub mode: WindowMode,
    pub minimized: bool,
    retiring: bool,
    pub id: u64,
    pub pid: u64,
    pub bounds: Bounds,
    pub events: Arc<Handle>,
    pub shared: bool,
    pub raw: Option<Subscription>,
    pub reset: bool,
    pub retry_at: Duration,
    pub(crate) buffers: Buffers,
}

pub(crate) struct Subscription {
    pub queue: Handle,
    pub flags: u32,
    pub sequence: u64,
    pub reset: bool,
}

impl Window {
    fn info(&self, focus: Option<u64>) -> WindowInfo {
        WindowInfo {
            title: self.title,
            id: self.id,
            pid: self.pid,
            role: self.role,
            bounds: self.bounds,
            normal_bounds: self.normal_bounds,
            mode: self.mode,
            minimized: self.minimized,
            focused: focus == Some(self.id),
        }
    }
}

impl Desktop {
    pub(crate) fn cancel_watches(&self, dispatcher: &mut Dispatcher<DesktopManager>) -> Result<()> {
        let mut pids: Vec<_> = self
            .windows
            .iter()
            .map(|w| w.pid)
            .chain(self.observers.iter().map(|o| o.pid))
            .collect();
        pids.sort_unstable();
        pids.dedup();
        for pid in pids {
            dispatcher.cancel(WINDOW_EXIT + pid)?;
        }
        Ok(())
    }

    pub(crate) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.changed = true;
        self.redraw = true;
    }

    pub(crate) fn publish(&mut self) -> bool {
        if self.observers.is_empty() {
            self.changed = false;
            return false;
        }
        if !self.changed && !self.observers.iter().any(|o| o.pending) {
            return false;
        }
        let mut data = Vec::with_capacity(
            32 + self.topology.len() * window::Output::SIZE + self.windows.len() * WindowInfo::SIZE,
        );
        let header = [
            VERSION,
            self.topology.len() as u64,
            self.manager,
            self.revision,
        ]
        .map(u64::to_le_bytes);
        data.extend_from_slice(header.as_flattened());
        for output in &self.topology {
            data.extend_from_slice(&output.encode());
        }
        for w in &self.windows {
            data.extend_from_slice(&w.info(self.seat.focus).encode());
        }
        let mut retry = false;
        for o in &mut self.observers {
            if self.changed || o.pending {
                o.pending = Message::new(window::SNAPSHOT, &data, &[])
                    .and_then(|m| m.try_send(&o.queue))
                    .is_err();
                retry |= o.pending;
            }
        }
        self.changed = false;
        retry
    }

    pub(crate) fn restack(&mut self) {
        self.windows.sort_by_key(|w| match w.role {
            WindowRole::Background => 0,
            WindowRole::Panel { .. } => 2,
            _ if w.mode == WindowMode::Fullscreen => 3,
            _ => 1,
        });
        let mut i = 0;
        while i < self.windows.len() {
            if let WindowRole::Decoration { parent } = self.windows[i].role {
                if let Some(index) = self.windows.iter().position(|w| w.id == parent) {
                    if i < index {
                        self.windows[i..=index].rotate_left(1);
                        continue;
                    }
                    let mut j = index + 1;
                    while j < i && self.windows[j].role == self.windows[i].role {
                        j += 1
                    }
                    self.windows[j..=i].rotate_right(1);
                }
            }
            i += 1;
        }
        self.changed();
    }

    pub(crate) fn raise(&mut self, id: u64) {
        if let Some(i) = self
            .windows
            .iter()
            .position(|w| w.id == id && w.role == WindowRole::Application)
        {
            let window = self.windows.remove(i);
            self.windows.push(window);
            self.restack();
        }
    }

    pub(crate) fn sync_surfaces(&mut self) {
        for i in 0..self.windows.len() {
            let WindowRole::Decoration { parent } = self.windows[i].role else {
                continue;
            };
            if let Some(w) = self.windows.iter().find(|w| w.id == parent) {
                let bounds = w.bounds;
                let hidden = w.minimized || w.mode == WindowMode::Fullscreen;
                let child = &mut self.windows[i];
                child.minimized = hidden;
                child.bounds.x = bounds.x.saturating_add(child.normal_bounds.x);
                child.bounds.y = bounds.y.saturating_add(child.normal_bounds.y);
            }
        }
        self.changed();
        self.hover();
    }

    pub fn window(&mut self, id: u64) -> Option<&mut Window> {
        self.windows.iter_mut().rev().find(|w| w.id == id)
    }

    fn remove(&mut self, pid: u64, id: Option<u64>) {
        self.windows
            .retain(|window| window.pid != pid || id.is_some_and(|target| target != window.id));
        if id.is_none() {
            self.observers.retain(|o| o.pid != pid);
            if self.manager == pid {
                self.manager = 0;
            }
        }
        for index in 0..self.windows.len() {
            if let WindowRole::Decoration { parent } = self.windows[index].role
                && !self.windows.iter().any(|w| w.id == parent)
            {
                self.windows[index].retiring = true;
                self.windows[index].minimized = true;
            }
        }
        self.changed();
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
            Some(id) => {
                Endpoint::WindowManager.publish(id.get(), &[Principal::Everyone], config)?
            }
            None => Endpoint::LoginDesktop.publish(
                0,
                &[
                    Principal::Identity(identity("auth")?),
                    Principal::Identity(identity("login")?),
                ],
                QueueConfig::new(128, 65536),
            )?,
        };
        dispatcher.on_queue(key, windows, move |manager, dispatcher, windows| {
            manager.receive_window(dispatcher, windows, session)
        })
    }

    fn receive_window(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        windows: &mut MessageQueue,
        session: Option<NonZeroU64>,
    ) -> Result<()> {
        if dispatcher.service()?.inbox.peek()?.is_some()
            || dispatcher.queue(PRESENTATION)?.peek()?.is_some()
        {
            return Ok(());
        }
        let Some(d) = windows.peek()? else {
            return Ok(());
        };
        if d.sender == 0
            || d.flags != 0
            || d.count
                > match d.kind {
                    MAP => u16::from(MAX_SLOTS),
                    LOGIN_VIEW => 2,
                    _ => 1,
                }
        {
            windows.discard()?;
            return Ok(());
        }
        if session.is_none() && d.kind == LOGIN_VIEW && (1..=2).contains(&d.count) {
            let Some(mut message) = windows.receive()? else {
                return Ok(());
            };
            let Some(queue) = message.attachments[0].take() else {
                return Ok(());
            };
            if Endpoint::Authenticate.owner(0).ok() != Some(d.sender)
                || !queue.query::<QueueOwner>().is_ok_and(|q| q.pid == d.sender)
            {
                return Ok(());
            }
            let image = message.attachments[1].take();
            let Some((token, body)) = message.payload().split_first_chunk::<16>() else {
                return Ok(());
            };
            let background = image
                .and_then(|handle| Bitmap::decode(body, handle))
                .map(Arc::new);
            if background.is_none() && !body.is_empty() {
                return Ok(());
            }
            let mut desks = self.desktops.lock();
            desks.login.seat.login_input = background.is_some().then_some((queue, *token));
            desks.login.background = background;
            for output in self.outputs.values_mut() {
                if output.session.is_none()
                    && let Frame::Ready(mode) | Frame::Presented(mode) = output.frame
                {
                    output.damage.reset(mode.width, mode.height);
                }
            }
            return Ok(());
        }
        if d.kind == BACKGROUND_IMAGE && d.count == 1 {
            let valid = match session {
                Some(id) => member(id.get(), d.sender).unwrap_or(false),
                None => match Endpoint::Login.observe(0) {
                    Ok(login) => self.watch_owner(dispatcher, LOGIN_EXIT, &login, d.sender)?,
                    Err(_) => false,
                },
            };
            let Some(mut message) = windows.receive()? else {
                return Ok(());
            };
            if valid
                && let Some(handle) = message.attachments[0].take()
                && let Some(bitmap) = Bitmap::decode(message.payload(), handle)
            {
                match session {
                    Some(id) => {
                        if let Some(desktop) = self.desktops.lock().sessions.get_mut(&id) {
                            desktop.background = Some(Arc::new(bitmap));
                            desktop.redraw = true;
                        }
                    }
                    None => {
                        self.desktops.lock().login.background = Some(Arc::new(bitmap));
                        for output in self.outputs.values_mut() {
                            if output.session.is_none()
                                && let Frame::Ready(mode) | Frame::Presented(mode) = output.frame
                            {
                                output.damage.reset(mode.width, mode.height);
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
        if d.kind == DIRECT && d.count == 0 {
            let Some(message) = windows.receive()? else {
                return Ok(());
            };
            let Ok(bytes) = message.payload().try_into() else {
                return Ok(());
            };
            let id = u64::from_le_bytes(bytes);
            let mut desks = self.desktops.lock();
            let Some(desktop) = desks.sessions.get_mut(&session) else {
                return Ok(());
            };
            let Some(w) = desktop
                .windows
                .iter()
                .find(|w| w.id == id && w.pid == d.sender && w.role == WindowRole::Application)
            else {
                return Ok(());
            };
            let output = self
                .seat
                .as_ref()
                .filter(|b| b.started && b.session == Some(session) && b.fullscreen == 0)
                .map(|b| u64::from_le_bytes(b.token[..8].try_into().unwrap()));
            let now = monotonic()?;
            let Some(direct) = output
                .filter(|_| desktop.direct.is_none() && !w.minimized && desktop.notice.is_none())
                .map(|output| Direct {
                    window: id,
                    output,
                    owner: d.sender,
                    phase: Phase::Waiting,
                    deadline: now + Duration::from_secs(5),
                })
            else {
                let data = [id, 0, 0].map(u64::to_le_bytes);
                let _ = Message::new(DIRECT, data.as_flattened(), &[])?
                    .send(w.buffers.endpoint.as_ref().unwrap_or(&w.events));
                return Ok(());
            };
            desktop.direct = Some(direct);
            if let Some(w) = desktop.window(id) {
                w.mode = WindowMode::Fullscreen;
                w.event(Event::ConfigurationChanged);
            }
            desktop.raise(id);
            desktop.focus(Some(id));
            desktop.sync_surfaces();
            return Ok(());
        }
        if matches!(
            d.kind,
            MAP | RELEASED | CANCEL | COMPLETE | FAILED | INVALIDATE
        ) {
            if (d.kind == MAP && !(2..=u16::from(MAX_SLOTS)).contains(&d.count))
                || (d.kind != MAP && d.count != 0)
            {
                windows.discard()?;
                return Ok(());
            }
            let Some(mut message) = windows.receive()? else {
                return Ok(());
            };
            let handles = message
                .attachments
                .iter_mut()
                .filter_map(Option::take)
                .collect();
            let Some((id, body)) = message.payload().split_first_chunk::<8>() else {
                return Ok(());
            };
            let mut desks = self.desktops.lock();
            let mut budget = 512usize * 1024 * 1024;
            if d.kind == MAP {
                for w in desks.sessions.values().flat_map(|desk| &desk.windows) {
                    budget = budget.saturating_sub(w.buffers.used());
                }
            }
            if let Some(desktop) = desks.sessions.get_mut(&session)
                && let Some(w) = desktop
                    .window(u64::from_le_bytes(*id))
                    .filter(|w| w.pid == d.sender)
            {
                w.buffers.receive(d.kind, body, handles, budget);
                if d.kind == RELEASED {
                    desktop.redraw = true;
                }
            }
            return Ok(());
        }
        if d.count
            != u16::from(matches!(
                d.kind,
                window::WATCH
                    | BIND
                    | window::CREATE
                    | window::CREATE_SURFACE
                    | window::QUERY
                    | input::SUBSCRIBE
            ))
        {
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
        if d.kind == BIND {
            if let Some([id, settings]) = words(data)
                && let Some(desc) = SwapchainDesc::decode(settings)
                && desc.buffers >= 2
                && let Some(endpoint) = queue
                && let Some(desktop) = self.desktops.lock().sessions.get_mut(&session)
                && desktop.direct.is_none()
                && let Some(w) = desktop
                    .window(id)
                    .filter(|w| w.pid == d.sender && !w.shared && !w.retiring)
            {
                w.buffers.bind(desc, endpoint);
                desktop.redraw = true;
            }
            return Ok(());
        }
        if matches!(
            d.kind,
            window::CREATE | window::CREATE_SURFACE | window::WATCH
        ) {
            let Some(events) = queue else {
                return Ok(());
            };
            let watch = d.kind == window::WATCH;
            if watch && !data.is_empty() {
                return Ok(());
            }
            let mut buffering = SwapchainDesc::default();
            let creation = if watch {
                None
            } else if let Some((bytes, tail)) = data.split_first_chunk::<16>() {
                let Some((tail, settings)) = tail.split_first_chunk::<8>() else {
                    return Ok(());
                };
                let Ok(encoded) = settings.try_into() else {
                    return Ok(());
                };
                let Some(desc) = SwapchainDesc::decode(u64::from_le_bytes(encoded)) else {
                    return Ok(());
                };
                buffering = desc;
                let tail = tail.as_slice();
                let role = match tail {
                    [] => WindowRole::Application,
                    _ => {
                        let Ok(bytes) = tail.try_into() else {
                            return Ok(());
                        };
                        let Some(role) = WindowRole::decode(u64::from_le_bytes(bytes)) else {
                            return Ok(());
                        };
                        role
                    }
                };
                Some((Bounds::from_le_bytes(*bytes), role))
            } else {
                return Ok(());
            };
            if d.sender >= WINDOW_EXIT - 2
                || creation.is_some_and(|(bounds, _)| {
                    Layout::new(bounds.width, bounds.height, buffering).is_none()
                })
                || self
                    .desktops
                    .lock()
                    .sessions
                    .values()
                    .map(|s| s.windows.len() + s.observers.len())
                    .sum::<usize>()
                    >= MAX_WINDOWS
                || !member(session.get(), d.sender).unwrap_or(false)
            {
                let _ = Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?.try_send(&events);
                return Ok(());
            }
            let pid = d.sender;
            let desks = self.desktops.lock();
            let Some(desktop) = desks.sessions.get(&session) else {
                return Ok(());
            };
            let observer = desktop.observers.iter().find(|o| o.pid == pid);
            let observed = observer.is_some();
            let shared = d.kind == window::CREATE_SURFACE;
            let destination = observer.filter(|_| shared).map(|o| o.queue.clone());
            let invalid_parent = match creation.map(|(_, role)| role) {
                Some(WindowRole::Decoration { parent }) => {
                    desktop.manager != pid
                        || !desktop
                            .windows
                            .iter()
                            .any(|w| w.id == parent && w.role == WindowRole::Application)
                }
                _ => false,
            };
            if (shared
                && (!observed || creation.is_some_and(|(_, role)| role == WindowRole::Application)))
                || (watch && observed)
                || invalid_parent
            {
                let _ = Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?.try_send(&events);
                return Ok(());
            }
            let first = !observed && !desktop.windows.iter().any(|window| window.pid == pid);
            drop(desks);
            if first {
                let Ok(process) = open_process(pid) else {
                    let _ =
                        Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?.try_send(&events);
                    return Ok(());
                };
                if dispatcher
                    .on_process(WINDOW_EXIT + pid, &process, move |manager, _, _| {
                        if let Some(desktop) = manager.desktops.lock().sessions.get_mut(&session) {
                            desktop.remove(pid, None);
                        }
                        Ok(())
                    })
                    .is_err()
                {
                    let _ =
                        Message::new(window::CREATED, &0u64.to_le_bytes(), &[])?.try_send(&events);
                    return Ok(());
                }
            }
            let mut desks = self.desktops.lock();
            let Some(desktop) = desks.sessions.get_mut(&session) else {
                return Ok(());
            };
            let Some((bounds, role)) = creation else {
                desktop.observers.push(Observer {
                    pid,
                    queue: Arc::new(events),
                    pending: true,
                });
                return Ok(());
            };
            let id = self.next_window + 1;
            if id >= WINDOW_EXIT - 2 {
                return Ok(());
            }
            self.next_window = id;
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
                role,
                title: [0; window::TITLE_BYTES],
                normal_bounds: bounds,
                minimized: false,
                retiring: false,
                mode: WindowMode::Normal,
                id,
                pid: d.sender,
                bounds,
                events: destination.unwrap_or_else(|| Arc::new(events)),
                shared,
                raw: None,
                reset: false,
                retry_at: Duration::ZERO,
                buffers: Buffers::new(buffering),
            });
            desktop.restack();
            desktop.sync_surfaces();
            if desktop.seat.focus.is_none() {
                desktop.focus(None);
            }
            desktop.hover();
            return Ok(());
        }
        if d.kind == window::UNWATCH {
            let mut desks = self.desktops.lock();
            if let Some(desktop) = desks.sessions.get_mut(&session)
                && let Some(index) = desktop.observers.iter().position(|o| o.pid == d.sender)
            {
                desktop.observers.remove(index);
                desktop.windows.retain(|w| w.pid != d.sender || !w.shared);
                if desktop.manager == d.sender {
                    desktop.manager = 0;
                }
                desktop.changed();
                desktop.hover();
                if !desktop.windows.iter().any(|w| w.pid == d.sender) && desktop.manager != d.sender
                {
                    drop(desks);
                    dispatcher.cancel(WINDOW_EXIT + d.sender)?;
                }
            }
            return Ok(());
        }
        let Some((id, body)) = data.split_first_chunk::<8>() else {
            return Ok(());
        };
        let id = u64::from_le_bytes(*id);
        if d.kind == input::SUBSCRIBE && !member(session.get(), d.sender).unwrap_or(false) {
            if let Some(queue) = queue {
                let _ = Message::new(input::REJECTED, &[], &[])?.try_send(&queue);
            }
            return Ok(());
        }
        let mut desks = self.desktops.lock();
        let Some(desktop) = desks.sessions.get_mut(&session) else {
            return Ok(());
        };
        if d.kind == window::QUERY
            && let Some(queue) = queue
        {
            if let Some(w) = desktop
                .windows
                .iter()
                .find(|w| w.id == id && w.pid == d.sender)
            {
                let _ = Message::new(window::QUERY, &w.info(desktop.seat.focus).encode(), &[])?
                    .try_send(&queue);
            }
            return Ok(());
        }
        if d.kind == window::BEGIN_DRAG
            && desktop.manager == d.sender
            && let [edges] = body
        {
            if edges & !15 != 0 || edges & 3 == 3 || edges & 12 == 12 {
                return Ok(());
            }
            if let Some(surface) = desktop.seat.drag
                && desktop.windows.iter().any(|w| {
                    w.id == surface
                        && w.role == WindowRole::Decoration { parent: id }
                        && w.pid == d.sender
                })
                && let Some(w) = desktop
                    .windows
                    .iter()
                    .find(|w| w.id == id && w.mode == WindowMode::Normal && !w.minimized)
            {
                desktop.seat.interaction = Some((id, *edges, desktop.seat.pointer, w.bounds));
            }
            return Ok(());
        }
        if d.kind == window::OUTPUT_LAYOUT {
            let (records, tail) = body.as_chunks::<{ window::Output::SIZE }>();
            if desktop.manager != d.sender
                || desktop.revision != id
                || !tail.is_empty()
                || records.len() != desktop.topology.len()
                || records.is_empty()
            {
                return Ok(());
            }
            let mut changes = Vec::new();
            let mut budget = 512usize * 1024 * 1024;
            for record in records {
                let Some(next) = window::Output::decode(record) else {
                    return Ok(());
                };
                if !(500..=4000).contains(&next.scale_milli)
                    || next.transform > 7
                    || !(0..=65535).contains(&next.bounds.x)
                    || !(0..=65535).contains(&next.bounds.y)
                    || changes.iter().any(
                        |(old, _, _): &(window::Output, Option<ImageDesc>, Vec<u32>)| {
                            old.id == next.id
                        },
                    )
                {
                    return Ok(());
                }
                let Some(output) = self
                    .outputs
                    .get(&next.id)
                    .filter(|o| o.session == Some(session) && o.generation == next.generation)
                else {
                    return Ok(());
                };
                let Some(images) = &output.images else {
                    return Ok(());
                };
                let physical = images.image();
                let mut scratch = Vec::new();
                let logical = if next.scale_milli == 1000 && next.transform == 0 {
                    None
                } else {
                    let (w, h) = if next.transform & 1 == 0 {
                        (physical.width, physical.height)
                    } else {
                        (physical.height, physical.width)
                    };
                    let size =
                        |v: u32| (u64::from(v) * 1000 / u64::from(next.scale_milli)).max(1) as u32;
                    let Some(desc) = ImageDesc::linear(size(w), size(h)) else {
                        return Ok(());
                    };
                    if desc.size as usize > budget
                        || scratch.try_reserve_exact(desc.size as usize / 4).is_err()
                    {
                        return Ok(());
                    }
                    budget -= desc.size as usize;
                    scratch.resize(desc.size as usize / 4, 0);
                    Some(desc)
                };
                changes.push((next, logical, scratch));
            }
            for (next, logical, scratch) in changes {
                let output = self.outputs.get_mut(&next.id).unwrap();
                let mode = logical.unwrap_or(output.images.as_ref().unwrap().image());
                output.placement = Some((next.bounds.x, next.bounds.y));
                output.scale = next.scale_milli;
                output.transform = next.transform;
                output.logical = logical;
                output.scratch = scratch;
                output.damage.reset(mode.width, mode.height);
                for stale in &mut output.stale {
                    stale.reset(mode.width, mode.height);
                }
            }
            desktop.changed();
            return Ok(());
        }
        if d.kind == window::CONFIGURE {
            let (changes, tail) = body.as_chunks::<24>();
            if desktop.manager != d.sender
                || id != desktop.revision
                || changes.is_empty()
                || !tail.is_empty()
                || changes.len() > MAX_WINDOWS
            {
                return Ok(());
            }
            let mut pending = Vec::with_capacity(changes.len());
            for record in changes {
                let target = u64::from_le_bytes(record[..8].try_into()?);
                let bounds = Bounds::from_le_bytes(record[8..].try_into()?);
                let Some(index) = desktop.windows.iter().position(|w| w.id == target) else {
                    return Ok(());
                };
                if !bounds.valid() || pending.iter().any(|(i, _)| *i == index) {
                    return Ok(());
                }
                pending.push((index, bounds));
            }
            for (index, bounds) in pending {
                let w = &mut desktop.windows[index];
                if matches!(w.role, WindowRole::Decoration { .. })
                    || (w.mode == WindowMode::Normal && w.role == WindowRole::Application)
                {
                    w.normal_bounds = bounds;
                }
                w.bounds = bounds;
                w.event(Event::ConfigurationChanged);
            }
            desktop.sync_surfaces();
            return Ok(());
        }
        if d.kind == window::REQUEST {
            let privileged = desktop.manager == d.sender;
            if !desktop.observers.iter().any(|o| o.pid == d.sender)
                && !desktop
                    .windows
                    .iter()
                    .any(|w| w.id == id && w.pid == d.sender)
            {
                return Ok(());
            }
            let focused = desktop.seat.focus == Some(id);
            let Some(w) = desktop.window(id) else {
                return Ok(());
            };
            if w.role != WindowRole::Application {
                return Ok(());
            }
            let [code] = body else { return Ok(()) };
            let Some(request) = [
                WindowRequest::Activate,
                WindowRequest::Minimize,
                WindowRequest::Maximize,
                WindowRequest::Restore,
                WindowRequest::Fullscreen,
                WindowRequest::Close,
                WindowRequest::Focus,
                WindowRequest::Raise,
            ]
            .get(*code as usize) else {
                return Ok(());
            };
            match request {
                WindowRequest::Close => {
                    w.event(Event::CloseRequested);
                    return Ok(());
                }
                WindowRequest::Focus if privileged && !w.minimized => desktop.focus(Some(id)),
                WindowRequest::Raise if privileged => desktop.raise(id),
                WindowRequest::Focus | WindowRequest::Raise => return Ok(()),
                WindowRequest::Minimize => {
                    w.minimized = true;
                    w.event(Event::ConfigurationChanged);
                    if focused {
                        desktop.focus(None)
                    }
                }
                _ => {
                    match request {
                        WindowRequest::Maximize => w.mode = WindowMode::Maximized,
                        WindowRequest::Fullscreen => {
                            if privileged || w.pid == d.sender {
                                let _ =
                                    Message::new(window::REQUEST, &[*code], &[])?.send(&w.events);
                            }
                            return Ok(());
                        }
                        WindowRequest::Restore if !w.minimized => {
                            w.mode = WindowMode::Normal;
                            w.bounds = w.normal_bounds;
                        }
                        _ => {}
                    }
                    w.minimized = false;
                    w.event(Event::ConfigurationChanged);
                    desktop.raise(id);
                    desktop.focus(Some(id));
                }
            }
            desktop.sync_surfaces();
            return Ok(());
        }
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
            window::TITLE
                if body.len() <= window::TITLE_BYTES
                    && !body.contains(&0)
                    && core::str::from_utf8(body).is_ok() =>
            {
                window.title.fill(0);
                window.title[..body.len()].copy_from_slice(body);
                desktop.changed();
            }
            window::DESTROY if body.is_empty() => {
                desktop.remove(d.sender, Some(id));
                if !desktop.windows.iter().any(|window| window.pid == d.sender)
                    && !desktop.observers.iter().any(|o| o.pid == d.sender)
                    && desktop.manager != d.sender
                {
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
                            notify(&self.input_wake)?;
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
                        notify(&self.input_wake)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
