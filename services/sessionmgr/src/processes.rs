use crate::Manager;
use crate::ipc::{deliver, respond};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::time::Duration;
use user_api::Handle;
use user_api::io::{BlockingQueue, Operation};
use user_api::message::{Message, QueueConfig};
use user_api::object::{ObjectRights, Principal};
use user_api::process::{self, Child, Launch, ProcessExitStatus};
use user_api::system::monotonic;
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_rt::Dispatcher;
use user_std::log;
use user_std::object::{Directory, Endpoint};
use user_std::process::open_process;
use user_std::service::{Result, SHUTDOWN};
use windward_protocol::session::{CLOSE_DESKTOP, CREATE_DESKTOP, MAX_DESKTOPS};

pub const EXIT_BASE: u64 = 32;
pub const LAUNCH: u64 = 1 << 63;
pub const PUBLISH: ObjectRights = ObjectRights::CREATE_CHILD.union(ObjectRights::REMOVE_CHILD);
const GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Terminal,
    Application { launch: u64, elevated: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Starting,
    Active,
    Locked,
    Closing,
}

pub struct Member {
    pub child: Child,
    pub context: Handle,
    pub role: Role,
    pub inbox: Option<Handle>,
    pub completed: VecDeque<(u64, ProcessExitStatus)>,
    deadline: Option<Duration>,
}

