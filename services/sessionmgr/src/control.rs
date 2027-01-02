use crate::approval::Approval;
use crate::ipc::{path, respond};
use crate::processes::{Command, DesktopState, LAUNCH, Owner, Processes, Role, State};
use crate::screen::Screen;
use crate::{DESKTOP_EXIT, Manager};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;
use registry_format::value::Value;
use user_api::Handle;
use user_api::message::Message;
use user_api::object::{ObjectRights, Principal};
use user_api::security::{Privileges, create_context};
use user_api::user_types::object::QueueOwner;
use user_rt::Dispatcher;
use user_std::abi::{OK, SESSION_ACCESS_DENIED, SESSION_UNAVAILABLE};
use user_std::ipc::{Packet, words};
use user_std::log;
use user_std::object::{Directory, Endpoint};
use user_std::policy::{ALLOW_LAUNCH, Policy, WINDOW_MANAGER};
use user_std::process::open_process;
use user_std::registry::{read_key, set_value};
use user_std::service::Result;
use windward_protocol::session::{
    ACCOUNT_CLOSED, ACCOUNT_LOGOUT, APPROVAL_CHALLENGE, APPROVAL_DECISION, APPROVAL_READY,
    AUTH_BEGIN, AUTH_CANCEL, AUTH_PENDING, AUTH_RESULT, AccountIdentity, DESKTOP_CLOSED,
    DESKTOP_READY, FULLSCREEN, LOCK, LOGIN_PID, LOGOUT, LOGOUT_NOTICE, PROMPT, REGISTER, SWITCH,
};
use windward_protocol::window::{ASSIGN_MANAGER, MANAGER_READY, SET_MANAGER};

#[derive(Default)]
pub struct Control {
    pub active: Option<u64>,
    pub approval: Option<Approval>,
    pub screen: Screen,
    pub auth: u64,
    pub login: u64,
    pub shutdown: bool,
    pub desktop_control: Option<Handle>,
    login_inbox: Option<Handle>,
    provider: Option<Handle>,
    notify_provider: bool,
    pending: Option<Attempt>,
    prompted: bool,
    retry_at: Duration,
    sequence: u64,
    last_session: u64,
}

struct Attempt {
    token: [u8; 16],
    expires: Duration,
    terminal: bool,
}

fn manager_change_allowed(identity: &AccountIdentity) -> bool {
    Policy::load()
        .and_then(|policy| {
            policy
                .for_user(identity.user, &identity.groups)?
                .allows_manager_change()
        })
        .unwrap_or(false)
}

impl Control {
    pub fn allocate_session(&mut self) -> Option<u64> {
        loop {
            self.last_session = self.last_session.checked_add(1).filter(|id| *id < LAUNCH)?;
            if Directory::Session
                .open(self.last_session, ObjectRights::OBSERVE)
                .is_err()
            {
                return Some(self.last_session);
            }
        }
    }

    pub fn set_inbox(&mut self, endpoint: Endpoint, pid: u64, inbox: Option<Handle>) {
        self.cancel();
        if endpoint == Endpoint::Login {
            self.login = pid;
            self.login_inbox = inbox;
            if self.active.is_none() {
                self.screen.select(0, None);
            }
        } else {
            self.auth = pid;
            self.provider = inbox;
        }
        self.notify_provider = self.provider.is_some();
    }

    pub fn cancel(&mut self) {
        if let Some(pending) = self.pending.take()
            && let Some(provider) = &self.provider
        {
            let _ = Message::new(AUTH_CANCEL, &pending.token, &[]).and_then(|m| m.send(provider));
        }
        self.prompted = false;
    }

    pub fn lock(&mut self, processes: &mut Processes) {
        if let Some(id) = self.active.take()
            && let Some(session) = processes.sessions.get_mut(&id)
            && session.state != State::Closing
        {
            session.state = State::Locked;
            log!("sessionmgr: locked session {id}");
        }
        self.cancel();
        self.screen.select(0, None);
    }

    fn can_authenticate(&self, processes: &Processes) -> bool {
        self.active.is_none()
            && self.auth != 0
            && self.login_inbox.is_some()
            && self.provider.is_some()
            && !self.notify_provider
            && (self.screen.visible() || (processes.terminal.is_some() && self.screen.headless()))
    }

