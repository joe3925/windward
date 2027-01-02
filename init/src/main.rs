#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod config;
mod driver;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use config::{PUBLISH, Restart, Start, Unit, core_service, service_identity};
use core::fmt::Write;
use core::str::from_utf8;
use core::time::Duration;
use registry_format::SERVICES_ROOT;
use user_api::Handle;
use user_api::io::{BlockingQueue, Completion, IoDomain, Operation};
use user_api::message::{Message, MessageQueue, QueueConfig};
use user_api::object::{ObjectRights, Principal};
use user_api::process::{self, Child, ExitReason, Launch, STARTUP_INITIAL};
use user_api::security::SecurityContextInfo;
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::abi::{
    INVALID_ARGUMENT, NO_MEMORY, OK, SERVICE_ADMIN_REQUIRED, SERVICE_DEPENDENCY_FAILED,
    SERVICE_DISABLED, SERVICE_IDENTITY_QUERY, SERVICE_INSTALL_FAILED, SERVICE_NOT_FOUND,
    SERVICE_START_FAILED,
};
use user_std::ipc::{Packet, words};
use user_std::log;
use user_std::object::{Directory, Endpoint};
use user_std::policy::{ALLOW_DRIVER_INSTALL, ALLOW_SERVICE_INSTALL, Policy};
use user_std::registry::read_key;
use user_std::service::{INSTALL, READY, RESTART, Result, SHUTDOWN, START, STATUS, STOP};
use windward_protocol::session::{
    ACCOUNT_CLOSED, ACCOUNT_LOGOUT, ADMINISTRATORS, SYSTEM_GROUP, SYSTEM_USER,
};
use windward_util::{MAX_SERVICES, validate_services};

user_rt::program_entry!(run);

const BOOTSTRAP: u64 = 0;
const INFORMATION: u64 = 1;
const CONTROL: u64 = 2;
const SYSTEM: u64 = 3;
const EXIT_BASE: u64 = 4;
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

enum Phase {
    Starting(Duration),
    Ready(Handle),
    Stopping {
        deadline: Option<Duration>,
        action: AfterExit,
    },
}

enum AfterExit {
    Stop,
    Restart,
    Failed,
}

struct Process {
    child: Child,
    phase: Phase,
}

struct Service {
    unit: Unit,
    active: Option<Process>,
    launch_at: Option<Duration>,
    failures: u32,
    waiters: Vec<Handle>,
}

impl Service {
    fn schedule(&mut self, now: Duration, failed: bool) {
        let restart = match self.unit.restart {
            Restart::Never => false,
            Restart::Always => true,
            Restart::OnFailure => failed,
        };
        if restart {
            let delay = Duration::from_secs(1 << self.failures.min(5));
            self.launch_at = Some(now + delay);
            self.failures = self.failures.saturating_add(1);
        }
    }

    fn stop(&mut self, now: Duration, restart: bool) {
        self.launch_at = None;
        if let Some(process) = &mut self.active {
            let action = if restart {
                AfterExit::Restart
            } else {
                AfterExit::Stop
            };
            if let Phase::Stopping {
                action: requested, ..
            } = &mut process.phase
            {
                *requested = action;
                return;
            }
            let mut deadline = now;
            if let Phase::Ready(inbox) = &process.phase
                && Message::new(SHUTDOWN, &[], &[])
                    .and_then(|msg| msg.send(inbox))
                    .is_ok()
            {
                deadline += STOP_TIMEOUT;
            }
            process.phase = Phase::Stopping {
                deadline: Some(deadline),
                action,
            };
        } else if restart {
            self.launch_at = Some(now);
        }
    }
}

fn request_start(services: &mut [Service], index: usize, now: Duration) {
    let (previous, rest) = services.split_at_mut(index);
    let service = &mut rest[0];
    if service.unit.start == Start::Disabled
        || service.unit.missing_dependencies
        || service.active.is_some()
        || service.launch_at.is_some()
    {
        return;
    }
    service.launch_at = Some(now);
    for &dependency in &service.unit.dependencies {
        request_start(previous, dependency, now);
    }
}

