use crate::Manager;
use crate::approval::{Approval, Operation, Stage};
use crate::image::{self, Launch};
use crate::processes::{Command, DesktopState, Owner, Processes, Role, Session, State, Ticket};
use alloc::format;
use alloc::string::String;
use core::str::from_utf8;
use user_api::Handle;
use user_api::message::Message;
use user_api::object::ObjectRights;
use user_api::process::ProcessExitStatus;
use user_api::security::{Privileges, create_context};
use user_api::system::{monotonic, random};
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, spawn_thread};
use user_std::Error;
use user_std::abi::{
    INVALID_ARGUMENT, OK, SERVICE_ADMIN_REQUIRED, SERVICE_INSTALL, SERVICE_INSTALL_FAILED,
    SESSION_ACCESS_DENIED, SESSION_BUSY, SESSION_CLOSING, SESSION_INFO, SESSION_INSTALL_DRIVER,
    SESSION_LAUNCH, SESSION_LAUNCH_ELEVATED, SESSION_MEMBER, SESSION_NOT_FOUND,
    SESSION_UNAVAILABLE, SESSION_WAIT,
};
use user_std::ipc::{Packet, words};
use user_std::log;
use user_std::object::Endpoint;
use user_std::policy::{
    ALLOW_DRIVER_INSTALL, ALLOW_ELEVATION, ALLOW_LAUNCH, ALLOW_SERVICE_INSTALL, Policy,
};
use user_std::service;
use windward_protocol::session::{
    ACCOUNT_CALLER, APPROVAL_REQUEST, AccountIdentity, GroupPrivileges,
};
use windward_protocol::window::SET_MANAGER;

pub fn path(bytes: &[u8], base: Option<&str>) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 4096 || bytes.contains(&0) {
        return None;
    }
    let value = from_utf8(bytes).ok()?;
    let absolute = match bytes {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => String::from(value),
        [b'/' | b'\\', ..] => return None,
        _ => format!("{}\\{value}", base?),
    };
    let mut result = String::from(&absolute[..2]);
    for component in absolute[3..].split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => result.truncate(result.rfind('\\')?),
            name if name.contains(':') || name.ends_with(['.', ' ']) => return None,
            name => {
                result.push('\\');
                result.push_str(name);
            }
        }
    }
    if result.len() == 2 {
        result.push('\\');
    }
    (result.len() <= 4096).then_some(result)
}

pub fn respond<const N: usize>(queue: &Handle, kind: u32, data: [u64; N]) -> bool {
    let payload = data.map(u64::to_le_bytes);
    Message::new(kind, payload.as_flattened(), &[])
        .and_then(|m| m.send(queue))
        .is_ok()
}

pub fn deliver(queue: &Handle, status: ProcessExitStatus) -> bool {
    let result = u64::from(status.code) | (u64::from(status.reason as u32) << 32);
    respond(queue, SESSION_WAIT, [OK, result])
}

pub struct Request {
    pub sender: u64,
    pub session: u64,
    pub reply: Handle,
    pub kind: u32,
}

pub fn install(reply: Handle, kind: u32, operation: impl FnOnce() -> u64 + Send + 'static) {
    let Ok(output) = reply.duplicate(ObjectRights::SUBMIT) else {
        respond(&reply, kind, [SESSION_UNAVAILABLE]);
        return;
    };
    if spawn_thread(move || {
        respond(&output, kind, [operation()]);
        Ok(())
    })
    .is_err()
    {
        respond(&reply, kind, [SESSION_UNAVAILABLE]);
    }
}

