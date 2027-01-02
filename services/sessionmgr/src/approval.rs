use crate::control::Control;
use crate::image::{self, Launch, Target};
use crate::ipc::{Request, install, respond};
use crate::processes::{Command, DesktopState, Owner, Processes, State};
use crate::{IMAGE_READY, Manager};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem;
use core::time::Duration;
use spin::Mutex;
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::ObjectRights;
use user_api::security::{Privileges, create_context, create_image_context};
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::{ProgramInfo, QueueOwner};
use user_api::user_types::status::{
    CommonErr, FileErr, FileStatus, MemErr, RegistryErr, SyscallError,
};
use user_api::{Error, Handle};
use user_rt::{Dispatcher, spawn_thread};
use user_std::abi::{
    ALREADY_INITIALIZED, INVALID_ARGUMENT, INVALID_DATA, NO_MEMORY, OK, SESSION_ACCESS_DENIED,
    SESSION_BUSY, SESSION_UNAVAILABLE,
};
use user_std::io::Events;
use user_std::ipc::{Packet, words};
use user_std::object::Endpoint;
use user_std::service;
use windward_protocol::session::{
    ADMINISTRATORS, APPROVAL_CANCEL, APPROVAL_CHALLENGE, APPROVAL_DECISION, APPROVAL_PRESENT,
    APPROVAL_READY, AccountIdentity, CONSENT, CREDENTIALS, ELEVATE_PROCESS, INSTALL_DRIVER,
    SWITCH_MANAGER,
};

pub struct Approval {
    pub request: Request,
    pub provider: Handle,
    pub provider_pid: u64,
    pub token: u64,
    pub stage: Stage,
    pub desktop: Option<u64>,
    pub operation: Operation,
}

pub enum Operation {
    SwitchManager,
    Elevate {
        directory: String,
        arguments: Vec<u8>,
        environment: Vec<u8>,
    },
    InstallDriver {
        manifest: String,
    },
}

impl Operation {
    pub fn code(&self) -> u64 {
        match self {
            Self::SwitchManager => SWITCH_MANAGER,
            Self::Elevate { .. } => ELEVATE_PROCESS,
            Self::InstallDriver { .. } => INSTALL_DRIVER,
        }
    }

    fn details(&self) -> (&str, &[u8]) {
        match self {
            Self::Elevate {
                directory,
                arguments,
                ..
            } => (directory, arguments),
            Self::SwitchManager => ("", &[]),
            Self::InstallDriver { manifest } => (manifest, &[]),
        }
    }
}

enum Approved {
    SwitchManager,
    Launch(Handle, AccountIdentity),
    InstallDriver,
}

fn approval_error(error: &Error) -> u64 {
    match error {
        Error::Syscall(SyscallError::Common(CommonErr::AccessDenied, _)) => SESSION_ACCESS_DENIED,
        Error::Syscall(SyscallError::File(FileErr::InvalidImage, _)) => INVALID_DATA,
        Error::Syscall(SyscallError::Registry(RegistryErr::KeyAlreadyExists, _)) => {
            ALREADY_INITIALIZED
        }
        Error::Syscall(SyscallError::File(FileErr::Io, code))
            if *code == FileStatus::AlreadyExists as u32 =>
        {
            ALREADY_INITIALIZED
        }
        Error::Syscall(SyscallError::Memory(MemErr::AllocFailed, _)) | Error::Allocation => {
            NO_MEMORY
        }
        Error::InvalidArgument => INVALID_ARGUMENT,
        _ => SESSION_UNAVAILABLE,
    }
}

pub enum Stage {
    Requested(String),
    Preparing {
        method: u64,
        result: Arc<Mutex<Option<Result<Target, u64>>>>,
    },
    Protected {
        presentation: Presentation,
        target: Target,
    },
    Closing {
        desktop: u64,
        status: u64,
    },
}

pub enum Presentation {
    Creating(u64),
    Waiting,
    Ready,
}

impl Approval {
    pub fn selected_desktop(&self) -> Option<u64> {
        match self.stage {
            Stage::Protected {
                presentation: Presentation::Ready,
                ..
            } => self.desktop,
            _ => None,
        }
    }