fn finish_start(services: &mut [Service], index: usize, status: u64) {
    let mut failed = [false; MAX_SERVICES];
    for (i, service) in services.iter_mut().enumerate().skip(index) {
        if i != index
            && (service.launch_at.is_none()
                || !service.unit.dependencies.iter().any(|&d| failed[d]))
        {
            continue;
        }
        let bytes = if i == index {
            status
        } else {
            SERVICE_DEPENDENCY_FAILED
        }
        .to_le_bytes();
        if let Ok(message) = Message::new(START, &bytes, &[]) {
            for reply in service.waiters.drain(..) {
                let _ = message.try_send(&reply);
            }
        }
        if status == OK {
            break;
        }
        failed[i] = true;
    }
}

struct Manager {
    services: Vec<Service>,
    root: Handle,
    directory: Handle,
    shutdown: bool,
    supervisor: [u8; 8],
    io: BlockingQueue,
}

impl Manager {
    fn maintain(&mut self, dispatcher: &mut Dispatcher<Self>) -> Result<Option<Duration>> {
        let now = monotonic()?;
        if self.shutdown {
            for service in &mut self.services {
                service.launch_at = None;
                for reply in service.waiters.drain(..) {
                    let _ = Message::new(START, &SERVICE_START_FAILED.to_le_bytes(), &[])?
                        .try_send(&reply);
                }
            }
            let Some(service) = self.services.iter_mut().rev().find(|s| s.active.is_some()) else {
                log!("init: services stopped");
                dispatcher.stop();
                return Ok(None);
            };
            service.stop(now, false);
        }
        let mut wake = None;
        let mut wake_at = |at: Duration| wake = Some(at.min(wake.unwrap_or(at)));
        let mut starting = self.services.iter().any(|service| {
            service
                .active
                .as_ref()
                .is_some_and(|process| matches!(process.phase, Phase::Starting(_)))
        });
        for index in 0..self.services.len() {
            let (previous, rest) = self.services.split_at_mut(index);
            let service = &mut rest[0];
            let name = &service.unit.name;
            if service.launch_at.is_some()
                && (service.unit.missing_dependencies
                    || service
                        .unit
                        .dependencies
                        .iter()
                        .any(|&i| previous[i].active.is_none() && previous[i].launch_at.is_none()))
            {
                service.launch_at = None;
                finish_start(&mut self.services, index, SERVICE_DEPENDENCY_FAILED);
                continue;
            }
            if !self.shutdown
                && !starting
                && let Some(at) = service.launch_at
                && service.unit.dependencies.iter().all(|&i| {
                    previous[i]
                        .active
                        .as_ref()
                        .is_some_and(|p| matches!(p.phase, Phase::Ready(_)))
                })
            {
                if at > now {
                    wake_at(at);
                    continue;
                }
                service.launch_at = None;
                let launch = (|| -> Result<Child> {
                    let mut launch = Launch::with_context(&service.unit.context)
                        .image_integrity(&service.unit.integrity)
                        .bootstrap_queue(dispatcher.queue(BOOTSTRAP)?)
                        .arguments(&self.supervisor)
                        .environment(&service.unit.parameters);
                    let identity;
                    let (user, groups) = if let Some(user) = service.unit.user {
                        let mut request = [0; 9];
                        request[1..].copy_from_slice(&user.to_le_bytes());
                        identity = service_identity(&request)?;
                        if identity.user != user {
                            return Err("service account mismatch".into());
                        }
                        launch = launch.user(user, &identity.groups, &[ADMINISTRATORS])?;
                        (user, identity.groups.as_slice())
                    } else {
                        (SYSTEM_USER, &[SYSTEM_GROUP][..])
                    };
                    if !service.unit.interfaces.is_empty() {
                        let policy = Policy::load()?;
                        let rules = policy.for_user(user, groups)?;
                        for interface in &service.unit.interfaces {
                            let name = interface.as_str();
                            if !rules.allows(&format!("Devices/Interfaces/{name}"))? {
                                return Err(
                                    format!("device access denied by policy for {name}").into()
                                );
                            }
                        }
                    }
                    Ok(launch.spawn(&mut self.io)?)
                })();
                match launch {
                    Ok(child) => {
                        if let Err(error) = dispatcher.on_process(
                            EXIT_BASE + child.id(),
                            child.handle(),
                            Self::exited,
                        ) {
                            let _ = self
                                .io
                                .execute(unsafe { Operation::destroy(child.handle()) });
                            return Err(error);
                        }
                        log!("init: started {name} (PID {})", child.id());
                        starting = true;
                        service.active = Some(Process {
                            child,
                            phase: Phase::Starting(monotonic()? + READY_TIMEOUT),
                        });
                    }
                    Err(error) => {
                        log!("init: cannot launch {name} ({error})");
                        service.schedule(now, true);
                        if let Some(at) = service.launch_at {
                            wake_at(at);
                        }
                        finish_start(&mut self.services, index, SERVICE_START_FAILED);
                        continue;
                    }
                }
            }
            let Some(process) = &mut service.active else {
                continue;
            };
            let deadline = match process.phase {
                Phase::Starting(deadline) => deadline,
                Phase::Stopping {
                    deadline: Some(deadline),
                    ..
                } => deadline,
                _ => continue,
            };
            if now < deadline {
                wake_at(deadline);
                continue;
            }
            if matches!(process.phase, Phase::Starting(_)) {
                log!("init: {name} missed its readiness deadline");
                process.phase = Phase::Stopping {
                    deadline: None,
                    action: AfterExit::Failed,
                };
            }
            if let Phase::Stopping { deadline, .. } = &mut process.phase {
                *deadline = None;
                if let Err(error) = self
                    .io
                    .execute(unsafe { Operation::destroy(process.child.handle()) })
                {
                    log!("init: cannot terminate {name} ({error})");
                    *deadline = Some(now + STOP_TIMEOUT);
                    wake_at(now + STOP_TIMEOUT);
                }
            }
        }
        Ok(wake)
    }

