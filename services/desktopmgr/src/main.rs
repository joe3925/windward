#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod desktop;
mod input;

use desktop::{Desktop, MAX_WINDOWS};
use input::{Binding, notify, stream};

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::num::NonZeroU64;
use spin::RelaxStrategy;
use spin::mutex::Mutex;
use user_api::io::{BlockingQueue, IoDomain, Operation};
use user_api::memory::View;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::{ObjectRights, Principal};
use user_api::system::registry_watch;
use user_api::user_types::device::display::DisplayMode;
use user_api::user_types::object::QueueOwner;
use user_api::{Handle, thread};
use user_rt::{Dispatcher, Startup, spawn_thread};
use user_std::input::{CURSORS, CursorImage, input_notifications};
use user_std::io::Events;
use user_std::ipc::{Packet, words};
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent};
use windward_protocol::display;
use windward_protocol::session::{
    ACTIVATE, CLOSE_DESKTOP, CREATE_DESKTOP, DESKTOP_CLOSED, DESKTOP_READY, MAX_DESKTOPS,
};
use windward_protocol::window::Bounds;

user_rt::service_entry!(run);

const DISPLAY_EXIT: u64 = 3;
const MANAGER_EXIT: u64 = 4;
const LOGIN_EXIT: u64 = 5;
const CONTROL: u64 = 6;
const PRESENTATION: u64 = 7;
const REDRAW: u64 = 8;
const CURSOR_CHANGE: u64 = 9;
const WINDOWS: u64 = 10;
const WINDOW_EXIT: u64 = 1 << 63;

struct Output {
    session: Option<NonZeroU64>,
    generation: u64,
    token: [u8; 16],
    presentation: Handle,
    frame: Frame,
    drawn: Vec<Bounds>,
    view: Option<Arc<View>>,
}

enum Frame {
    Connecting,
    Waiting(DisplayMode),
    Mapping(DisplayMode),
    Ready(DisplayMode),
    Presented(DisplayMode),
}

struct Yield;

impl RelaxStrategy for Yield {
    fn relax() {
        let _ = thread::yield_now();
    }
}

#[derive(Default)]
struct Desktops {
    login: Desktop,
    sessions: BTreeMap<NonZeroU64, Desktop>,
    active: Option<NonZeroU64>,
    epoch: u64,
    shutdown: bool,
}

impl Desktops {
    fn desktop_mut(&mut self, session: Option<NonZeroU64>) -> Option<&mut Desktop> {
        match session {
            Some(id) => self.sessions.get_mut(&id),
            None => Some(&mut self.login),
        }
    }
}

struct DesktopManager {
    cursor_image: Arc<CursorImage>,
    outputs: BTreeMap<u64, Output>,
    desktops: Arc<Mutex<Desktops, Yield>>,
    io: BlockingQueue,
    input_thread: Handle,
    input_wake: Handle,
    seat: Option<Binding>,
    input_generation: u64,
    next_window: u64,
    display_pid: u64,
    manager_pid: u64,
    login_pid: u64,
}

impl Drop for DesktopManager {
    fn drop(&mut self) {
        self.desktops.lock().shutdown = true;
        if notify(&self.input_wake).is_ok() {
            let _ = self.io.execute(Operation::thread_wait(&self.input_thread));
        }
    }
}

