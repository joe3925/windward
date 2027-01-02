use crate::{Error, abi, imports};
#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::str::from_utf8;
use user_api::Handle;
#[cfg(feature = "alloc")]
use user_api::message::{MessageQueue, QueueConfig};
use user_api::object::ObjectRights;
#[cfg(feature = "alloc")]
use user_api::object::{ObjectTag, Principal};
#[cfg(feature = "alloc")]
use user_api::process;
use user_api::user_types::object::QueueOwner;
use user_api::user_types::status::is_err;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u32)]
pub enum Directory {
    Root = abi::DIRECTORY_ROOT,
    Services = abi::DIRECTORY_SERVICES,
    Init = abi::DIRECTORY_INIT,
    Authentication = abi::DIRECTORY_AUTHENTICATION,
    Display = abi::DIRECTORY_DISPLAY,
    SessionManager = abi::DIRECTORY_SESSION_MANAGER,
    DesktopManager = abi::DIRECTORY_DESKTOP_MANAGER,
    Login = abi::DIRECTORY_LOGIN,
    Sessions = abi::DIRECTORY_SESSIONS,
    Session = abi::DIRECTORY_SESSION,
    Desktop = abi::DIRECTORY_DESKTOP,
}

impl Directory {
    pub const ALL: &[Self] = &[
        Self::Root,
        Self::Services,
        Self::Init,
        Self::Authentication,
        Self::Display,
        Self::SessionManager,
        Self::DesktopManager,
        Self::Login,
        Self::Sessions,
        Self::Session,
        Self::Desktop,
    ];

    #[cfg(feature = "alloc")]
    pub fn path(self, session: u64) -> Result<String, Error> {
        resolve(self as u32, session, abi::OBJECT_PATH)
    }

    #[cfg(feature = "alloc")]
    pub fn name(self) -> Result<String, Error> {
        if self == Self::Session {
            return Err(Error::InvalidArgument);
        }
        resolve(self as u32, 0, abi::OBJECT_NAME)
    }

    pub fn open(self, session: u64, rights: ObjectRights) -> Result<Handle, Error> {
        open(self as u32, session, rights)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u32)]
pub enum Endpoint {
    InitInformation = abi::QUEUE_INIT_INFORMATION,
    InitControl = abi::QUEUE_INIT_CONTROL,
    Authenticate = abi::QUEUE_AUTHENTICATE,
    Accounts = abi::QUEUE_ACCOUNTS,
    SessionLaunch = abi::QUEUE_SESSION_LAUNCH,
    SessionInformation = abi::QUEUE_SESSION_INFORMATION,
    SessionControl = abi::QUEUE_SESSION_CONTROL,
    DisplayInformation = abi::QUEUE_DISPLAY_INFORMATION,
    DisplayPresentation = abi::QUEUE_DISPLAY_PRESENTATION,
    DisplayControl = abi::QUEUE_DISPLAY_CONTROL,
    DesktopControl = abi::QUEUE_DESKTOP_CONTROL,
    LoginDesktop = abi::QUEUE_LOGIN_DESKTOP,
    Login = abi::QUEUE_LOGIN,
    WindowManager = abi::QUEUE_WINDOW_MANAGER,
}

impl Endpoint {
    #[cfg(feature = "alloc")]
    pub fn path(self, session: u64) -> Result<String, Error> {
        resolve(self as u32, session, abi::OBJECT_PATH)
    }

    #[cfg(feature = "alloc")]
    pub fn name(self) -> Result<String, Error> {
        resolve(self as u32, 0, abi::OBJECT_NAME)
    }

    pub fn open(self, session: u64) -> Result<Handle, Error> {
        open(self as u32, session, ObjectRights::SUBMIT)
    }

    pub fn observe(self, session: u64) -> Result<Handle, Error> {
        open(self as u32, session, ObjectRights::OBSERVE)
    }

    pub fn owner(self, session: u64) -> Result<u64, Error> {
        let owner = self
            .observe(session)?
            .query::<QueueOwner>()
            .map_err(|_| Error::InvalidData)?;
        Ok(owner.pid)
    }

    #[cfg(feature = "alloc")]
    pub fn publish_inbox(
        self,
        inbox: &MessageQueue,
        recipients: &[Principal<'_>],
    ) -> Result<(), Box<dyn core::error::Error>> {
        self.publish_queue(0, inbox.handle(), recipients, false)
    }

    #[cfg(feature = "alloc")]
    pub fn publish(
        self,
        session: u64,
        recipients: &[Principal<'_>],
        config: QueueConfig,
    ) -> Result<MessageQueue, Box<dyn core::error::Error>> {
        let queue = MessageQueue::create(config)?;
        let alias = !matches!(self, Self::SessionLaunch | Self::WindowManager);
        self.publish_queue(session, queue.handle(), recipients, alias)?;
        Ok(queue)
    }

    #[cfg(feature = "alloc")]
    fn publish_queue(
        self,
        session: u64,
        queue: &Handle,
        recipients: &[Principal<'_>],
        alias: bool,
    ) -> Result<(), Box<dyn core::error::Error>> {
        let path = self.path(session)?;
        let (parent, name) = path.rsplit_once('\\').ok_or(Error::InvalidData)?;
        let directory = Handle::open(parent, ObjectTag::Directory, ObjectRights::CREATE_CHILD)?;
        for &recipient in recipients {
            queue.set_access(recipient, ObjectRights::SUBMIT | ObjectRights::OBSERVE)?;
        }
        if alias {
            process::objects()?.publish(name, queue)?;
        }
        directory.publish(name, queue)?;
        Ok(())
    }
}

#[cfg(feature = "alloc")]
pub fn input_path() -> Result<String, Error> {
    resolve(abi::OBJECT_INPUT, 0, abi::OBJECT_PATH)
}

#[cfg(feature = "alloc")]
pub fn monitor_path() -> Result<String, Error> {
    resolve(abi::OBJECT_MONITOR_MANAGER, 0, abi::OBJECT_PATH)
}

#[cfg(feature = "alloc")]
pub fn program_path(pid: u64) -> Result<String, Error> {
    resolve(abi::OBJECT_PROGRAM, pid, abi::OBJECT_PATH)
}

#[cfg(feature = "alloc")]
fn resolve(id: u32, scope: u64, part: u32) -> Result<String, Error> {
    let mut buffer = [0; abi::MAX_KNOWN_OBJECT_BYTES];
    let mut length = 0;
    let status = unsafe {
        imports::known_object(
            id,
            scope,
            part,
            buffer.as_mut_ptr(),
            buffer.len(),
            &raw mut length,
        )
    };
    Error::check(status, length)?;
    let bytes = buffer.get(..length).ok_or(Error::InvalidData)?;
    let value = from_utf8(bytes).map_err(|_| Error::InvalidData)?;
    if value.is_empty() || bytes.contains(&0) {
        return Err(Error::InvalidData);
    }
    let mut result = String::new();
    result
        .try_reserve_exact(length)
        .map_err(|_| Error::NoMemory)?;
    result.push_str(value);
    Ok(result)
}

pub(crate) fn open(id: u32, scope: u64, rights: ObjectRights) -> Result<Handle, Error> {
    let mut raw = 0;
    let status = unsafe { imports::known_object_open(id, scope, rights.bits(), &raw mut raw) };
    Error::check(status, 0)?;
    if raw == 0 || is_err(raw) {
        return Err(Error::InvalidData);
    }
    Ok(unsafe { Handle::from_raw(raw) })
}