impl Session {
    pub fn check_policy(
        &self,
        sender: u64,
        kind: u32,
        elevated: Option<&AccountIdentity>,
    ) -> Result<(), u64> {
        let member = self.processes.get(&sender).ok_or(SESSION_ACCESS_DENIED)?;
        let policy = Policy::load().map_err(|_| SESSION_UNAVAILABLE)?;
        let identities = [
            Some(self.identity.as_ref()),
            (member.identity.user != self.identity.user).then_some(member.identity.as_ref()),
            elevated,
        ];
        for identity in identities.into_iter().flatten() {
            let rules = policy
                .for_user(identity.user, &identity.groups)
                .map_err(|_| SESSION_ACCESS_DENIED)?;
            let allowed = match kind {
                SESSION_LAUNCH => rules.allows(ALLOW_LAUNCH),
                SESSION_LAUNCH_ELEVATED if rules.allows(ALLOW_LAUNCH).unwrap_or(false) => {
                    rules.allows(ALLOW_ELEVATION)
                }
                SESSION_INSTALL_DRIVER => rules.allows(ALLOW_DRIVER_INSTALL),
                SERVICE_INSTALL => rules.allows(ALLOW_SERVICE_INSTALL),
                SET_MANAGER => rules.allows_manager_change(),
                _ => return Err(SESSION_ACCESS_DENIED),
            };
            if !allowed.unwrap_or(false) {
                return Err(SESSION_ACCESS_DENIED);
            }
        }
        Ok(())
    }
}

