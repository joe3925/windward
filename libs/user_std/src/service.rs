use crate::abi::{SERVICE_IDENTITY_QUERY, SERVICE_INBOX, SERVICE_SUPERVISOR_EXIT, ServiceInfo};
pub use crate::abi::{
    SERVICE_INSTALL as INSTALL, SERVICE_READY as READY, SERVICE_RESTART as RESTART,
    SERVICE_SHUTDOWN as SHUTDOWN, SERVICE_START as START, SERVICE_STATUS as STATUS,
    SERVICE_STOP as STOP,
};
use crate::io::Events;
use crate::ipc::Packet;
use crate::object::Endpoint;
use crate::{Error, imports};
use alloc::boxed::Box;
use core::error;
use core::mem::MaybeUninit;
use core::result;
use core::time::Duration;
use user_api::Handle;
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::ObjectRights;
use user_api::process::Startup;
use user_api::user_types::message::MIN_QUEUE_SLOTS;
use user_api::user_types::object::QueueOwner;
use user_api::user_types::status::is_err;

pub type Result<T> = result::Result<T, Box<dyn error::Error>>;

pub enum ServiceEvent {
    Shutdown,
    Message(Packet),
}

pub fn install(manifest: &str, executable: &str) -> result::Result<(), Error> {
    install_for(manifest, executable, 0)
}

pub fn install_for(manifest: &str, executable: &str, user: u64) -> result::Result<(), Error> {
    let status = unsafe {
        imports::service_install_for(
            manifest.as_ptr().cast(),
            manifest.len(),
            executable.as_ptr().cast(),
            executable.len(),
            user,
        )
    };
    Error::check(status, 0)
}

pub fn start(name: &str) -> result::Result<(), Error> {
    let status = unsafe { imports::service_start(name.as_ptr().cast(), name.len()) };
    Error::check(status, 0)
}

pub fn identity(name: &str) -> Result<u64> {
    if !(1..=64).contains(&name.len()) {
        return Err(Error::InvalidArgument.into());
    }
    let init = Endpoint::InitInformation.open(0)?;
    let owner = init.query::<QueueOwner>()?.pid;
    let mut reply = MessageQueue::create(QueueConfig::new(MIN_QUEUE_SLOTS, 64))?;
    let mut events = Events::new(&IoDomain::new(0)?, 1)?;
    events.queue(1, &reply)?;
    Message::new(
        SERVICE_IDENTITY_QUERY,
        name.as_bytes(),
        &[Grant::queue(reply.handle())],
    )?
    .try_send(&init)?;
    if events.next(Some(Duration::from_secs(2)))? != Some(1) {
        return Err("Service identity lookup timed out".into());
    }
    let message = reply.receive()?.ok_or(Error::InvalidData)?;
    let descriptor = message.descriptor();
    if descriptor.sender != owner
        || descriptor.kind != SERVICE_IDENTITY_QUERY
        || descriptor.count != 0
    {
        return Err(Error::InvalidData.into());
    }
    let id = u64::from_le_bytes(message.payload().try_into()?);
    if id == 0 {
        return Err("Unknown service identity".into());
    }
    Ok(id)
}

pub struct Service {
    pub supervisor_pid: u64,
    pub supervisor: Handle,
    pub inbox: MessageQueue,
    bootstrap: Option<Handle>,
}

impl Service {
    pub fn new(startup: &mut Startup<'_>) -> Result<Self> {
        let bootstrap = startup
            .bootstrap_queue
            .as_ref()
            .ok_or(Error::InvalidArgument)?;
        let mut info = ServiceInfo::default();
        let mut layout = MaybeUninit::uninit();
        let status = unsafe {
            imports::service_open(
                startup.arguments.as_ptr(),
                startup.arguments.len(),
                bootstrap.as_raw(),
                &raw mut info,
                layout.as_mut_ptr(),
            )
        };
        Error::check(status, 0)?;
        if info.supervisor_pid == 0
            || info.supervisor == info.inbox
            || [info.supervisor, info.inbox]
                .into_iter()
                .any(|raw| raw == 0 || is_err(raw))
        {
            return Err(Error::InvalidData.into());
        }
        let supervisor = unsafe { Handle::from_raw(info.supervisor) };
        let inbox = unsafe {
            MessageQueue::from_layout(Handle::from_raw(info.inbox), layout.assume_init())?
        };
        Ok(Self {
            supervisor_pid: info.supervisor_pid,
            supervisor,
            inbox,
            bootstrap: startup.bootstrap_queue.take(),
        })
    }

    pub fn start(mut startup: Startup<'_>, run: fn(Startup<'_>, Self) -> Result<()>) -> Result<()> {
        let mut service = Self::new(&mut startup)?;
        let bootstrap = service.bootstrap.take().ok_or(Error::InvalidArgument)?;
        let sender = service
            .inbox
            .handle()
            .duplicate(ObjectRights::SUBMIT | ObjectRights::TRANSFER)?;
        run(startup, service)?;
        let status = unsafe { imports::service_ready(bootstrap.as_raw(), sender.as_raw()) };
        Error::check(status, 0)?;
        Ok(())
    }

    pub fn ready(&self) -> Result<()> {
        let bootstrap = self.bootstrap.as_ref().ok_or("readiness is automatic")?;
        let status =
            unsafe { imports::service_ready(bootstrap.as_raw(), self.inbox.handle().as_raw()) };
        Error::check(status, 0)?;
        Ok(())
    }

    pub fn try_event(&mut self) -> Result<Option<ServiceEvent>> {
        let Some(header) = self.inbox.peek()? else {
            return Ok(None);
        };
        if header.kind == SHUTDOWN {
            self.inbox.discard()?;
            let valid = header.sender == self.supervisor_pid
                && header.count == 0
                && header.flags == 0
                && header.length == 0;
            return Ok(valid.then_some(ServiceEvent::Shutdown));
        }
        Ok(Packet::receive(&mut self.inbox)?.map(ServiceEvent::Message))
    }

    pub fn next_event(&mut self) -> Result<ServiceEvent> {
        loop {
            if let Some(event) = self.try_event()? {
                return Ok(event);
            }
            let mut event = 0;
            let status = unsafe {
                imports::service_wait(
                    self.supervisor.as_raw(),
                    self.inbox.handle().as_raw(),
                    self.inbox.consumed(),
                    &raw mut event,
                )
            };
            Error::check(status, 0)?;
            match event {
                SERVICE_INBOX => continue,
                SERVICE_SUPERVISOR_EXIT => return Ok(ServiceEvent::Shutdown),
                _ => return Err(Error::InvalidData.into()),
            }
        }
    }
}
