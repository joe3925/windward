use crate::{Error, abi, imports};
#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use core::str::from_utf8;
use user_api::Handle;
#[cfg(feature = "alloc")]
use user_api::message::MessageQueue;
use user_api::object::ObjectRights;
#[cfg(feature = "alloc")]
use user_api::object::{ObjectTag, Principal};
#[cfg(feature = "alloc")]
use user_api::process;
#[cfg(feature = "alloc")]
use user_api::user_types::message::MAX_MESSAGE_BYTES;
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
    Private = abi::DIRECTORY_PRIVATE,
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
        Self::Private,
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

    pub fn owner(self, session: u64) -> Result<u64, Error> {
        let owner = self
            .open(session)?
            .query::<QueueOwner>()
            .map_err(|_| Error::InvalidData)?;
        Ok(owner.pid)
    }

    #[cfg(feature = "alloc")]
    pub fn publish_inbox(self, inbox: &MessageQueue) -> Result<(), Box<dyn core::error::Error>> {
        let path = self.path(0)?;
        let (parent, name) = path.rsplit_once('\\').ok_or(Error::InvalidData)?;
        let directory = Handle::open(parent, ObjectTag::Directory, ObjectRights::CREATE_CHILD)?;
        directory.publish(name, inbox.handle(), Principal::Everyone)?;
        Ok(())
    }

    #[cfg(feature = "alloc")]
    pub fn publish(
        self,
        session: u64,
        recipient: Principal<'_>,
    ) -> Result<MessageQueue, Box<dyn core::error::Error>> {
        let path = self.path(session)?;
        let (parent, name) = path.rsplit_once('\\').ok_or(Error::InvalidData)?;
        let directory = Handle::open(parent, ObjectTag::Directory, ObjectRights::CREATE_CHILD)?;
        let capacity = if self == Self::SessionLaunch {
            MAX_MESSAGE_BYTES
        } else {
            65536
        };
        let queue = if matches!(self, Self::SessionLaunch | Self::WindowManager) {
            MessageQueue::create(128, capacity)?
        } else {
            MessageQueue::create_named(&process::objects()?, name, 128, capacity)?
        };
        directory.publish(name, queue.handle(), recipient)?;
        Ok(queue)
    }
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
