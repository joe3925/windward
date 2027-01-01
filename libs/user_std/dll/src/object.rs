use crate::io::status;
use core::fmt::{self, Write};
use core::ptr::from_ref;
use core::str::from_utf8;
use user_api::object::{ObjectRights, ObjectTag};
use user_api::user_types::device::display::MONITOR_INTERFACE;
use user_api::user_types::device::input::INPUT_INTERFACE;
use user_api::user_types::status::is_err;
use user_api::{Error, Handle};
use user_std_abi::{
    BUFFER_TOO_SMALL, DIRECTORY_AUTHENTICATION, DIRECTORY_DESKTOP, DIRECTORY_DESKTOP_MANAGER,
    DIRECTORY_DISPLAY, DIRECTORY_INIT, DIRECTORY_LOGIN, DIRECTORY_PRIVATE, DIRECTORY_ROOT,
    DIRECTORY_SERVICES, DIRECTORY_SESSION, DIRECTORY_SESSION_MANAGER, DIRECTORY_SESSIONS,
    INVALID_ARGUMENT, INVALID_DATA, MAX_KNOWN_OBJECT_BYTES, OBJECT_INPUT, OBJECT_MONITOR_MANAGER, OBJECT_NAME,
    OBJECT_PATH, OBJECT_PROGRAM, OK, OVERFLOW, QUEUE_AUTHENTICATE, QUEUE_DESKTOP_CONTROL,
    QUEUE_DISPLAY_CONTROL, QUEUE_DISPLAY_INFORMATION, QUEUE_DISPLAY_PRESENTATION,
    QUEUE_INIT_CONTROL, QUEUE_INIT_INFORMATION, QUEUE_LOGIN, QUEUE_LOGIN_DESKTOP,
    QUEUE_SESSION_CONTROL, QUEUE_SESSION_INFORMATION, QUEUE_SESSION_LAUNCH, QUEUE_WINDOW_MANAGER,
    UNSUPPORTED,
};

pub(super) fn borrow(raw: &u64) -> Result<&Handle, Error> {
    if *raw == 0 || is_err(*raw) {
        return Err(Error::InvalidArgument);
    }
    Ok(unsafe { &*from_ref(raw).cast::<Handle>() })
}

struct ObjectPath {
    bytes: [u8; MAX_KNOWN_OBJECT_BYTES],
    len: usize,
}