    fn exited(&mut self, _: &mut Dispatcher<Self>, event: Completion) -> Result<()> {
        let now = monotonic()?;
        let pid = event.token - EXIT_BASE;
        let index = self
            .services
            .iter()
            .position(|s| s.active.as_ref().is_some_and(|p| p.child.id() == pid))
            .ok_or("untracked service exit")?;
        let service = &mut self.services[index];
        let process = service.active.take().ok_or("untracked service exit")?;
        let status = process::exit_status(&event)?;
        log!(
            "init: {} exited ({:?}, {})",
            service.unit.name,
            status.reason,
            status.code
        );
        if !self.shutdown {
            match process.phase {
                Phase::Stopping {
                    action: AfterExit::Stop,
                    ..
                } => {}
                Phase::Stopping {
                    action: AfterExit::Restart,
                    ..
                } => service.launch_at = Some(now),
                Phase::Ready(_) => {
                    service.schedule(now, status.reason != ExitReason::Exited || status.code != 0)
                }
                _ => service.schedule(now, true),
            }
            finish_start(&mut self.services, index, SERVICE_START_FAILED);
        }
        Ok(())
    }
}

fn run(startup: Startup<'_>) -> Result<()> {
    if startup.flags & STARTUP_INITIAL == 0 {
        return Err("init requires initial process privileges".into());
    }
    let definitions = read_key(SERVICES_ROOT)?;
    let order = validate_services(&definitions, false)?;
    let root = Directory::Root.open(0, PUBLISH)?;
    let directory = root.create_directory(&Directory::Services.name()?)?;
    directory.set_access(Principal::Everyone, ObjectRights::TRAVERSE)?;
    let init = directory.create_directory(&Directory::Init.name()?)?;
    init.set_access(Principal::Everyone, ObjectRights::TRAVERSE)?;
    let information = Endpoint::InitInformation.publish(
        0,
        &[Principal::Everyone],
        QueueConfig::new(128, 65536),
    )?;
    let domain = IoDomain::new(0)?;
    let mut manager = Manager {
        services: Vec::with_capacity(MAX_SERVICES),
        root,
        directory,
        shutdown: false,
        supervisor: process::id()?.to_le_bytes(),
        io: BlockingQueue::new(&domain)?,
    };
    for &name in &order {
        manager.register(name, &definitions.sub_keys[name], None)?;
    }
    manager.resolve_services(&definitions, &order, None);
    let controllers: Vec<_> = manager
        .services
        .iter()
        .map(|service| &service.unit)
        .filter(|unit| {
            unit.user.is_none()
                && (matches!(unit.name.as_str(), "auth" | "sessionmgr")
                    || unit.administrator
                    || unit.install_services)
        })
        .map(|unit| Principal::Context(&unit.context))
        .collect();
    let control = Endpoint::InitControl.publish(0, &controllers, QueueConfig::new(128, 65536))?;
    let mut dispatcher =
        Dispatcher::<Manager>::with_domain(&domain, MAX_SERVICES + EXIT_BASE as usize)?;
    dispatcher.on_message(CONTROL, control, |manager, _, packet| {
        if packet.kind == ACCOUNT_LOGOUT {
            if packet.attachment.is_some()
                || !manager.services.iter().any(|s| {
                    s.unit.name == "auth"
                        && s.unit.user.is_none()
                        && s.active
                            .as_ref()
                            .is_some_and(|p| p.child.id() == packet.sender)
                })
            {
                return Ok(());
            }
            let Some([user, generation]) = words(&packet.data) else {
                return Ok(());
            };
            if user <= SYSTEM_USER || generation == 0 {
                return Ok(());
            }
            let now = monotonic()?;
            let mut stopped = true;
            for index in 0..manager.services.len() {
                let service = &mut manager.services[index];
                if service.unit.user == Some(user) {
                    stopped &= service.active.is_none();
                    service.stop(now, false);
                    finish_start(&mut manager.services, index, SERVICE_START_FAILED);
                }
            }
            if stopped && let Ok(auth) = Endpoint::Authenticate.open(0) {
                let _ = Message::new(ACCOUNT_CLOSED, &packet.data, &[])?.try_send(&auth);
            }
            return Ok(());
        }
        let permitted = |setting| {
            Policy::load()
                .and_then(|policy| {
                    policy
                        .for_user(SYSTEM_USER, &[SYSTEM_GROUP])?
                        .allows(setting)
                })
                .unwrap_or(false)
        };
        if packet.kind == driver::INSTALL {
            let allowed = !manager.shutdown
                && manager.services.iter().any(|s| {
                    s.unit.name == "sessionmgr"
                        && s.unit.user.is_none()
                        && s.active.as_ref().is_some_and(|p| {
                            p.child.id() == packet.sender && matches!(p.phase, Phase::Ready(_))
                        })
                });
            return driver::request(packet, allowed && permitted(ALLOW_DRIVER_INSTALL));
        }
        let authorized = manager.services.iter().any(|s| {
            (s.unit.administrator || (packet.kind == INSTALL && s.unit.install_services))
                && s.active.as_ref().is_some_and(|process| {
                    process.child.id() == packet.sender
                        && match process.phase {
                            Phase::Starting(_) => packet.kind == INSTALL,
                            Phase::Ready(_) => true,
                            Phase::Stopping { .. } => false,
                        }
                })
        });
        if packet.kind == INSTALL {
            let Some(reply) = packet.attachment else {
                return Ok(());
            };
            let status = if !authorized || !permitted(ALLOW_SERVICE_INSTALL) {
                SERVICE_ADMIN_REQUIRED
            } else if manager.shutdown {
                SERVICE_INSTALL_FAILED
            } else if let Err(error) = manager.install(&packet.data) {
                log!("init: service installation failed ({error})");
                SERVICE_INSTALL_FAILED
            } else {
                OK
            };
            let _ = Message::new(INSTALL, &status.to_le_bytes(), &[])?.send(&reply);
            return Ok(());
        }
        if !authorized || manager.shutdown || packet.attachment.is_some() {
            return Ok(());
        }
        if packet.kind == SHUTDOWN && packet.data.is_empty() {
            manager.shutdown = true;
        } else if let Ok(name) = from_utf8(&packet.data)
            && let Some(index) = manager
                .services
                .iter()
                .position(|s| s.unit.name == name && s.unit.start != Start::Disabled)
        {
            let now = monotonic()?;
            match packet.kind {
                START => request_start(&mut manager.services, index, now),
                RESTART if manager.services[index].active.is_none() => {
                    request_start(&mut manager.services, index, now)
                }
                STOP | RESTART => {
                    manager.services[index].stop(now, packet.kind == RESTART);
                    finish_start(&mut manager.services, index, SERVICE_START_FAILED);
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    dispatcher.on_queue(SYSTEM, startup.system_queue, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    let bootstrap = MessageQueue::create(QueueConfig::new(128, 4096))?;
    dispatcher.on_message(BOOTSTRAP, bootstrap, |manager, _, packet| {
        let now = monotonic()?;
        if let Packet {
            kind: READY,
            sender,
            data,
            attachment: Some(inbox),
        } = packet
            && data.is_empty()
            && let Some(index) = manager
                .services
                .iter()
                .position(|s| s.active.as_ref().is_some_and(|p| p.child.id() == sender))
            && let service = &mut manager.services[index]
            && let Some(process) = &mut service.active
            && matches!(process.phase, Phase::Starting(at) if at > now)
        {
            process.phase = Phase::Ready(inbox);
            service.failures = 0;
            log!("init: {} ready", service.unit.name);
            finish_start(&mut manager.services, index, OK);
        }
        Ok(())
    })?;
    dispatcher.on_message(INFORMATION, information, |manager, _, packet| {
        let Some(reply) = packet.attachment else {
            return Ok(());
        };
        if !matches!(reply.query(), Ok(QueueOwner { pid }) if pid == packet.sender) {
            return Ok(());
        }
        match packet.kind {
            SERVICE_IDENTITY_QUERY => {
                let mut identity = 0u64;
                if let Ok(name) = from_utf8(&packet.data)
                    && (1..=64).contains(&name.len())
                    && let Some(service) = manager.services.iter().find(|service| {
                        service.unit.name.eq_ignore_ascii_case(name)
                            && (service.unit.user.is_none() || !core_service(name))
                    })
                {
                    identity = service
                        .unit
                        .context
                        .query::<SecurityContextInfo>()?
                        .identity;
                }
                let _ = Message::new(SERVICE_IDENTITY_QUERY, &identity.to_le_bytes(), &[])?
                    .try_send(&reply);
            }
            START => {
                let status = if manager.shutdown {
                    SERVICE_START_FAILED
                } else if let Ok(name) = from_utf8(&packet.data)
                    && (1..=64).contains(&name.len())
                    && !name.contains('\0')
                {
                    if let Some(index) = manager
                        .services
                        .iter()
                        .position(|s| s.unit.name.eq_ignore_ascii_case(name))
                    {
                        let service = &mut manager.services[index];
                        match service.active.as_ref().map(|p| &p.phase) {
                            _ if service.unit.start == Start::Disabled => SERVICE_DISABLED,
                            _ if service.unit.missing_dependencies => SERVICE_DEPENDENCY_FAILED,
                            Some(Phase::Ready(_)) => OK,
                            Some(Phase::Stopping { .. }) => SERVICE_START_FAILED,
                            _ if service.waiters.len() >= 128
                                || service.waiters.try_reserve(1).is_err() =>
                            {
                                NO_MEMORY
                            }
                            _ => {
                                service.waiters.push(reply);
                                request_start(&mut manager.services, index, monotonic()?);
                                return Ok(());
                            }
                        }
                    } else {
                        SERVICE_NOT_FOUND
                    }
                } else {
                    INVALID_ARGUMENT
                };
                let _ = Message::new(START, &status.to_le_bytes(), &[])?.try_send(&reply);
            }
            STATUS if packet.data.is_empty() => {
                let mut status = String::new();
                for service in &manager.services {
                    let (state, pid) = match &service.active {
                        Some(process) => {
                            let state = match process.phase {
                                Phase::Ready(_) => "ready",
                                Phase::Starting(_) => "starting",
                                Phase::Stopping { .. } => "stopping",
                            };
                            (state, process.child.id())
                        }
                        None if service.unit.start == Start::Disabled => ("disabled", 0),
                        None if service.launch_at.is_some() => ("waiting", 0),
                        None => ("stopped", 0),
                    };
                    writeln!(status, "{} {state} {pid}", service.unit.name)?;
                }
                let _ = Message::new(STATUS, status.as_bytes(), &[])?.try_send(&reply);
            }
            _ => {}
        }
        Ok(())
    })?;
    dispatcher.before_wait(Manager::maintain);
    dispatcher.spawn(manager)?;
    Ok(())
}
