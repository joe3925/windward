use crate::Error;
use crate::io::Events;
use crate::object::Endpoint;
use crate::service::Result;
use alloc::{format, string::String, vec::Vec};
use core::str::from_utf8;
use core::time::Duration;
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::user_types::object::QueueOwner;
pub use windward_protocol::session::SYSTEM_USER;
use windward_protocol::session::{
    ACCOUNT_GROUPS, ACCOUNT_PAGE_SIZE, ACCOUNT_PRIVILEGES, ACCOUNT_REQUEST, CHANGE_PASSWORD,
    CREATE_ACCOUNT, CURRENT_ACCOUNT, DELETE_ACCOUNT, ENUMERATE, GroupPrivileges, RENAME_ACCOUNT,
    SET_ADMIN, SET_ENABLED, SET_PASSWORD,
};
use zeroize::Zeroizing;

pub struct Account {
    pub id: u64,
    pub username: String,
    pub profile: String,
    pub enabled: bool,
    pub administrator: bool,
    pub system: bool,
}

pub enum SettingsSource {
    Default,
    CurrentUser,
    User(u64),
}

pub enum Change<'a> {
    Rename(&'a str),
    Enabled(bool),
    Administrator(bool),
    ResetPassword(&'a str),
    Delete,
}

pub(crate) fn account_call(
    kind: u8,
    id: u64,
    flag: bool,
    first: &[u8],
    second: &[u8],
) -> Result<Vec<u8>> {
    if first.len() > 128 || second.len() > 128 {
        return Err(Error::InvalidArgument.into());
    }
    let endpoint = Endpoint::Accounts.open(0)?;
    let owner = endpoint.query::<QueueOwner>()?.pid;
    let mut queue = MessageQueue::create(QueueConfig::new(4, 65536))?;
    let mut events = Events::new(&IoDomain::new(0)?, 1)?;
    events.queue(1, &queue)?;
    let mut data = Zeroizing::new(Vec::with_capacity(11 + first.len() + second.len()));
    data.extend_from_slice(&[kind, flag as u8, first.len() as u8]);
    data.extend_from_slice(&id.to_le_bytes());
    data.extend_from_slice(first);
    data.extend_from_slice(second);
    Message::new(ACCOUNT_REQUEST, &data, &[Grant::queue(queue.handle())])?.try_send(&endpoint)?;
    if events.next(Some(Duration::from_secs(15)))? != Some(1) {
        return Err(Error::SessionTimeout.into());
    }
    let reply = queue.receive()?.ok_or(Error::InvalidData)?;
    if reply.descriptor().sender != owner || reply.descriptor().kind != ACCOUNT_REQUEST {
        return Err(Error::InvalidData.into());
    }
    let (status, body) = reply
        .payload()
        .split_first_chunk::<8>()
        .ok_or(Error::InvalidData)?;
    Error::check(u64::from_le_bytes(*status), 0)?;
    Ok(body.to_vec())
}

fn request(kind: u8, id: u64, flag: bool, first: &str, second: &str) -> Result<Vec<Account>> {
    let data = account_call(kind, id, flag, first.as_bytes(), second.as_bytes())?;
    let mut body = data.as_slice();
    let mut accounts = Vec::new();
    while !body.is_empty() {
        let (header, bytes) = body.split_first_chunk::<12>().ok_or(Error::InvalidData)?;
        let (name, rest) = bytes
            .split_at_checked(header[10] as usize)
            .ok_or(Error::InvalidData)?;
        let (profile, rest) = rest
            .split_at_checked(header[11] as usize)
            .ok_or(Error::InvalidData)?;
        accounts.push(Account {
            id: u64::from_le_bytes(header[..8].try_into()?),
            enabled: header[8] & 1 != 0,
            system: header[8] & 2 != 0,
            administrator: header[9] != 0,
            username: from_utf8(name)?.into(),
            profile: if profile.is_empty() {
                String::new()
            } else {
                format!(r"C:\Users\{}", from_utf8(profile)?)
            },
        });
        body = rest;
    }
    Ok(accounts)
}

pub(crate) fn memberships(kind: u8, id: u64) -> Result<Vec<u64>> {
    let mut after = 0u64;
    let mut ids = Vec::new();
    loop {
        let page = account_call(kind, id, false, &after.to_le_bytes(), &[])?;
        let (values, tail) = page.as_chunks::<8>();
        if !tail.is_empty() {
            return Err(Error::InvalidData.into());
        }
        for bytes in values {
            let value = u64::from_le_bytes(*bytes);
            if value <= after {
                return Err(Error::InvalidData.into());
            }
            ids.push(value);
            after = value;
        }
        if values.len() < ACCOUNT_PAGE_SIZE {
            return Ok(ids);
        }
    }
}

pub fn groups(id: u64) -> Result<Vec<u64>> {
    memberships(ACCOUNT_GROUPS, id)
}

pub fn effective_privileges() -> Result<GroupPrivileges> {
    let reply = account_call(ACCOUNT_PRIVILEGES, 0, false, &[], &[])?;
    let bytes = reply
        .as_slice()
        .try_into()
        .map_err(|_| Error::InvalidData)?;
    Ok(GroupPrivileges::from_bits(u64::from_le_bytes(bytes)).ok_or(Error::InvalidData)?)
}

pub fn current() -> Result<Account> {
    Ok(request(CURRENT_ACCOUNT, 0, false, "", "")?
        .pop()
        .ok_or(Error::SessionNotFound)?)
}

pub fn enumerate() -> Result<Vec<Account>> {
    let mut accounts = Vec::new();
    let mut after = 0;
    loop {
        let page = request(ENUMERATE, after, false, "", "")?;
        let count = page.len();
        for account in page {
            if account.id <= after {
                return Err(Error::InvalidData.into());
            }
            after = account.id;
            accounts.push(account);
        }
        if count < ACCOUNT_PAGE_SIZE {
            return Ok(accounts);
        }
    }
}

pub fn create(
    name: &str,
    password: &str,
    administrator: bool,
    settings: SettingsSource,
) -> Result<Account> {
    let source = match settings {
        SettingsSource::Default => 0,
        SettingsSource::CurrentUser => u64::MAX,
        SettingsSource::User(id) => id,
    };
    Ok(
        request(CREATE_ACCOUNT, source, administrator, name, password)?
            .pop()
            .ok_or(Error::InvalidData)?,
    )
}

pub fn change_password(current: &str, new: &str) -> Result<()> {
    request(CHANGE_PASSWORD, 0, false, current, new)?;
    Ok(())
}

pub fn update(id: u64, change: Change<'_>) -> Result<()> {
    let (kind, flag, value) = match change {
        Change::Rename(name) => (RENAME_ACCOUNT, false, name),
        Change::Enabled(enabled) => (SET_ENABLED, enabled, ""),
        Change::Administrator(admin) => (SET_ADMIN, admin, ""),
        Change::ResetPassword(password) => (SET_PASSWORD, false, password),
        Change::Delete => (DELETE_ACCOUNT, false, ""),
    };
    request(kind, id, flag, value, "")?;
    Ok(())
}