    pub fn refresh(
        &mut self,
        processes: &mut Processes,
        dispatcher: &mut Dispatcher<Manager>,
        now: Duration,
    ) -> Result<()> {
        if let Some(id) = self.active
            && processes
                .sessions
                .get(&id)
                .is_none_or(|s| s.state == State::Closing)
        {
            self.lock(processes);
        }
        if self.desktop_control.is_none()
            && let Ok(control) = Endpoint::DesktopControl.open(0)
            && let Ok(QueueOwner { pid }) = control.query()
            && let Ok(process) = open_process(pid)
        {
            dispatcher.on_process(DESKTOP_EXIT, &process, |state, _, _| {
                let Manager {
                    controller,
                    processes,
                } = state;
                if controller
                    .active
                    .is_some_and(|id| processes.sessions[&id].desktop.is_some())
                {
                    controller.lock(processes);
                } else {
                    controller.cancel();
                }
                controller.desktop_control = None;
                processes.desktop_pid = 0;
                if let Some(old) = processes.desktop_process.take() {
                    let principal = Principal::Process(&old);
                    for session in processes.sessions.values_mut() {
                        if let Some(desktop) = &mut session.desktop {
                            session
                                .directory
                                .set_access(principal, ObjectRights::empty())?;
                            desktop
                                .directory
                                .set_access(principal, ObjectRights::empty())?;
                            desktop.state = DesktopState::Detached;
                            desktop.retry_at = Duration::ZERO;
                        }
                    }
                }
                Ok(())
            })?;
            processes.desktop_pid = pid;
            processes.desktop_process = Some(process);
            self.desktop_control = Some(control);
        }
        self.update_approval(processes, dispatcher, now, None);
        let selected = self
            .approval
            .as_ref()
            .and_then(Approval::selected_desktop)
            .or(self.active);
        let show_desktop = match selected {
            None => self.login_inbox.is_some(),
            Some(id) => processes.sessions[&id]
                .desktop
                .as_ref()
                .is_some_and(|d| d.state == DesktopState::Ready),
        };
        let desktop = if !self.shutdown && show_desktop && self.desktop_control.is_some() {
            processes.desktop_pid
        } else {
            0
        };
        self.screen.select(desktop, selected);
        self.screen.update(dispatcher, now)?;
        processes.maintain(
            dispatcher,
            self.desktop_control.as_ref(),
            self.screen.cleared(),
            now,
        )?;
        if self.shutdown {
            self.cancel();
            return Ok(());
        }
        if let Some(id) = self.active
            && let Some(session) = processes.sessions.get_mut(&id)
            && session.state == State::Starting
            && (session.desktop.is_none() || self.screen.visible())
        {
            session.state = State::Active;
            log!("sessionmgr: activated session {id}");
        }
        if let Some(id) = self.active
            && let Some(session) = processes.sessions.get_mut(&id)
            && session.state != State::Closing
            && let Owner::User(user) = session.owner
            && let Some(desktop) = &mut session.desktop
            && desktop.state == DesktopState::Ready
        {
            if let Some(candidate) = &desktop.candidate {
                if now >= candidate.expires
                    && let Some(member) = session.processes.get_mut(&candidate.pid)
                {
                    member.stop(now);
                }
            } else if now >= desktop.restart_at {
                let running = session
                    .processes
                    .values()
                    .any(|m| m.role == Role::WindowManager);
                if !running || desktop.policy_changed {
                    desktop.restart_at = now + Duration::from_secs(3);
                    let result = (|| -> Result<String> {
                        let policy = Policy::load()?;
                        let rules = policy.for_user(user, &session.identity.groups)?;
                        let preference;
                        let manager = match rules.string(WINDOW_MANAGER)? {
                            Some(required) => required,
                            None => {
                                preference = read_key(&format!("USERS/{user}/Desktop"))?;
                                preference
                                    .string("WindowManager")
                                    .ok_or("missing window manager")?
                            }
                        };
                        path(manager.as_bytes(), None)
                            .filter(|s| s.ends_with(".exe"))
                            .ok_or_else(|| "invalid window manager".into())
                    })();
                    match result {
                        Ok(executable)
                            if running && desktop.manager_path.as_ref() == Some(&executable) =>
                        {
                            desktop.policy_changed = false;
                        }
                        Ok(executable) => {
                            if let Err(error) =
                                processes.start_manager(dispatcher, id, executable, None, now)
                            {
                                log!("sessionmgr: window manager launch failed ({error})");
                            }
                        }
                        Err(error) => log!("sessionmgr: cannot resolve window manager ({error})"),
                    }
                }
            }
        }
        if self.notify_provider
            && let Some(provider) = &self.provider
        {
            self.notify_provider = !respond(provider, LOGIN_PID, [self.login]);
        }
        if !self.can_authenticate(processes)
            || self.pending.as_ref().is_some_and(|p| now >= p.expires)
        {
            self.cancel();
        } else if !self.prompted
            && now >= self.retry_at
            && self.pending.is_none()
            && let Some(login) = &self.login_inbox
        {
            self.prompted = if self.screen.headless() {
                respond(login, PROMPT, [1])
            } else {
                respond(login, PROMPT, [])
            };
        }
        Ok(())
    }