impl Member {
    pub fn stop(&mut self, now: Duration) {
        if self.deadline.is_none() {
            let sent = self.inbox.as_ref().is_some_and(|inbox| {
                Message::new(SHUTDOWN, &[], &[])
                    .and_then(|m| m.send(inbox))
                    .is_ok()
            });
            self.deadline = Some(if sent { now + GRACE } else { now });
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum DesktopState {
    Detached,
    Creating,
    Ready,
    Closing,
}

pub struct Desktop {
    pub directory: Handle,
    pub state: DesktopState,
    pub retry_at: Duration,
}

pub enum Owner {
    User(String),
    Approval(u64),
}

pub struct Session {
    pub owner: Owner,
    pub state: State,
    pub directory: Handle,
    pub desktop: Option<Desktop>,
    pub processes: BTreeMap<u64, Member>,
    withdraw_until: Option<Duration>,
}

impl Session {
    pub fn withdraw(&mut self, now: Duration) {
        self.state = State::Closing;
        self.withdraw_until = Some(now + GRACE);
    }
}

pub struct Ticket {
    pub owner: u64,
    pub waiter: Option<Handle>,
}

pub struct Processes {
    pub root: Handle,
    pub sessions: BTreeMap<u64, Session>,
    pub membership: BTreeMap<u64, u64>,
    pub tickets: BTreeMap<u64, Ticket>,
    pub last_launch: u64,
    pub io: BlockingQueue,
    pub limit: usize,
    pub terminal: Option<String>,
    pub working_directory: String,
    pub desktop_pid: u64,
    pub desktop_process: Option<Handle>,
}

pub struct Command<'a> {
    pub directory: &'a str,
    pub arguments: &'a [u8],
    pub environment: &'a [u8],
}

impl Processes {
    pub fn create(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        id: u64,
        owner: Owner,
        graphical: bool,
    ) -> Result<()> {
        if id == 0 || id >= LAUNCH || self.sessions.contains_key(&id) {
            return Err("invalid session ID".into());
        }
        if self.sessions.len() >= MAX_DESKTOPS {
            return Err("session limit reached".into());
        }
        let name = id.to_string();
        let desktop_name = graphical.then(|| Directory::Desktop.name()).transpose()?;
        let directory = self.root.create_directory(&name)?;
        let setup = (|| -> Result<_> {
            let desktop = if let Some(component) = &desktop_name {
                let child = directory.create_directory(component)?;
                child.set_access(Principal::Everyone, ObjectRights::TRAVERSE)?;
                Some(Desktop {
                    directory: child,
                    state: DesktopState::Detached,
                    retry_at: Duration::ZERO,
                })
            } else {
                None
            };
            match owner {
                Owner::User(_) => {
                    let launch = Endpoint::SessionLaunch.publish(
                        id,
                        Principal::Everyone,
                        QueueConfig::new(128, MAX_MESSAGE_BYTES),
                    )?;
                    dispatcher.on_message(
                        LAUNCH | id,
                        launch,
                        move |state, dispatcher, packet| {
                            state.request(dispatcher, packet, Some(id));
                            Ok(())
                        },
                    )?;
                }
                Owner::Approval(pid) => {
                    let provider = open_process(pid)?;
                    directory.set_access(Principal::Process(&provider), ObjectRights::TRAVERSE)?;
                }
            }
            Ok(desktop)
        })();
        let desktop = match setup {
            Ok(desktop) => desktop,
            Err(error) => {
                if let Some(component) = desktop_name {
                    let _ = directory.remove(&component);
                }
                let _ = self.root.remove(&name);
                return Err(error);
            }
        };
        self.sessions.insert(
            id,
            Session {
                owner,
                state: State::Starting,
                directory,
                desktop,
                processes: BTreeMap::new(),
                withdraw_until: None,
            },
        );
        log!("sessionmgr: created session {id}");
        Ok(())
    }

    pub fn spawn(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        id: u64,
        role: Role,
        context: Handle,
        command: Command<'_>,
    ) -> Result<u64> {
        if self.membership.len() >= self.limit {
            return Err("session process limit reached".into());
        }
        let session = self.sessions.get_mut(&id).ok_or("unknown session")?;
        if !matches!(session.owner, Owner::User(_))
            || session.state == State::Closing
            || session.processes.values().any(|m| m.role == role)
        {
            return Err("session cannot accept this process".into());
        }
        let launch = Launch::with_context(&context)
            .working_directory(command.directory)?
            .arguments(command.arguments)
            .environment(command.environment);
        let member = Principal::Identity(&context);
        session
            .directory
            .set_access(member, ObjectRights::TRAVERSE)?;
        let child = match launch.spawn(&mut self.io) {
            Ok(child) => child,
            Err(error) => {
                session
                    .directory
                    .set_access(member, ObjectRights::empty())?;
                return Err(error.into());
            }
        };
        let pid = child.id();
        if let Err(error) =
            dispatcher.on_process(EXIT_BASE + pid, child.handle(), move |state, _, event| {
                let Manager {
                    controller,
                    processes,
                } = state;
                let status = process::exit_status(&event)?;
                let id = processes.membership.remove(&pid).ok_or("untracked child")?;
                let session = processes.sessions.get_mut(&id).ok_or("missing session")?;
                let member = session.processes.remove(&pid).ok_or("missing child")?;
                session
                    .directory
                    .set_access(Principal::Identity(&member.context), ObjectRights::empty())?;
                log!(
                    "sessionmgr: PID {pid} exited ({:?} {})",
                    status.reason,
                    status.code
                );
                processes.tickets.retain(|_, ticket| ticket.owner != pid);
                match member.role {
                    Role::Application { launch, .. } => {
                        for output in controller.screen.outputs.values_mut() {
                            if output.fullscreen == pid {
                                output.set_writer(0);
                            }
                        }
                        if let Some(ticket) = processes.tickets.remove(&launch)
                            && let Some(owner) = session.processes.get_mut(&ticket.owner)
                        {
                            if owner.completed.len() == processes.limit {
                                owner.completed.pop_front();
                            }
                            owner.completed.push_back((launch, status));
                            if let Some(queue) = ticket.waiter {
                                deliver(&queue, status);
                            }
                        }
                    }
                    Role::Terminal => session.withdraw(monotonic()?),
                }
                Ok(())
            })
        {
            let _ = self
                .io
                .execute(unsafe { Operation::destroy(child.handle()) });
            session
                .directory
                .set_access(member, ObjectRights::empty())?;
            return Err(error);
        }
        session.processes.insert(
            pid,
            Member {
                child,
                context,
                role,
                inbox: None,
                completed: VecDeque::new(),
                deadline: None,
            },
        );
        self.membership.insert(pid, id);
        log!("sessionmgr: session {id} started {role:?} (PID {pid})");
        Ok(pid)
    }

    pub fn maintain(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        control: Option<&Handle>,
        cleared: bool,
        now: Duration,
    ) -> Result<()> {
        let mut remove = Vec::new();
        for (&id, session) in &mut self.sessions {
            let closing = session.state == State::Closing;
            if session
                .withdraw_until
                .is_some_and(|at| cleared || now >= at)
            {
                session.withdraw_until = None;
                for member in session.processes.values_mut() {
                    member.stop(now);
                }
            }
            for member in session.processes.values_mut() {
                if member.deadline.is_some_and(|deadline| now >= deadline) {
                    let result = self
                        .io
                        .execute(unsafe { Operation::destroy(member.child.handle()) });
                    member.deadline = result.is_err().then_some(now + GRACE);
                }
            }
            if let Some(desktop) = &mut session.desktop
                && let (Some(queue), Some(process)) = (control, &self.desktop_process)
                && now >= desktop.retry_at
            {
                if closing
                    && session.withdraw_until.is_none()
                    && desktop.state != DesktopState::Detached
                {
                    if respond(queue, CLOSE_DESKTOP, [id]) {
                        desktop.state = DesktopState::Closing;
                    }
                    desktop.retry_at = now + GRACE;
                } else if !closing && desktop.state != DesktopState::Ready {
                    if desktop.state == DesktopState::Detached {
                        let principal = Principal::Process(process);
                        session
                            .directory
                            .set_access(principal, ObjectRights::TRAVERSE)?;
                        desktop
                            .directory
                            .set_access(principal, PUBLISH | ObjectRights::TRAVERSE)?;
                    }
                    if respond(queue, CREATE_DESKTOP, [id]) {
                        desktop.state = DesktopState::Creating;
                    }
                    desktop.retry_at = now + GRACE;
                }
            }
            if !closing || !session.processes.is_empty() || session.withdraw_until.is_some() {
                continue;
            }
            if matches!(session.owner, Owner::User(_)) {
                dispatcher.cancel(LAUNCH | id)?;
            }
            if let Some(desktop) = &session.desktop {
                if desktop.state != DesktopState::Detached
                    || session
                        .directory
                        .remove(&Directory::Desktop.name()?)
                        .is_err()
                {
                    continue;
                }
                session.desktop = None;
            }
            if self.root.remove(&id.to_string()).is_ok() {
                remove.push(id);
            }
        }
        for id in remove {
            self.sessions.remove(&id);
            log!("sessionmgr: removed session {id}");
        }
        Ok(())
    }
}
