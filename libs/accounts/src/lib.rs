#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use argon2::{Algorithm, Argon2, Params, Version};
use constant_time_eq::constant_time_eq;
pub use prost::Message;
use user_acl::{AccessTarget, FileRights, Inheritance, SecurityDescriptor};
use user_api::system::random;
pub use windward_protocol::session::{ADMINISTRATORS, SYSTEM_GROUP, SYSTEM_USER, USERS};
use windward_protocol::session::{AccountIdentity, GroupPrivileges};
use zeroize::Zeroizing;

pub const DIRECTORIES: [&str; 4] = ["Documents", "Desktop", "Downloads", "AppData"];

pub fn profile_descriptor(user: u64) -> SecurityDescriptor {
    let mut acl = SecurityDescriptor::new(user);
    acl.inherit = false;
    acl.allow_group(SYSTEM_GROUP, FileRights::FULL_CONTROL);
    acl.allow_group(ADMINISTRATORS, FileRights::MODIFY);
    acl.allow_user(user, FileRights::FULL_CONTROL);
    acl
}

pub fn hive_descriptor(user: u64) -> SecurityDescriptor {
    let mut acl = SecurityDescriptor::new(SYSTEM_USER);
    acl.inherit = false;
    let rights = FileRights::READ | FileRights::WRITE | FileRights::TRAVERSE;
    acl.allow_group(SYSTEM_GROUP, FileRights::FULL_CONTROL);
    acl.allow_group(ADMINISTRATORS, rights);
    acl.allow_user(user, rights);
    for entry in &mut acl.entries {
        if entry.target != AccessTarget::Group(SYSTEM_GROUP) {
            entry.inheritance = Inheritance::ThisObject;
        }
    }
    acl
}

#[derive(Clone, Message)]
pub struct Database {
    #[prost(uint64, tag = "1")]
    pub generation: u64,
    #[prost(uint64, tag = "2")]
    pub next_id: u64,
    #[prost(message, repeated, tag = "3")]
    pub accounts: Vec<Account>,
    #[prost(message, repeated, tag = "4")]
    pub groups: Vec<Group>,
    #[prost(uint64, tag = "5")]
    pub next_group_id: u64,
}

#[derive(Clone, Message)]
pub struct Group {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub description: String,
    #[prost(uint64, tag = "4")]
    pub privileges: u64,
}

impl Database {
    pub fn initial(admin: Account) -> Self {
        let mut db = Self {
            generation: 1,
            next_id: admin.id + 1,
            accounts: vec![admin],
            ..Default::default()
        };
        db.add_builtins();
        db
    }

    pub fn add_builtins(&mut self) {
        self.accounts.insert(
            0,
            Account {
                id: SYSTEM_USER,
                name: "System".into(),
                groups: vec![SYSTEM_GROUP],
                enabled: true,
                system: true,
                ..Default::default()
            },
        );
        self.next_group_id = 1000;
        self.groups = [
            (ADMINISTRATORS, "Administrators", GroupPrivileges::all()),
            (USERS, "Users", GroupPrivileges::empty()),
            (SYSTEM_GROUP, "System", GroupPrivileges::all()),
        ]
        .into_iter()
        .map(|(id, name, privileges)| Group {
            id,
            name: name.into(),
            privileges: privileges.bits(),
            ..Default::default()
        })
        .collect();
    }

    pub fn privileges(&self, account: &Account, elevated: bool) -> GroupPrivileges {
        let mut privileges = GroupPrivileges::empty();
        for id in &account.groups {
            if (*id != ADMINISTRATORS || elevated)
                && let Ok(index) = self.groups.binary_search_by_key(id, |g| g.id)
            {
                privileges |= GroupPrivileges::from_bits_truncate(self.groups[index].privileges);
            }
        }
        privileges
    }

    pub fn identity(&self, account: &Account, elevated: bool) -> AccountIdentity {
        AccountIdentity {
            user: account.id,
            profile: account.profile.clone(),
            groups: account.groups.clone(),
            privileges: self.privileges(account, elevated),
        }
    }
}

#[derive(Clone, Message)]
pub struct Account {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(string, tag = "3")]
    pub profile: String,
    #[prost(uint64, repeated, tag = "4")]
    pub groups: Vec<u64>,
    #[prost(bool, tag = "5")]
    pub enabled: bool,
    #[prost(bytes = "vec", tag = "6")]
    salt: Vec<u8>,
    #[prost(bytes = "vec", tag = "7")]
    verifier: Vec<u8>,
    #[prost(uint64, tag = "8")]
    pub pending_logout: u64,
    #[prost(bool, tag = "9")]
    pub pending_delete: bool,
    #[prost(bool, tag = "10")]
    pub system: bool,
}

pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && !matches!(
            name.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "PUBLIC"
        )
        && !matches!(
            name.to_ascii_uppercase().as_bytes(),
            [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
        )
}

fn derive(password: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, &'static str> {
    let mut output = Zeroizing::new([0; 32]);
    let params = Params::new(19456, 2, 1, Some(32)).map_err(|_| "Invalid password parameters")?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password, salt, output.as_mut())
        .map_err(|_| "Password hashing failed")?;
    Ok(output)
}

impl Account {
    pub fn administrator(&self) -> bool {
        self.groups.contains(&ADMINISTRATORS)
    }

    pub fn active(&self) -> bool {
        !self.system && self.enabled && self.pending_logout == 0
    }

    pub fn new(
        id: u64,
        name: &str,
        administrator: bool,
        password: &[u8],
    ) -> Result<Self, &'static str> {
        if name.eq_ignore_ascii_case("System") || id <= SYSTEM_USER {
            return Err("The System account is reserved.");
        }
        if !valid_name(name) {
            return Err("Use 1 to 32 letters, digits, underscores or hyphens.");
        }
        let mut account = Self {
            id,
            name: name.into(),
            profile: name.into(),
            groups: if administrator {
                vec![USERS, ADMINISTRATORS]
            } else {
                vec![USERS]
            },
            enabled: true,
            ..Default::default()
        };
        account.set_password(password)?;
        Ok(account)
    }

    pub fn set_password(&mut self, password: &[u8]) -> Result<(), &'static str> {
        if self.system {
            return Err("The System account has no password.");
        }
        if password.len() > 128 || !password.iter().all(|b| matches!(b, 32..=126)) {
            return Err("Use up to 128 printable characters.");
        }
        let mut salt = [0; 16];
        random(&mut salt).map_err(|_| "Firmware random source unavailable.")?;
        self.verifier = derive(password, &salt)?.to_vec();
        self.salt = salt.to_vec();
        Ok(())
    }

    pub fn verify(&self, password: &[u8]) -> bool {
        self.active()
            && self.salt.len() == 16
            && self.verifier.len() == 32
            && derive(password, &self.salt)
                .is_ok_and(|key| constant_time_eq(&key[..], &self.verifier))
    }
}