impl Manager {
    pub fn request(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        packet: Packet,
        launch_session: Option<u64>,
    ) {
        let Packet {
            sender,
            kind,
            data,
            attachment: Some(reply),
        } = packet
        else {
            return;
        };
        let reject = |error| {
            respond(&reply, kind, [error]);
        };
        let processes = &mut self.processes;
        if launch_session.is_none() && kind == ACCOUNT_CALLER {
            if sender != self.controller.auth || sender == 0 {
                return reject(SESSION_ACCESS_DENIED);
            }
            let Some([pid]) = words(&data) else {
                return reject(INVALID_ARGUMENT);
            };
            let Some(&id) = processes.membership.get(&pid) else {
                return reject(SESSION_ACCESS_DENIED);
            };
            let session = &processes.sessions[&id];
            let Some(member) = session.processes.get(&pid) else {
                return reject(SESSION_ACCESS_DENIED);
            };
            if session.state != State::Active
                || self.controller.active != Some(id)
                || member.deadline.is_some()
            {
                return reject(SESSION_ACCESS_DENIED);
            }
            let elevated = matches!(member.role, Role::Application { elevated: true, .. });
            respond(
                &reply,
                kind,
                [OK, member.identity.user, u64::from(elevated)],
            );
            return;
        }
        if launch_session.is_none() && kind == SESSION_MEMBER {
            if processes.desktop_pid == 0 || sender != processes.desktop_pid {
                return reject(SESSION_ACCESS_DENIED);
            }
            let Some([id, pid]) = words(&data) else {
                return reject(INVALID_ARGUMENT);
            };
            let member = processes.sessions.get(&id).is_some_and(|s| {
                s.state != State::Closing
                    && s.desktop.is_some()
                    && match &s.owner {
                        Owner::User(_) => processes.membership.get(&pid) == Some(&id),
                        Owner::Approval(provider) => *provider == pid,
                    }
            });
            respond(&reply, kind, [OK, u64::from(member)]);
            return;
        }
        let Some(&id) = processes.membership.get(&sender) else {
            return reject(SESSION_ACCESS_DENIED);
        };
        if launch_session.is_some_and(|scope| scope != id) {
            return reject(SESSION_ACCESS_DENIED);
        }
        let session = &processes.sessions[&id];
        match (launch_session, kind) {
            (None, SESSION_INFO) if data.is_empty() => {
                let desktop = if session
                    .desktop
                    .as_ref()
                    .is_some_and(|d| d.state == DesktopState::Ready)
                {
                    processes.desktop_pid
                } else {
                    0
                };
                respond(&reply, kind, [OK, id, desktop]);
            }
            (Some(_), SESSION_WAIT) => {
                let Some([launch]) = words(&data) else {
                    return reject(INVALID_ARGUMENT);
                };
                if let Some(&(_, status)) = session.processes[&sender]
                    .completed
                    .iter()
                    .find(|(id, _)| *id == launch)
                {
                    deliver(&reply, status);
                    return;
                }
                let Some(ticket) = processes.tickets.get_mut(&launch) else {
                    return reject(SESSION_NOT_FOUND);
                };
                if ticket.owner != sender {
                    return reject(SESSION_ACCESS_DENIED);
                }
                if let Some(previous) = ticket.waiter.replace(reply) {
                    respond(&previous, SESSION_WAIT, [SESSION_BUSY]);
                }
            }
            (
                Some(_),
                SESSION_LAUNCH | SESSION_LAUNCH_ELEVATED | SESSION_INSTALL_DRIVER | SERVICE_INSTALL,
            )
            | (None, SET_MANAGER) => {
                if session.state == State::Closing || session.processes[&sender].deadline.is_some()
                {
                    return reject(SESSION_CLOSING);
                }
                if self.controller.shutdown
                    || self.controller.active != Some(id)
                    || session.state != State::Active
                {
                    return reject(SESSION_ACCESS_DENIED);
                }
                let driver = kind == SESSION_INSTALL_DRIVER;
                if session.logout_at.is_some() && kind != SESSION_LAUNCH {
                    return reject(SESSION_CLOSING);
                }
                if let Err(status) = session.check_policy(sender, kind, None) {
                    return reject(status);
                }
                if (driver || kind == SERVICE_INSTALL)
                    && !session.processes[&sender]
                        .identity
                        .privileges
                        .contains(if driver {
                            GroupPrivileges::INSTALL_DRIVERS
                        } else {
                            GroupPrivileges::INSTALL_SERVICES
                        })
                {
                    return reject(if driver {
                        SESSION_ACCESS_DENIED
                    } else {
                        SERVICE_ADMIN_REQUIRED
                    });
                }
                if kind == SERVICE_INSTALL {
                    if !matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender) {
                        return reject(SESSION_ACCESS_DENIED);
                    }
                    let Some((manifest, executable)) =
                        from_utf8(&data).ok().and_then(|s| s.split_once('\0'))
                    else {
                        return reject(INVALID_ARGUMENT);
                    };
                    let (Some(manifest), Some(executable)) = (
                        path(manifest.as_bytes(), None),
                        path(executable.as_bytes(), None),
                    ) else {
                        return reject(INVALID_ARGUMENT);
                    };
                    let member = &session.processes[&sender];
                    let account = if matches!(member.role, Role::Application { elevated: true, .. })
                    {
                        0
                    } else {
                        member.identity.user
                    };
                    install(reply, kind, move || {
                        match service::install_for(&manifest, &executable, account) {
                            Ok(()) => OK,
                            Err(Error::ServiceAdminRequired) => SERVICE_ADMIN_REQUIRED,
                            Err(Error::InvalidArgument) => INVALID_ARGUMENT,
                            Err(_) => SERVICE_INSTALL_FAILED,
                        }
                    });
                    return;
                }
                if !driver && processes.membership.len() >= processes.limit {
                    return reject(SESSION_BUSY);
                }
                let (image, detail, arguments, environment) = if kind == SET_MANAGER {
                    if !session
                        .desktop
                        .as_ref()
                        .is_some_and(|d| d.state == DesktopState::Ready && d.candidate.is_none())
                    {
                        return reject(SESSION_BUSY);
                    }
                    let Some(path) = path(&data, None).filter(|path| path.ends_with(".exe")) else {
                        return reject(INVALID_ARGUMENT);
                    };
                    (path, String::new(), &[][..], &[][..])
                } else {
                    let Some((header, mut rest)) =
                        data.split_at_checked(if driver { 8 } else { 16 })
                    else {
                        return reject(INVALID_ARGUMENT);
                    };
                    let mut fields = [&[][..]; 4];
                    for (dest, size) in fields.iter_mut().zip(header.as_chunks::<4>().0) {
                        let Some((field, tail)) =
                            rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                        else {
                            return reject(INVALID_ARGUMENT);
                        };
                        *dest = field;
                        rest = tail;
                    }
                    if !rest.is_empty() {
                        return reject(INVALID_ARGUMENT);
                    }
                    let [image, detail, arguments, environment] = fields;
                    let Some(detail) = path(detail, None) else {
                        return reject(INVALID_ARGUMENT);
                    };
                    let Some(image) = path(image, (!driver).then_some(detail.as_str())) else {
                        return reject(INVALID_ARGUMENT);
                    };
                    (image, detail, arguments, environment)
                };
                if kind != SESSION_LAUNCH {
                    if self.controller.approval.is_some() {
                        return reject(SESSION_BUSY);
                    }
                    if !matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender) {
                        return reject(SESSION_ACCESS_DENIED);
                    }
                    let Owner::User(user) = &session.owner else {
                        return reject(SESSION_ACCESS_DENIED);
                    };
                    let Ok(provider) = Endpoint::Authenticate.open(0) else {
                        return reject(SESSION_UNAVAILABLE);
                    };
                    let Ok(QueueOwner { pid: provider_pid }) = provider.query() else {
                        return reject(SESSION_UNAVAILABLE);
                    };
                    let mut nonce = [0; 8];
                    if random(&mut nonce).is_err() {
                        return reject(SESSION_UNAVAILABLE);
                    }
                    let token = u64::from_le_bytes(nonce);
                    let operation = if kind == SET_MANAGER {
                        Operation::SwitchManager
                    } else if driver {
                        Operation::InstallDriver { manifest: detail }
                    } else {
                        Operation::Elevate {
                            directory: detail,
                            arguments: arguments.to_vec(),
                            environment: environment.to_vec(),
                        }
                    };
                    let header = [token, operation.code(), id, sender].map(u64::to_le_bytes);
                    let mut data = header.as_flattened().to_vec();
                    data.extend_from_slice(&user.to_le_bytes());
                    if Message::new(APPROVAL_REQUEST, &data, &[])
                        .and_then(|m| m.try_send(&provider))
                        .is_err()
                    {
                        return reject(SESSION_UNAVAILABLE);
                    }
                    self.controller.approval = Some(Approval {
                        request: Request {
                            sender,
                            session: id,
                            reply,
                            kind,
                        },
                        provider,
                        provider_pid,
                        token,
                        stage: Stage::Requested(image),
                        desktop: None,
                        operation,
                    });
                    return;
                }
                let request = Request {
                    sender,
                    session: id,
                    reply,
                    kind,
                };
                let image = match image::resolve(image, Launch::Normal) {
                    Ok(target) => target,
                    Err(error) => {
                        let status = if matches!(
                            error.downcast_ref::<Error>(),
                            Some(Error::SessionAccessDenied)
                        ) {
                            SESSION_ACCESS_DENIED
                        } else {
                            INVALID_ARGUMENT
                        };
                        respond(&request.reply, kind, [status]);
                        return;
                    }
                };
                let Ok(context) = create_context(image.path(), Privileges::empty(), &[]) else {
                    respond(&request.reply, kind, [SESSION_UNAVAILABLE]);
                    return;
                };
                processes.launch(
                    dispatcher,
                    request,
                    context,
                    Command {
                        elevated: None,
                        directory: &detail,
                        arguments,
                        environment,
                    },
                );
            }
            _ => reject(INVALID_ARGUMENT),
        }
    }
}

impl Processes {
    pub fn launch(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        request: Request,
        context: Handle,
        command: Command<'_>,
    ) {
        let Request {
            sender,
            session: id,
            reply,
            kind,
        } = request;
        let reject = |status| {
            respond(&reply, kind, [status]);
        };
        let Some(launch) = self.last_launch.checked_add(1) else {
            return reject(SESSION_UNAVAILABLE);
        };
        let role = Role::Application {
            launch,
            elevated: kind == SESSION_LAUNCH_ELEVATED,
        };
        let pid = match self.spawn(dispatcher, id, role, context, command) {
            Ok(pid) => pid,
            Err(error) => {
                log!("sessionmgr: application launch failed ({error})");
                return reject(SESSION_UNAVAILABLE);
            }
        };
        self.last_launch = launch;
        self.tickets.insert(
            launch,
            Ticket {
                owner: sender,
                waiter: None,
            },
        );
        if !respond(&reply, kind, [OK, launch, pid]) {
            self.tickets.remove(&launch);
            if let Some(session) = self.sessions.get_mut(&id)
                && let Some(child) = session.processes.get_mut(&pid)
            {
                child.stop(monotonic().unwrap_or_default());
            }
        }
    }
}