impl Write for ObjectPath {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let end = self.len + value.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(value.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl ObjectPath {
    const EMPTY: Self = Self {
        bytes: [0; MAX_KNOWN_OBJECT_BYTES],
        len: 0,
    };

    fn resolve(&mut self, id: u32, scope: u64, part: u32) -> Result<ObjectTag, u64> {
        let (tag, parent, name) = match id {
            DIRECTORY_ROOT => (ObjectTag::Directory, 0, "Objects"),
            DIRECTORY_SERVICES => (ObjectTag::Directory, DIRECTORY_ROOT, "Services"),
            DIRECTORY_INIT => (ObjectTag::Directory, DIRECTORY_SERVICES, "Init"),
            DIRECTORY_LOGIN => (ObjectTag::Directory, DIRECTORY_SERVICES, "Login"),
            DIRECTORY_PRIVATE if part == OBJECT_NAME => (ObjectTag::Directory, 0, "Private"),
            DIRECTORY_PRIVATE => {
                let parent = u32::try_from(scope).map_err(|_| INVALID_ARGUMENT)?;
                if !matches!(
                    parent,
                    DIRECTORY_AUTHENTICATION
                        | DIRECTORY_DISPLAY
                        | DIRECTORY_DESKTOP_MANAGER
                        | DIRECTORY_LOGIN
                        | DIRECTORY_SESSION_MANAGER
                ) {
                    return Err(INVALID_ARGUMENT);
                }
                (ObjectTag::Directory, parent, "Private")
            }
            DIRECTORY_AUTHENTICATION => {
                (ObjectTag::Directory, DIRECTORY_SERVICES, "Authentication")
            }
            DIRECTORY_DISPLAY => (ObjectTag::Directory, DIRECTORY_SERVICES, "Display"),
            DIRECTORY_SESSION_MANAGER => {
                (ObjectTag::Directory, DIRECTORY_SERVICES, "SessionManager")
            }
            DIRECTORY_DESKTOP_MANAGER => {
                (ObjectTag::Directory, DIRECTORY_SERVICES, "DesktopManager")
            }
            DIRECTORY_SESSIONS => (ObjectTag::Directory, DIRECTORY_ROOT, "Sessions"),
            DIRECTORY_SESSION => {
                if scope == 0 {
                    return Err(INVALID_ARGUMENT);
                }
                self.resolve(DIRECTORY_SESSIONS, scope, part)?;
                write!(self, r"\{scope}").map_err(|_| OVERFLOW)?;
                return Ok(ObjectTag::Directory);
            }
            DIRECTORY_DESKTOP => (ObjectTag::Directory, DIRECTORY_SESSION, "Desktop"),
            QUEUE_INIT_INFORMATION => (ObjectTag::Queue, DIRECTORY_INIT, "Information"),
            QUEUE_INIT_CONTROL => (ObjectTag::Queue, DIRECTORY_INIT, "Control"),
            QUEUE_AUTHENTICATE => (ObjectTag::Queue, DIRECTORY_AUTHENTICATION, "Authenticate"),
            QUEUE_LOGIN => (ObjectTag::Queue, DIRECTORY_LOGIN, "Inbox"),
            QUEUE_SESSION_LAUNCH => (ObjectTag::Queue, DIRECTORY_SESSION, "Launch"),
            QUEUE_SESSION_INFORMATION => {
                (ObjectTag::Queue, DIRECTORY_SESSION_MANAGER, "Information")
            }
            QUEUE_SESSION_CONTROL => (ObjectTag::Queue, DIRECTORY_SESSION_MANAGER, "Control"),
            QUEUE_DISPLAY_INFORMATION => (ObjectTag::Queue, DIRECTORY_DISPLAY, "Information"),
            QUEUE_DISPLAY_PRESENTATION => (ObjectTag::Queue, DIRECTORY_DISPLAY, "Presentation"),
            QUEUE_DISPLAY_CONTROL => (ObjectTag::Queue, DIRECTORY_DISPLAY, "Control"),
            QUEUE_DESKTOP_CONTROL => (ObjectTag::Queue, DIRECTORY_DESKTOP_MANAGER, "Control"),
            QUEUE_LOGIN_DESKTOP => (ObjectTag::Queue, DIRECTORY_DESKTOP_MANAGER, "Login"),
            QUEUE_WINDOW_MANAGER => (ObjectTag::Queue, DIRECTORY_DESKTOP, "WindowManager"),
            OBJECT_INPUT => {
                write!(self, r"\Links\Devices\{INPUT_INTERFACE}").map_err(|_| OVERFLOW)?;
                return Ok(ObjectTag::Device);
            }
            OBJECT_MONITOR_MANAGER => {
                write!(self, r"\Links\Devices\{MONITOR_INTERFACE}").map_err(|_| OVERFLOW)?;
                return Ok(ObjectTag::Device);
            }
            OBJECT_PROGRAM => {
                if scope == 0 {
                    return Err(INVALID_ARGUMENT);
                }
                write!(self, r"\Process\{scope}\Program").map_err(|_| OVERFLOW)?;
                return Ok(ObjectTag::Program);
            }
            _ => return Err(UNSUPPORTED),
        };
        if parent != 0 && part == OBJECT_PATH {
            if matches!(
                id,
                QUEUE_DISPLAY_CONTROL
                    | QUEUE_DESKTOP_CONTROL
                    | QUEUE_LOGIN_DESKTOP
                    | QUEUE_AUTHENTICATE
                    | QUEUE_LOGIN
            ) {
                self.resolve(DIRECTORY_PRIVATE, parent.into(), part)?;
            } else {
                self.resolve(parent, scope, part)?;
            }
        }
        write!(self, r"\{name}").map_err(|_| OVERFLOW)?;
        Ok(tag)
    }

    fn lookup(&mut self, id: u32, scope: u64, part: u32) -> Result<(ObjectTag, &str), u64> {
        self.len = 0;
        let tag = self.resolve(id, scope, part)?;
        let text = from_utf8(&self.bytes[..self.len]).map_err(|_| INVALID_DATA)?;
        Ok((tag, text))
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn known_object(
    id: u32,
    scope: u64,
    part: u32,
    out: *mut u8,
    capacity: usize,
    required: *mut usize,
) -> u64 {
    if required.is_null() || !required.is_aligned() || (capacity != 0 && out.is_null()) {
        return INVALID_ARGUMENT;
    }
    unsafe { required.write(0) };
    let mut buffer = ObjectPath::EMPTY;
    let path = match buffer.lookup(id, scope, part) {
        Ok((_, path)) => path,
        Err(error) => return error,
    };
    let value = match part {
        OBJECT_PATH => path,
        OBJECT_NAME => path.rsplit('\\').next().unwrap_or(path),
        _ => return INVALID_ARGUMENT,
    };
    unsafe { required.write(value.len()) };
    if capacity < value.len() {
        return BUFFER_TOO_SMALL;
    }
    unsafe { out.copy_from_nonoverlapping(value.as_ptr(), value.len()) };
    OK
}

#[unsafe(no_mangle)]
unsafe extern "C" fn known_object_open(id: u32, scope: u64, rights: u64, out: *mut u64) -> u64 {
    if out.is_null() || !out.is_aligned() {
        return INVALID_ARGUMENT;
    }
    unsafe { out.write(0) };
    let Some(rights) = ObjectRights::from_bits(rights) else {
        return INVALID_ARGUMENT;
    };
    match open(id, scope, rights) {
        Ok(handle) => {
            unsafe { out.write(handle.into_raw()) };
            OK
        }
        Err(error) => error,
    }
}

pub(super) fn open(id: u32, scope: u64, rights: ObjectRights) -> Result<Handle, u64> {
    let mut buffer = ObjectPath::EMPTY;
    let (tag, path) = buffer.lookup(id, scope, OBJECT_PATH)?;
    if tag == ObjectTag::Queue && rights != ObjectRights::SUBMIT {
        return Err(INVALID_ARGUMENT);
    }
    Handle::open(path, tag, rights).map_err(status)
}