fn run(_startup: Startup<'_>, service: Service) -> Result<()> {
    let domain = IoDomain::new(0)?;
    let changes = MessageQueue::create(QueueConfig::new(4, 4096))?;
    registry_watch(CURSORS, &changes)?;
    let cursor_image = Arc::new(CursorImage::load("Arrow")?);
    let mut dispatcher = Dispatcher::<DesktopManager>::with_domain(
        &domain,
        MAX_DESKTOPS + MAX_WINDOWS + WINDOWS as usize,
    )?;
    let replies = MessageQueue::create(QueueConfig::new(128, 8192))?;
    let control =
        Endpoint::DesktopControl.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    dispatcher.on_queue(PRESENTATION, replies, DesktopManager::presentation)?;
    dispatcher.on_message(CONTROL, control, DesktopManager::control)?;
    DesktopManager::open_windows(&mut dispatcher, WINDOWS, None)?;
    dispatcher.on_service(service, |_, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            dispatcher.stop();
        }
        Ok(())
    })?;
    let redraw = input_notifications()?;
    let repaint = redraw.handle().duplicate(ObjectRights::SUBMIT)?;
    dispatcher.on_queue(REDRAW, redraw, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    dispatcher.on_queue(CURSOR_CHANGE, changes, |manager, _, queue| {
        while queue.discard()? {}
        match CursorImage::load("Arrow") {
            Ok(image) => {
                manager.cursor_image = Arc::new(image);
                for output in manager.outputs.values_mut() {
                    if let Frame::Presented(mode) = output.frame {
                        output.frame = Frame::Ready(mode);
                    }
                }
            }
            Err(error) => user_std::log!("cursor reload failed: {error}"),
        }
        Ok(())
    })?;
    dispatcher.before_wait(DesktopManager::render);
    let desktops = Arc::new(Mutex::new(Desktops::default()));
    let io = BlockingQueue::new(&domain)?;
    let notifications = input_notifications()?;
    let input_wake = notifications.handle().duplicate(ObjectRights::SUBMIT)?;
    let mut worker = stream::Worker {
        desktops: desktops.clone(),
        io: BlockingQueue::new(&domain)?,
        events: Events::new(&domain, 1)?,
        notifications,
        repaint,
        stream: None,
    };
    let input_thread = spawn_thread(move || {
        let result = worker.run();
        if let Some(stream) = worker.stream.take() {
            let _ = stream.release(&mut worker.io);
        }
        if let Err(error) = result {
            user_std::log!("desktop input failed: {error}");
            user_rt::exit(1);
        }
        Ok(())
    })?;
    dispatcher.spawn(DesktopManager {
        cursor_image,
        outputs: BTreeMap::new(),
        desktops,
        io,
        input_wake,
        input_thread,
        seat: None,
        input_generation: 0,
        next_window: 0,
        display_pid: 0,
        manager_pid: 0,
        login_pid: 0,
    })?;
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
                self.stop_input()?;
                self.outputs.clear();
                self.input_generation = 0;
                self.display_pid = pid;
            }
            MANAGER_EXIT => {
                self.stop_input()?;
                self.outputs.clear();
                let sessions = core::mem::take(&mut self.desktops.lock().sessions);
                for (id, desktop) in sessions {
                    dispatcher.cancel(WINDOWS + id.get())?;
                    for window in &desktop.windows {
                        dispatcher.cancel(WINDOW_EXIT + window.pid)?;
                    }
                }
                self.manager_pid = pid;
            }
            LOGIN_EXIT => {
                if self.login_pid != 0 {
                    if self
                        .seat
                        .as_ref()
                        .is_some_and(|binding| binding.session.is_none())
                    {
                        self.stop_input()?;
                    }
                    self.desktops.lock().login = Desktop::default();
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
            || !matches!(
                packet.kind,
                CREATE_DESKTOP | CLOSE_DESKTOP | ACTIVATE | display::ACTIVATE_INPUT
            )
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
                if key >= WINDOW_EXIT {
                    return Ok(());
                }
                let Some(session) = NonZeroU64::new(id) else {
                    return Ok(());
                };
                let reply = if packet.kind == CREATE_DESKTOP {
                    let desks = self.desktops.lock();
                    if !desks.sessions.contains_key(&session) {
                        let full = desks.sessions.len() >= MAX_DESKTOPS;
                        drop(desks);
                        if full || Self::open_windows(dispatcher, key, Some(session)).is_err() {
                            return Ok(());
                        }
                        self.desktops
                            .lock()
                            .sessions
                            .insert(session, Desktop::default());
                    }
                    DESKTOP_READY
                } else {
                    if self
                        .seat
                        .as_ref()
                        .is_some_and(|seat| seat.session == Some(session))
                    {
                        self.stop_input()?;
                    }
                    dispatcher.cancel(key)?;
                    self.outputs
                        .retain(|_, output| output.session != Some(session));
                    let desktop = self.desktops.lock().sessions.remove(&session);
                    if let Some(desktop) = desktop {
                        for window in desktop.windows {
                            dispatcher.cancel(WINDOW_EXIT + window.pid)?;
                        }
                    }
                    DESKTOP_CLOSED
                };
                let _ = Message::new(reply, &packet.data, &[])?.send(&control);
            }
            display::ACTIVATE_INPUT => {
                let Some([_, generation, pid, session, fullscreen]) = words(&packet.data) else {
                    return Ok(());
                };
                let session = NonZeroU64::new(session);
                let Ok(presentation) = Endpoint::DisplayPresentation.open(0) else {
                    return Ok(());
                };
                if (session.is_none() && fullscreen != 0)
                    || session.is_some_and(|id| !self.desktops.lock().sessions.contains_key(&id))
                    || !self.watch_owner(dispatcher, DISPLAY_EXIT, &presentation, pid)?
                    || generation <= self.input_generation
                {
                    return Ok(());
                }
                self.stop_input()?;
                let token: [u8; 16] = packet.data[..16].try_into()?;
                let grant = [Grant::queue(dispatcher.queue(PRESENTATION)?.handle())];
                if Message::new(display::BIND_INPUT, &token, &grant)?
                    .send(&presentation)
                    .is_ok()
                {
                    self.input_generation = generation;
                    self.seat = Some(Binding {
                        session,
                        token,
                        fullscreen,
                        started: false,
                    });
                }
            }
            ACTIVATE => {
                let Some([id, generation, pid, session]) = words(&packet.data) else {
                    return Ok(());
                };
                let session = NonZeroU64::new(session);
                if pid == 0
                    || generation == 0
                    || session.is_some_and(|s| !self.desktops.lock().sessions.contains_key(&s))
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
                    if self
                        .seat
                        .as_ref()
                        .is_some_and(|binding| binding.started && binding.token[..8] == token[..8])
                    {
                        self.stop_input()?;
                    }
                    self.outputs.insert(
                        id,
                        Output {
                            session,
                            generation,
                            token,
                            presentation,
                            frame: Frame::Connecting,
                            drawn: Vec::new(),
                            view: None,
                        },
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }
}
