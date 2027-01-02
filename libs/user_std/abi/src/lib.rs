#![no_std]

pub const OK: u64 = 0;
pub const PENDING: u64 = 0x103;
pub const INVALID_ARGUMENT: u64 = 0xc000_000d;
pub const NO_MEMORY: u64 = 0xc000_0017;
pub const BUFFER_TOO_SMALL: u64 = 0xc000_0023;
pub const INVALID_DATA: u64 = 0xc000_003e;
pub const UNSUPPORTED: u64 = 0xc000_00bb;
pub const ALREADY_INITIALIZED: u64 = 0xc000_0037;
pub const OVERFLOW: u64 = 0xc000_0095;
pub const SESSION_ACCESS_DENIED: u64 = 0xc000_0022;
pub const SESSION_NOT_FOUND: u64 = 0xc000_0225;
pub const SESSION_CLOSING: u64 = 0xc000_020c;
pub const SESSION_UNAVAILABLE: u64 = 0xc000_0467;
pub const SESSION_BUSY: u64 = 0xc000_00e8;
pub const SESSION_TIMEOUT: u64 = 0xc000_00b5;

pub const SERVICE_READY: u32 = 1;
pub const SERVICE_SHUTDOWN: u32 = 2;
pub const SERVICE_STATUS: u32 = 6;
pub const SERVICE_START: u32 = 7;
pub const SERVICE_STOP: u32 = 8;
pub const SERVICE_RESTART: u32 = 9;
pub const SERVICE_INSTALL: u32 = 12;
pub const SERVICE_IDENTITY_QUERY: u32 = 13;
pub const SERVICE_INSTALL_FAILED: u64 = 0xc000_0142;
pub const SERVICE_START_FAILED: u64 = 0xc000_0143;
pub const SERVICE_DISABLED: u64 = 0xc000_041f;
pub const SERVICE_NOT_FOUND: u64 = 0xc000_0420;
pub const SERVICE_DEPENDENCY_FAILED: u64 = 0xc000_0421;
pub const SERVICE_ADMIN_REQUIRED: u64 = 0xc000_0061;

pub const SERVICE_INBOX: u32 = 0;
pub const SERVICE_SUPERVISOR_EXIT: u32 = 1;

pub const SESSION_LAUNCH: u32 = 0x500;
pub const SESSION_WAIT: u32 = 0x501;
pub const SESSION_INFO: u32 = 0x502;
pub const SESSION_MEMBER: u32 = 0x503;
pub const SESSION_LAUNCH_ELEVATED: u32 = 0x525;
pub const SESSION_INSTALL_DRIVER: u32 = 0x52c;
pub const SESSION_WAIT_INFINITE: u64 = u64::MAX;

pub const HANDLER_LAST: u32 = 0;
pub const HANDLER_FIRST: u32 = 1;
pub const HANDLER_UNHANDLED: u32 = 2;

pub const APPLICATION_RESOURCES: u32 = 1;
pub const APPLICATION_CONFIG: u32 = 2;
pub const APPLICATION_DATA: u32 = 3;
pub const APPLICATION_CACHE: u32 = 4;
pub const APPLICATION_TEMP: u32 = 5;

pub const OBJECT_PATH: u32 = 0;
pub const OBJECT_NAME: u32 = 1;
pub const MAX_KNOWN_OBJECT_BYTES: usize = 128;

pub const DIRECTORY_ROOT: u32 = 1;
pub const DIRECTORY_SERVICES: u32 = 2;
pub const DIRECTORY_INIT: u32 = 3;
pub const DIRECTORY_AUTHENTICATION: u32 = 4;
pub const DIRECTORY_DISPLAY: u32 = 5;
pub const DIRECTORY_SESSION_MANAGER: u32 = 6;
pub const DIRECTORY_SESSIONS: u32 = 7;
pub const DIRECTORY_SESSION: u32 = 8;
pub const DIRECTORY_DESKTOP: u32 = 9;
pub const DIRECTORY_DESKTOP_MANAGER: u32 = 10;
pub const DIRECTORY_LOGIN: u32 = 11;

pub const QUEUE_INIT_INFORMATION: u32 = 101;
pub const QUEUE_INIT_CONTROL: u32 = 102;
pub const QUEUE_AUTHENTICATE: u32 = 103;
pub const QUEUE_SESSION_LAUNCH: u32 = 104;
pub const QUEUE_SESSION_INFORMATION: u32 = 105;
pub const QUEUE_SESSION_CONTROL: u32 = 106;
pub const QUEUE_DISPLAY_INFORMATION: u32 = 107;
pub const QUEUE_DISPLAY_PRESENTATION: u32 = 108;
pub const QUEUE_DISPLAY_CONTROL: u32 = 109;
pub const QUEUE_WINDOW_MANAGER: u32 = 110;
pub const QUEUE_DESKTOP_CONTROL: u32 = 111;
pub const QUEUE_LOGIN_DESKTOP: u32 = 112;
pub const QUEUE_LOGIN: u32 = 113;
pub const QUEUE_ACCOUNTS: u32 = 114;

pub const OBJECT_MONITOR_MANAGER: u32 = 201;
pub const OBJECT_PROGRAM: u32 = 202;
pub const OBJECT_INPUT: u32 = 203;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileMetadata {
    pub size: u64,
    pub attributes: u32,
    pub is_directory: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LaunchedProcess {
    pub id: u64,
    pub pid: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SessionInfo {
    pub session_id: u64,
    pub desktop_pid: u64,
    pub manager_pid: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ServiceInfo {
    pub supervisor_pid: u64,
    pub supervisor: u64,
    pub inbox: u64,
}