    fn validate(&self, processes: &Processes) -> Result<(), u64> {
        let request = &self.request;
        let member = processes
            .sessions
            .get(&request.session)
            .filter(|s| s.state == State::Active && s.logout_at.is_none())
            .and_then(|s| s.processes.get(&request.sender))
            .ok_or(SESSION_ACCESS_DENIED)?;
        let info = member
            .child
            .handle()
            .query::<ProgramInfo>()
            .map_err(|_| SESSION_ACCESS_DENIED)?;
        if member.deadline.is_some()
            || processes.membership.get(&request.sender) != Some(&request.session)
            || info.pid != request.sender
            || info.managed_threads == 0
            || !matches!(request.reply.query(), Ok(QueueOwner { pid }) if pid == request.sender)
        {
            return Err(SESSION_ACCESS_DENIED);
        }
        if !matches!(self.provider.query(), Ok(QueueOwner {pid}) if pid == self.provider_pid)
            || Endpoint::Authenticate.owner(0).ok() != Some(self.provider_pid)
        {
            return Err(SESSION_UNAVAILABLE);
        }
        Ok(())
    }
}

impl Control {
    pub fn update_approval(
        &mut self,
        processes: &mut Processes,
        dispatcher: &mut Dispatcher<Manager>,
        now: Duration,
        packet: Option<(u32, &[u8])>,
    ) {
        let Some(mut pending) = self.approval.take() else {
            return;
        };
        let operation = pending.operation.code();
        let result = (|| -> Result<Option<Approved>, u64> {
            if self.shutdown || self.active != Some(pending.request.session) {
                return Err(SESSION_ACCESS_DENIED);
            }
            pending.validate(processes)?;
            let response = packet.and_then(|(kind, data)| {
                let (header, trailing) = data.split_at_checked(24)?;
                let [token, action, value] = words(header)?;
                if !trailing.is_empty()
                    && !(kind == APPROVAL_DECISION && operation == ELEVATE_PROCESS && value == OK)
                {
                    return None;
                }
                (token == pending.token && action == operation).then_some((kind, value))
            });
            if let Some((APPROVAL_DECISION, status)) = response
                && !matches!(pending.stage, Stage::Closing { .. })
            {
                if status != OK {
                    return Err(match status {
                        SESSION_UNAVAILABLE | SESSION_BUSY => status,
                        _ => SESSION_ACCESS_DENIED,
                    });
                }
                let Stage::Protected { target, .. } = &pending.stage else {
                    return Err(SESSION_ACCESS_DENIED);
                };
                let desktop = pending.selected_desktop().ok_or(SESSION_ACCESS_DENIED)?;
                if !self.screen.showing(desktop)
                    || !processes
                        .sessions
                        .get(&desktop)
                        .is_some_and(|s| s.state == State::Active)
                {
                    return Err(SESSION_ACCESS_DENIED);
                }
                if operation == ELEVATE_PROCESS && processes.membership.len() >= processes.limit {
                    return Err(SESSION_BUSY);
                }
                let identity = if operation == ELEVATE_PROCESS {
                    Some(
                        packet
                            .and_then(|(_, data)| data.get(24..))
                            .and_then(AccountIdentity::decode)
                            .filter(|identity| identity.groups.contains(&ADMINISTRATORS))
                            .ok_or(SESSION_ACCESS_DENIED)?,
                    )
                } else {
                    None
                };
                processes.sessions[&pending.request.session].check_policy(
                    pending.request.sender,
                    pending.request.kind,
                    identity.as_ref(),
                )?;
                if operation == SWITCH_MANAGER {
                    return Ok(Some(Approved::SwitchManager));
                }
                let privileges = Privileges::empty();
                let context = match target {
                    Target::File(path) => create_context(path, privileges, &[]),
                    Target::Snapshot(image) => {
                        let libraries = image
                            .libraries
                            .iter()
                            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
                            .collect::<Vec<_>>();
                        create_image_context(&image.path, privileges, &image.executable, &libraries)
                    }
                    Target::Driver { .. } => return Ok(Some(Approved::InstallDriver)),
                }
                .map_err(|_| SESSION_ACCESS_DENIED)?;
                pending.validate(processes)?;
                let identity = identity.ok_or(SESSION_ACCESS_DENIED)?;
                return Ok(Some(Approved::Launch(context, identity)));
            }
            match &mut pending.stage {
                Stage::Closing { desktop, status } => {
                    if self.screen.cleared() || !processes.sessions.contains_key(desktop) {
                        return Err(*status);
                    }
                }
                Stage::Requested(path) => {
                    let Some((APPROVAL_CHALLENGE, method @ (CONSENT | CREDENTIALS))) = response
                    else {
                        return Ok(None);
                    };
                    if processes.desktop_pid == 0 || !self.screen.visible() {
                        return Err(SESSION_UNAVAILABLE);
                    }
                    let path = mem::take(path);
                    if operation == SWITCH_MANAGER {
                        pending.stage = Stage::Preparing {
                            method,
                            result: Arc::new(Mutex::new(Some(Ok(Target::File(path))))),
                        };
                        return Ok(None);
                    }
                    let manifest = match &pending.operation {
                        Operation::InstallDriver { manifest } => Some(manifest.clone()),
                        Operation::Elevate { .. } | Operation::SwitchManager => None,
                    };
                    let result = Arc::new(Mutex::new(None));
                    let output = Arc::downgrade(&result);
                    let wake = dispatcher
                        .queue(IMAGE_READY)
                        .map_err(|_| SESSION_UNAVAILABLE)?
                        .handle()
                        .duplicate(ObjectRights::SUBMIT)
                        .map_err(|_| SESSION_UNAVAILABLE)?;
                    spawn_thread(move || {
                        let cancelled = || output.strong_count() == 0;
                        let launch = match manifest.as_deref() {
                            Some(manifest) => Launch::Driver {
                                manifest,
                                cancelled: &cancelled,
                            },
                            None => Launch::Elevated {
                                cancelled: &cancelled,
                            },
                        };
                        let prepared = image::resolve(path, launch);
                        if let Some(output) = output.upgrade() {
                            *output.lock() = Some(prepared.map_err(|error| {
                                error
                                    .downcast_ref::<Error>()
                                    .map_or(INVALID_ARGUMENT, approval_error)
                            }));
                            let _ = Message::new(0, &[], &[])?.try_send(&wake);
                        }
                        Ok(())
                    })
                    .map_err(|_| SESSION_UNAVAILABLE)?;
                    pending.stage = Stage::Preparing { method, result };
                }
                Stage::Preparing { method, result } => {
                    let Some(target) = result.lock().take() else {
                        return Ok(None);
                    };
                    let target = target?;
                    if !self.screen.visible() || processes.desktop_pid == 0 {
                        return Err(SESSION_UNAVAILABLE);
                    }
                    let path = target.path();
                    let (detail, arguments) = pending.operation.details();
                    if 56 + path.len() + detail.len() + arguments.len() > MAX_MESSAGE_BYTES as usize
                    {
                        return Err(INVALID_ARGUMENT);
                    }
                    let desktop = self.allocate_session().ok_or(SESSION_UNAVAILABLE)?;
                    processes
                        .create(
                            dispatcher,
                            desktop,
                            Owner::Approval(pending.provider_pid),
                            true,
                        )
                        .map_err(|_| SESSION_UNAVAILABLE)?;
                    pending.desktop = Some(desktop);
                    pending.stage = Stage::Protected {
                        presentation: Presentation::Creating(*method),
                        target,
                    };
                }
                Stage::Protected {
                    presentation,
                    target,
                } => {
                    let id = pending.desktop.ok_or(SESSION_UNAVAILABLE)?;
                    let session = processes.sessions.get_mut(&id).ok_or(SESSION_UNAVAILABLE)?;
                    if processes.desktop_pid == 0 || session.state == State::Closing {
                        return Err(SESSION_UNAVAILABLE);
                    }
                    let method = match *presentation {
                        Presentation::Creating(method) => {
                            if !session
                                .desktop
                                .as_ref()
                                .is_some_and(|d| d.state == DesktopState::Ready)
                            {
                                return Ok(None);
                            }
                            method
                        }
                        Presentation::Waiting => {
                            if response == Some((APPROVAL_READY, id)) {
                                *presentation = Presentation::Ready;
                            }
                            return Ok(None);
                        }
                        Presentation::Ready => {
                            if self.screen.showing(id) {
                                session.state = State::Active;
                            } else if session.state == State::Active {
                                return Err(SESSION_UNAVAILABLE);
                            }
                            return Ok(None);
                        }
                    };
                    let path = target.path();
                    let (detail, arguments) = pending.operation.details();
                    let header = [
                        pending.token,
                        operation,
                        method,
                        id,
                        path.len() as u64,
                        detail.len() as u64,
                        arguments.len() as u64,
                    ]
                    .map(u64::to_le_bytes);
                    let mut data = header.as_flattened().to_vec();
                    data.extend_from_slice(path.as_bytes());
                    data.extend_from_slice(detail.as_bytes());
                    data.extend_from_slice(arguments);
                    Message::new(APPROVAL_PRESENT, &data, &[])
                        .and_then(|m| m.try_send(&pending.provider))
                        .map_err(|_| SESSION_UNAVAILABLE)?;
                    *presentation = Presentation::Waiting;
                }
            }
            Ok(None)
        })();
        if matches!(result, Ok(None)) {
            self.approval = Some(pending);
            return;
        }
        if let Some(id) = pending.desktop.take() {
            if let Some(session) = processes.sessions.get_mut(&id) {
                session.withdraw(now);
            }
            if !self.shutdown
                && self.active == Some(pending.request.session)
                && let Some(original) = processes.sessions.get(&pending.request.session)
                && original.state == State::Active
            {
                self.screen.select(processes.desktop_pid, self.active);
                if let Err(status) = result
                    && !self.screen.cleared()
                {
                    pending.stage = Stage::Closing {
                        desktop: id,
                        status,
                    };
                    self.approval = Some(pending);
                    return;
                }
            }
        }
        match (result, pending.operation, pending.stage) {
            (
                Ok(Some(Approved::SwitchManager)),
                Operation::SwitchManager,
                Stage::Protected {
                    target: Target::File(path),
                    ..
                },
            ) => {
                let _ = processes.start_manager(
                    dispatcher,
                    pending.request.session,
                    path,
                    Some(pending.request.reply),
                    now,
                );
            }
            (
                Ok(Some(Approved::Launch(context, identity))),
                Operation::Elevate {
                    directory,
                    arguments,
                    environment,
                },
                _,
            ) => {
                let command = Command {
                    elevated: Some(identity),
                    directory: &directory,
                    arguments: &arguments,
                    environment: &environment,
                };
                processes.launch(dispatcher, pending.request, context, command);
            }
            (
                Ok(Some(Approved::InstallDriver)),
                Operation::InstallDriver { .. },
                Stage::Protected {
                    target: Target::Driver { package, .. },
                    ..
                },
            ) => {
                install(pending.request.reply, pending.request.kind, move || {
                    let result = (|| -> service::Result<u64> {
                        let init = Endpoint::InitControl.open(0)?;
                        let owner = init.query::<QueueOwner>()?.pid;
                        let mut reply = MessageQueue::create(QueueConfig::new(2, 1024))?;
                        let mut events = Events::new(&IoDomain::new(0)?, 1)?;
                        events.queue(1, &reply)?;
                        Message::new(
                            pending.request.kind,
                            &package,
                            &[Grant::queue(reply.handle())],
                        )?
                        .try_send(&init)?;
                        if events.next(Some(Duration::from_secs(60)))? == Some(1)
                            && let Some(response) = Packet::receive(&mut reply)?
                            && response.sender == owner
                            && response.kind == pending.request.kind
                            && let Some([status]) = words(&response.data)
                        {
                            return Ok(status);
                        }
                        Ok(SESSION_UNAVAILABLE)
                    })();
                    result.unwrap_or(SESSION_UNAVAILABLE)
                });
            }
            (Err(status), _, _) => {
                respond(
                    &pending.provider,
                    APPROVAL_CANCEL,
                    [pending.token, operation],
                );
                respond(&pending.request.reply, pending.request.kind, [status]);
            }
            _ => unreachable!(),
        }
    }
}
