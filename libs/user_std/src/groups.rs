use crate::Error;
use crate::accounts::{account_call, memberships};
use crate::service::Result;
use alloc::{string::String, vec::Vec};
use core::str::from_utf8;
pub use windward_protocol::session::{ADMINISTRATORS, GroupPrivileges, SYSTEM_GROUP, USERS};
use windward_protocol::session::{
    CREATE_GROUP, DELETE_GROUP, ENUMERATE_GROUPS, GROUP_DESCRIPTION, GROUP_MEMBER, GROUP_MEMBERS,
    GROUP_PAGE_SIZE, GROUP_PRIVILEGES, RENAME_GROUP,
};

#[derive(Clone, Debug)]
pub struct Group {
    pub id: u64,
    pub name: String,
    pub description: String,
    pub privileges: GroupPrivileges,
}

fn query(kind: u8, after: u64, name: &str) -> Result<Vec<Group>> {
    let data = account_call(kind, after, false, name.as_bytes(), &[])?;
    let mut body = data.as_slice();
    let mut groups = Vec::new();
    let mut previous = after;
    while !body.is_empty() {
        let (header, fields) = body.split_first_chunk::<18>().ok_or(Error::InvalidData)?;
        let id = u64::from_le_bytes(header[..8].try_into()?);
        if id <= previous {
            return Err(Error::InvalidData.into());
        }
        previous = id;
        let privileges = GroupPrivileges::from_bits(u64::from_le_bytes(header[8..16].try_into()?))
            .ok_or(Error::InvalidData)?;
        let (name, rest) = fields
            .split_at_checked(header[16] as usize)
            .ok_or(Error::InvalidData)?;
        let (description, rest) = rest
            .split_at_checked(header[17] as usize)
            .ok_or(Error::InvalidData)?;
        groups.push(Group {
            id,
            name: from_utf8(name)?.into(),
            description: from_utf8(description)?.into(),
            privileges,
        });
        body = rest;
    }
    Ok(groups)
}

pub fn enumerate() -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    let mut after = 0;
    loop {
        let page = query(ENUMERATE_GROUPS, after, "")?;
        let count = page.len();
        groups.extend(page);
        if count < GROUP_PAGE_SIZE {
            return Ok(groups);
        }
        after = groups.last().ok_or(Error::InvalidData)?.id;
    }
}

pub fn create(name: &str) -> Result<Group> {
    Ok(query(CREATE_GROUP, 0, name)?
        .pop()
        .ok_or(Error::InvalidData)?)
}

pub fn rename(id: u64, name: &str) -> Result<()> {
    account_call(RENAME_GROUP, id, false, name.as_bytes(), &[])?;
    Ok(())
}

pub fn set_description(id: u64, description: &str) -> Result<()> {
    account_call(GROUP_DESCRIPTION, id, false, description.as_bytes(), &[])?;
    Ok(())
}

pub fn set_privileges(id: u64, privileges: GroupPrivileges) -> Result<()> {
    account_call(
        GROUP_PRIVILEGES,
        id,
        false,
        &privileges.bits().to_le_bytes(),
        &[],
    )?;
    Ok(())
}

pub fn members(id: u64) -> Result<Vec<u64>> {
    memberships(GROUP_MEMBERS, id)
}

pub fn add_member(group: u64, user: u64) -> Result<()> {
    account_call(GROUP_MEMBER, group, true, &user.to_le_bytes(), &[])?;
    Ok(())
}

pub fn remove_member(group: u64, user: u64) -> Result<()> {
    account_call(GROUP_MEMBER, group, false, &user.to_le_bytes(), &[])?;
    Ok(())
}

pub fn delete(id: u64) -> Result<()> {
    account_call(DELETE_GROUP, id, false, &[], &[])?;
    Ok(())
}
