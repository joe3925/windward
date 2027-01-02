extern crate alloc;

use alloc::{string::String, vec::Vec};
use bitflags::bitflags;
use core::str::from_utf8;

pub const ADMINISTRATORS: u64 = 1;
pub const USERS: u64 = 2;
pub const SYSTEM_GROUP: u64 = 3;
pub const SYSTEM_USER: u64 = 1;

pub const ACTIVATE: u32 = 0x510;
pub const LOGIN_PID: u32 = 0x511;
pub const LOCK: u32 = 0x513;
pub const LOGOUT: u32 = 0x514;
pub const FULLSCREEN: u32 = 0x515;
pub const SWITCH: u32 = 0x516;
pub const AUTH_BIND: u32 = 0x517;
pub const AUTH_BEGIN: u32 = 0x518;
pub const AUTH_PENDING: u32 = 0x519;
pub const AUTH_RESULT: u32 = 0x51a;
pub const AUTH_CANCEL: u32 = 0x51b;
pub const REGISTER: u32 = 0x51c;
pub const PROMPT: u32 = 0x51d;
pub const DESKTOP_READY: u32 = 0x51e;
pub const BACKGROUND_IMAGE: u32 = 0x51f;
pub const LOGIN_BIND: u32 = 0x520;
pub const LOGIN_BOUND: u32 = 0x521;
pub const CREATE_DESKTOP: u32 = 0x522;
pub const CLOSE_DESKTOP: u32 = 0x523;
pub const DESKTOP_CLOSED: u32 = 0x524;
pub const APPROVAL_REQUEST: u32 = 0x526;
pub const APPROVAL_CHALLENGE: u32 = 0x527;
pub const APPROVAL_PRESENT: u32 = 0x528;
pub const APPROVAL_DECISION: u32 = 0x529;
pub const APPROVAL_CANCEL: u32 = 0x52a;
pub const APPROVAL_READY: u32 = 0x52b;
pub const ELEVATE_PROCESS: u64 = 1;
pub const INSTALL_DRIVER: u64 = 2;
pub const CONSENT: u64 = 1;
pub const CREDENTIALS: u64 = 2;
pub const MAX_DESKTOPS: usize = 256;

pub const LOGIN_VIEW: u32 = 0x52c;
pub const LOGIN_KEY: u32 = 0x52d;
pub const ACCOUNT_REQUEST: u32 = 0x52e;
pub const ACCOUNT_CALLER: u32 = 0x52f;

pub const ACCOUNT_LOGOUT: u32 = 0x530;
pub const ACCOUNT_CLOSED: u32 = 0x531;
pub const LOGOUT_NOTICE: u32 = 0x532;
pub const SERVICE_IDENTITY: u32 = 0x533;

pub const ACCOUNT_PAGE_SIZE: usize = 512;
pub const ENUMERATE: u8 = 1;
pub const CREATE_ACCOUNT: u8 = 2;
pub const RENAME_ACCOUNT: u8 = 3;
pub const SET_ENABLED: u8 = 4;
pub const SET_ADMIN: u8 = 5;
pub const SET_PASSWORD: u8 = 6;
pub const DELETE_ACCOUNT: u8 = 7;
pub const CHANGE_PASSWORD: u8 = 8;
pub const CURRENT_ACCOUNT: u8 = 9;
pub const ENUMERATE_GROUPS: u8 = 10;
pub const CREATE_GROUP: u8 = 11;
pub const RENAME_GROUP: u8 = 12;
pub const DELETE_GROUP: u8 = 13;
pub const GROUP_DESCRIPTION: u8 = 14;
pub const GROUP_PRIVILEGES: u8 = 15;
pub const GROUP_MEMBER: u8 = 16;
pub const GROUP_MEMBERS: u8 = 17;
pub const ACCOUNT_GROUPS: u8 = 18;
pub const ACCOUNT_PRIVILEGES: u8 = 19;
pub const GROUP_PAGE_SIZE: usize = 256;
pub const SWITCH_MANAGER: u64 = 3;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct GroupPrivileges: u64 {
        const CREATE_ACCOUNTS = 1 << 0;
        const DISABLE_ACCOUNTS = 1 << 1;
        const RESET_PASSWORDS = 1 << 2;
        const INSTALL_DRIVERS = 1 << 3;
        const INSTALL_SERVICES = 1 << 4;
    }
}

#[derive(Clone, Debug, Default)]
pub struct AccountIdentity {
    pub user: u64,
    pub profile: String,
    pub groups: Vec<u64>,
    pub privileges: GroupPrivileges,
}

impl AccountIdentity {
    pub fn encode(&self, output: &mut Vec<u8>) {
        output.extend_from_slice(&self.user.to_le_bytes());
        output.extend_from_slice(&self.privileges.bits().to_le_bytes());
        output.push(self.profile.len() as u8);
        output.extend_from_slice(self.profile.as_bytes());
        for group in &self.groups {
            output.extend_from_slice(&group.to_le_bytes());
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (head, body) = bytes.split_first_chunk::<17>()?;
        let user = u64::from_le_bytes(head[..8].try_into().ok()?);
        let privileges =
            GroupPrivileges::from_bits(u64::from_le_bytes(head[8..16].try_into().ok()?))?;
        let (profile, rest) = body.split_at_checked(head[16] as usize)?;
        let (ids, tail) = rest.as_chunks::<8>();
        if user <= SYSTEM_USER
            || ids.is_empty()
            || !tail.is_empty()
            || !(1..=32).contains(&profile.len())
            || !profile
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        let groups: Vec<_> = ids.iter().copied().map(u64::from_le_bytes).collect();
        if !groups.contains(&USERS) || groups.contains(&SYSTEM_GROUP) || groups.contains(&0) {
            return None;
        }
        Some(Self {
            user,
            profile: from_utf8(profile).ok()?.into(),
            groups,
            privileges,
        })
    }
}
