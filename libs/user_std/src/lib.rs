#![no_std]

#[cfg(all(target_os = "leeward", not(target_env = "std")))]
compile_error!("user_std requires a Leeward target with the -std suffix");

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
pub mod accounts;
#[cfg(feature = "alloc")]
pub mod graphics;
#[cfg(feature = "alloc")]
pub mod groups;
#[cfg(feature = "alloc")]
pub mod policy;
#[cfg(feature = "alloc")]
pub mod registry;
pub mod exception;
pub mod filesystem;
pub mod heap;
pub mod imports;
#[cfg(feature = "alloc")]
pub mod input;
#[cfg(feature = "alloc")]
pub mod io;
#[cfg(feature = "alloc")]
pub mod ipc;
pub mod object;
pub mod process;
#[cfg(feature = "alloc")]
pub mod service;
pub mod session;
#[cfg(feature = "alloc")]
pub mod window;

use core::error;
use core::fmt::{self, Display, Formatter};
pub use imports::thread_detach as detach_thread;
use user_api::user_types::status::{IO_STATUS_FILE_ERROR_BASE, IO_STATUS_MESSAGE_ERROR_BASE, IO_STATUS_QUEUE_FULL, MsgErr, SyscallError};
pub use user_std_abi as abi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Unsupported,
    InvalidArgument,
    InvalidData,
    AlreadyInitialized,
    NoMemory,
    BufferTooSmall(usize),
    Overflow,
    QueueFull,
    SessionAccessDenied,
    SessionNotFound,
    SessionClosing,
    SessionUnavailable,
    SessionBusy,
    SessionTimeout,
    ServiceInstallFailed,
    ServiceStartFailed,
    ServiceDisabled,
    ServiceNotFound,
    ServiceDependencyFailed,
    ServiceAdminRequired,
    Io { status: u64, transferred: usize },
    Unknown(u64),
}

impl Error {
    fn check(status: u64, required: usize) -> Result<(), Self> {
        match status {
            abi::OK => Ok(()),
            abi::UNSUPPORTED => Err(Self::Unsupported),
            abi::INVALID_ARGUMENT => Err(Self::InvalidArgument),
            abi::INVALID_DATA => Err(Self::InvalidData),
            abi::ALREADY_INITIALIZED => Err(Self::AlreadyInitialized),
            abi::NO_MEMORY => Err(Self::NoMemory),
            abi::BUFFER_TOO_SMALL => Err(Self::BufferTooSmall(required)),
            abi::OVERFLOW => Err(Self::Overflow),
            abi::SESSION_ACCESS_DENIED => Err(Self::SessionAccessDenied),
            abi::SESSION_NOT_FOUND => Err(Self::SessionNotFound),
            abi::SESSION_CLOSING => Err(Self::SessionClosing),
            abi::SESSION_UNAVAILABLE => Err(Self::SessionUnavailable),
            abi::SESSION_BUSY => Err(Self::SessionBusy),
            abi::SESSION_TIMEOUT => Err(Self::SessionTimeout),
            abi::SERVICE_INSTALL_FAILED => Err(Self::ServiceInstallFailed),
            abi::SERVICE_START_FAILED => Err(Self::ServiceStartFailed),
            abi::SERVICE_DISABLED => Err(Self::ServiceDisabled),
            abi::SERVICE_NOT_FOUND => Err(Self::ServiceNotFound),
            abi::SERVICE_DEPENDENCY_FAILED => Err(Self::ServiceDependencyFailed),
            abi::SERVICE_ADMIN_REQUIRED => Err(Self::ServiceAdminRequired),
            IO_STATUS_FILE_ERROR_BASE..IO_STATUS_MESSAGE_ERROR_BASE => Err(Self::Io {
                status,
                transferred: 0,
            }),
            IO_STATUS_QUEUE_FULL => Err(Self::QueueFull),
            other if matches!(SyscallError::decode(other), Some(SyscallError::Message(MsgErr::QueueFull, _))) => {
                Err(Self::QueueFull)
            }
            other => Err(Self::Unknown(other)),
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("unsupported operation"),
            Self::InvalidArgument => f.write_str("invalid argument"),
            Self::InvalidData => f.write_str("invalid data"),
            Self::AlreadyInitialized => f.write_str("process heap already initialized"),
            Self::NoMemory => f.write_str("allocation failed"),
            Self::BufferTooSmall(size) => write!(f, "buffer requires {size} bytes"),
            Self::Overflow => f.write_str("value out of range"),
            Self::QueueFull => f.write_str("message queue full"),
            Self::SessionAccessDenied => f.write_str("session access denied"),
            Self::SessionNotFound => f.write_str("session or launch not found"),
            Self::SessionClosing => f.write_str("session is closing"),
            Self::SessionUnavailable => f.write_str("session manager unavailable"),
            Self::SessionBusy => f.write_str("session manager busy"),
            Self::SessionTimeout => f.write_str("session request timed out"),
            Self::ServiceInstallFailed => f.write_str("service installation failed"),
            Self::ServiceStartFailed => f.write_str("service failed to start"),
            Self::ServiceDisabled => f.write_str("service is disabled"),
            Self::ServiceNotFound => f.write_str("service not found"),
            Self::ServiceDependencyFailed => f.write_str("service dependency unavailable"),
            Self::ServiceAdminRequired => f.write_str("service administration privilege required"),
            Self::Io {
                status,
                transferred,
            } => {
                write!(f, "I/O status {status:#x} after {transferred} bytes")
            }
            Self::Unknown(status) => write!(f, "unknown user_std status {status:#x}"),
        }
    }
}

impl error::Error for Error {}

#[cfg(feature = "alloc")]
#[macro_export]
macro_rules! log {
    ($($args:tt)*) => {{
        use core::fmt::Write;
        let _ = writeln!($crate::io::Console, $($args)*);
    }};
}
