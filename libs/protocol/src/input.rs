pub const SUBSCRIBE: u32 = 0x660;
pub const SUBSCRIBED: u32 = 0x661;
pub const REJECTED: u32 = 0x662;
pub const UNSUBSCRIBE: u32 = 0x663;
pub const RAW: u32 = 0x664;
pub const RESET: u32 = 0x665;

pub const RAW_KEYBOARD: u32 = 1;
pub const RAW_POINTER: u32 = 1 << 1;
pub const DEVICE_CHANGES: u32 = 1 << 2;
pub const EXCLUSIVE_POINTER: u32 = 1 << 3;
pub const NO_LEGACY: u32 = 1 << 4;
pub const ALL: u32 = RAW_KEYBOARD | RAW_POINTER | DEVICE_CHANGES | EXCLUSIVE_POINTER | NO_LEGACY;

pub const fn valid_subscription(flags: u32) -> bool {
    flags & !ALL == 0
        && flags & (RAW_KEYBOARD | RAW_POINTER | DEVICE_CHANGES) != 0
        && (flags & EXCLUSIVE_POINTER == 0 || flags & RAW_POINTER != 0)
}