    pub fn receive(
        &mut self,
        processes: &mut Processes,
        dispatcher: &mut Dispatcher<Manager>,
        packet: Packet,
        now: Duration,
    ) {
        let Packet {
            kind,
            sender,
            data,
            attachment,
        } = packet;
        if sender == processes.desktop_pid && attachment.is_none() {
            if kind == ASSIGN_MANAGER {
                let Some([id, pid]) = words(&data) else {
                    return;
                };
                let Some(session) = processes.sessions.get_mut(&id) else {
                    return;
                };
                let Some(desktop) = &mut session.desktop else {
                    return;
                };
                if !desktop.candidate.as_ref().is_some_and(|c| c.pid == pid) {
                    return;
                }
                let Some(candidate) = desktop.candidate.take() else {
                    return;
                };
                for (&other, member) in &mut session.processes {
                    if other == pid {
                        member.role = Role::WindowManager;
                    } else if member.role == Role::WindowManager {
                        member.stop(now);
                    }
                }
                log!("sessionmgr: session {id} assigned window manager PID {pid}");
                let startup = desktop
                    .manager_path
                    .replace(candidate.path.clone())
                    .is_none();
                if let Some(reply) = candidate.reply {
                    let Owner::User(user) = session.owner else {
                        return;
                    };
                    let status = if session.logout_at.is_some()
                        || !manager_change_allowed(&session.identity)
                    {
                        desktop.policy_changed = true;
                        desktop.restart_at = Duration::ZERO;
                        SESSION_ACCESS_DENIED
                    } else if set_value(
                        &format!("USERS/{user}/Desktop"),
                        "WindowManager",
                        Value::Str(candidate.path),
                    )
                    .is_ok()
                    {
                        OK
                    } else {
                        SESSION_UNAVAILABLE
                    };
                    respond(&reply, SET_MANAGER, [status]);
                }
                if startup && let Owner::User(user) = session.owner {
                    if !Policy::load()
                        .and_then(|policy| {
                            policy
                                .for_user(user, &session.identity.groups)?
                                .allows(ALLOW_LAUNCH)
                        })
                        .unwrap_or(false)
                    {
                        return;
                    }
                    let directory = format!(r"C:\Users\{}", session.identity.profile);
                    for key_path in [
                        String::from("SETTINGS/Startup"),
                        format!("USERS/{user}/Startup"),
                    ] {
                        let Ok(key) = read_key(&key_path) else {
                            continue;
                        };
                        for name in key.values.keys() {
                            let Some(image) = key
                                .string(name)
                                .and_then(|s| path(s.as_bytes(), None))
                                .filter(|s| s.ends_with(".exe"))
                            else {
                                continue;
                            };
                            let Some(launch) = processes.last_launch.checked_add(1) else {
                                return;
                            };
                            let command = Command {
                                elevated: None,
                                directory: &directory,
                                arguments: &[],
                                environment: &[],
                            };
                            let result = create_context(&image, Privileges::empty(), &[])
                                .map_err(Into::into)
                                .and_then(|context| {
                                    processes.spawn(
                                        dispatcher,
                                        id,
                                        Role::Application {
                                            launch,
                                            elevated: false,
                                        },
                                        context,
                                        command,
                                    )
                                });
                            match result {
                                Ok(_) => processes.last_launch = launch,
                                Err(error) => {
                                    log!("sessionmgr: startup failed for {name} ({error})")
                                }
                            }
                        }
                    }
                }
                return;
            }
            if matches!(kind, DESKTOP_READY | DESKTOP_CLOSED) {
                let Some([id]) = words(&data) else { return };
                let Some(desktop) = processes
                    .sessions
                    .get_mut(&id)
                    .and_then(|s| s.desktop.as_mut())
                else {
                    return;
                };
                match (kind, desktop.state) {
                    (DESKTOP_READY, DesktopState::Creating) => {
                        desktop.state = DesktopState::Ready;
                        desktop.retry_at = Duration::ZERO;
                        log!("sessionmgr: desktop ready for session {id}");
                    }
                    (DESKTOP_CLOSED, DesktopState::Closing) => {
                        desktop.state = DesktopState::Detached
                    }
                    _ => {}
                }
                return;
            }
            let Some(id) = self.active else { return };
            let Some(session) = processes.sessions.get_mut(&id) else {
                return;
            };
            if session.state != State::Active || session.desktop.is_none() {
                return;
            }
            match kind {
                LOCK | LOGOUT if words(&data) == Some([id]) => {
                    if kind == LOGOUT {
                        session.withdraw(now);
                    }
                    self.lock(processes);
                }
                FULLSCREEN
                    if self
                        .approval
                        .as_ref()
                        .and_then(Approval::selected_desktop)
                        .is_none() =>
                {
                    if let Some([target, output, writer, window]) = words(&data)
                        && target == id
                        && (writer == 0
                            || session.processes.get(&writer).is_some_and(|m| {
                                matches!(m.role, Role::Application { .. })
                                    && m.inbox.is_some()
                                    && m.window == window
                                    && window != 0
                            }))
                        && let Some(target) = self.screen.outputs.get_mut(&output)
                    {
                        target.set_writer(writer);
                        target.window = window;
                    }
                }
                _ => {}
            }
            return;
        }
        if self.shutdown {
            return;
        }
        if self
            .approval
            .as_ref()
            .is_some_and(|p| p.provider_pid == sender)
            && matches!(
                kind,
                APPROVAL_CHALLENGE | APPROVAL_READY | APPROVAL_DECISION
            )
            && attachment.is_none()
        {
            self.update_approval(processes, dispatcher, now, Some((kind, &data)));
            return;
        }
        if sender == self.login {
            if kind != SWITCH
                || attachment.is_some()
                || self.pending.is_some()
                || !self.can_authenticate(processes)
            {
                return;
            }
            let terminal = if data.is_empty() && self.screen.visible() {
                false
            } else if words(&data) == Some([1])
                && processes.terminal.is_some()
                && self.screen.headless()
            {
                true
            } else {
                return;
            };
            let Some(provider) = &self.provider else {
                return;
            };
            let Some(request) = self.sequence.checked_add(1) else {
                return;
            };
            self.sequence = request;
            let mut token = [0; 16];
            token[..8].copy_from_slice(&request.to_le_bytes());
            token[8..].copy_from_slice(&sender.to_le_bytes());
            if Message::new(AUTH_BEGIN, &token, &[])
                .and_then(|m| m.send(provider))
                .is_ok()
            {
                self.pending = Some(Attempt {
                    token,
                    expires: now + Duration::from_secs(60),
                    terminal,
                });
            } else {
                self.prompted = false;
            }
            return;
        }
        if sender == self.auth && sender != 0 && kind == ACCOUNT_LOGOUT && attachment.is_none() {
            let Some([user, generation]) = words(&data) else {
                return;
            };
            let mut found = false;
            for (&id, session) in &mut processes.sessions {
                if !matches!(session.owner, Owner::User(uid) if uid == user) {
                    for member in session
                        .processes
                        .values_mut()
                        .filter(|m| m.identity.user == user)
                    {
                        found = true;
                        member.stop(now);
                    }
                    continue;
                }
                found = true;
                if session.state != State::Closing {
                    let deadline = *session
                        .logout_at
                        .get_or_insert(now + Duration::from_secs(300));
                    let remaining = deadline.saturating_sub(now).as_millis().div_ceil(1000) as u64;
                    if let Some(control) = &self.desktop_control {
                        respond(control, LOGOUT_NOTICE, [id, remaining]);
                    }
                }
            }
            if !found && let Some(provider) = &self.provider {
                respond(provider, ACCOUNT_CLOSED, [user, generation]);
            }
            return;
        }
        if sender == self.auth {
            if !matches!(kind, AUTH_PENDING | AUTH_RESULT)
                || attachment.is_some()
                || !self.can_authenticate(processes)
            {
                return;
            }
            let Some((token, user)) = data.split_first_chunk::<16>() else {
                return;
            };
            let Some(pending) = &self.pending else { return };
            if pending.token != *token
                || now >= pending.expires
                || token[8..] != self.login.to_le_bytes()
            {
                return;
            }
            if kind == AUTH_PENDING {
                if user.is_empty()
                    && let Some(login) = &self.login_inbox
                {
                    let _ = Message::new(AUTH_PENDING, token, &[]).and_then(|m| m.send(login));
                }
                return;
            }
            let graphical = !pending.terminal;
            self.pending = None;
            self.prompted = false;
            self.retry_at = now + Duration::from_secs(1);
            let Some(identity) = AccountIdentity::decode(user) else {
                return;
            };
            let user = identity.user;
            let existing = processes
                .sessions
                .iter_mut()
                .find(|(_, s)| matches!(&s.owner, Owner::User(name) if *name == user));
            let id = if let Some((&id, session)) = existing {
                if session.state != State::Locked
                    || session.desktop.is_some() != graphical
                    || session.logout_at.is_some()
                {
                    return;
                }
                session.identity = Arc::new(identity);
                if let Some(desktop) = &mut session.desktop {
                    desktop.policy_changed = true;
                    desktop.restart_at = Duration::ZERO;
                }
                id
            } else {
                let Some(id) = self.allocate_session() else {
                    return;
                };
                if let Err(error) = processes.create(dispatcher, id, Owner::User(user), graphical) {
                    log!("sessionmgr: could not create session ({error})");
                    return;
                }
                processes.sessions.get_mut(&id).unwrap().identity = Arc::new(identity);
                if !graphical && let Some(terminal) = processes.terminal.clone() {
                    let directory = processes.working_directory.clone();
                    let command = Command {
                        elevated: None,
                        directory: &directory,
                        arguments: &[],
                        environment: &[],
                    };
                    let launch = create_context(&terminal, Privileges::empty(), &[])
                        .map_err(Into::into)
                        .and_then(|context| {
                            processes.spawn(dispatcher, id, Role::Terminal, context, command)
                        });
                    if let Err(error) = launch {
                        log!("sessionmgr: could not start terminal ({error})");
                        if let Some(session) = processes.sessions.get_mut(&id) {
                            session.withdraw(now);
                        }
                        return;
                    }
                }
                id
            };
            if let Some(session) = processes.sessions.get_mut(&id) {
                session.state = State::Starting;
            }
            self.active = Some(id);
            self.retry_at = Duration::ZERO;
            return;
        }
        let Some(&id) = processes.membership.get(&sender) else {
            return;
        };
        let Some(session) = processes.sessions.get_mut(&id) else {
            return;
        };
        if session.state == State::Closing {
            return;
        }
        let Some(member) = session.processes.get_mut(&sender) else {
            return;
        };
        if kind == MANAGER_READY
            && member.role == Role::Candidate
            && data.is_empty()
            && attachment.is_none()
            && let Some(control) = &self.desktop_control
        {
            let Some(candidate) = session
                .desktop
                .as_mut()
                .and_then(|desktop| desktop.candidate.as_mut())
                .filter(|candidate| candidate.pid == sender && candidate.expires > now)
            else {
                return;
            };
            if candidate.reply.is_some()
                && (session.logout_at.is_some() || !manager_change_allowed(&session.identity))
            {
                candidate.expires = now;
                if let Some(reply) = candidate.reply.take() {
                    respond(&reply, SET_MANAGER, [SESSION_ACCESS_DENIED]);
                }
                member.stop(now);
                return;
            }
            respond(control, ASSIGN_MANAGER, [id, sender]);
        } else if kind == REGISTER
            && let Some(inbox) = &attachment
            && matches!(inbox.query(), Ok(QueueOwner { pid }) if pid == sender)
        {
            if data.is_empty() && member.inbox.is_none() {
                member.inbox = attachment;
            } else if let Some([window]) = words(&data) {
                let allowed = matches!(member.role, Role::Application { .. })
                    && self.active == Some(id)
                    && session.state == State::Active
                    && window != 0
                    && self.screen.outputs.values().all(|o| o.fullscreen != sender);
                if respond(inbox, REGISTER, [if allowed { window } else { 0 }]) && allowed {
                    member.window = window;
                    member.inbox = attachment;
                }
            }
        } else if member.role == Role::Terminal
            && self.active == Some(id)
            && matches!(kind, LOCK | LOGOUT)
            && data.is_empty()
            && attachment.is_none()
        {
            if kind == LOGOUT {
                session.withdraw(now);
            }
            self.lock(processes);
        }
    }
}
