use alloc::{collections::BTreeSet, format, vec, vec::Vec};
use core::str::from_utf8;
use core::time::Duration;
use registry_format::storage::Hive;
use registry_format::{FRAME_CHECKSUM_LEN, FRAME_HEADER_LEN, decode_frame, encode_frame};
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::user_types::object::QueueOwner;
use user_std::Error;
use user_std::abi::OK;
use user_std::filesystem::{File, OpenFlags, create_dir, list_dir, set_security};
use user_std::io::Events;
use user_std::ipc::words;
use user_std::object::Endpoint;
use user_std::registry::{create_key, read_key};
use user_std::service::Result;
use windward_accounts::{
    ADMINISTRATORS, Account, DIRECTORIES, Database, Group, Message as _, SYSTEM_GROUP, SYSTEM_USER,
    USERS, hive_descriptor, profile_descriptor, valid_name,
};
use windward_protocol::session::{
    ACCOUNT_CALLER, ACCOUNT_GROUPS, ACCOUNT_PAGE_SIZE, ACCOUNT_PRIVILEGES, CHANGE_PASSWORD,
    CREATE_ACCOUNT, CREATE_GROUP, CURRENT_ACCOUNT, DELETE_ACCOUNT, DELETE_GROUP, ENUMERATE,
    ENUMERATE_GROUPS, GROUP_DESCRIPTION, GROUP_MEMBER, GROUP_MEMBERS, GROUP_PAGE_SIZE,
    GROUP_PRIVILEGES, GroupPrivileges, RENAME_ACCOUNT, RENAME_GROUP, SET_ADMIN, SET_ENABLED,
    SET_PASSWORD,
};

const PATH: &str = r"C:\system\security\accounts.db";

fn read_all(file: &mut File, mut buffer: &mut [u8]) -> Result<()> {
    while !buffer.is_empty() {
        let count = file.read(buffer)?;
        if count == 0 {
            return Err("Incomplete account database".into());
        }
        buffer = &mut buffer[count..];
    }
    Ok(())
}

fn provision(id: u64, source: u64) -> Result<()> {
    let mut key = read_key("SETTINGS/DefaultUser")?;
    if source != 0 {
        let mut previous = read_key(&format!("USERS/{source}"))?;
        for name in ["Appearance", "Preferences"] {
            if let Some(tree) = previous.sub_keys.remove(name) {
                key.sub_keys.insert(name.into(), tree);
            }
        }
        if let Some(desktop) = previous.sub_keys.get_mut("Desktop") {
            for name in ["Wallpaper", "Taskbar", "WindowManager"] {
                if let Some(value) = desktop.values.remove(name) {
                    key.sub_keys
                        .entry("Desktop".into())
                        .or_default()
                        .values
                        .insert(name.into(), value);
                }
            }
        }
    }
    create_key(&format!("USERS/{id}"), &key)?;
    set_security(&Hive::User(id).directory(), &hive_descriptor(id))?;
    Ok(())
}

fn valid_group(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.trim() == name
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'_' | b'-'))
}

pub fn load() -> Result<Database> {
    let (mut file, size) = File::open_with_size(PATH, OpenFlags::Open | OpenFlags::ReadOnly)?;
    let mut remaining = size;
    let mut bytes = Vec::new();
    let mut db = Database::default();
    while remaining != 0 {
        bytes.resize(FRAME_HEADER_LEN, 0);
        read_all(&mut file, &mut bytes)?;
        let payload_len = u64::from_le_bytes(bytes[12..20].try_into()?);
        let size = payload_len
            .checked_add((FRAME_HEADER_LEN + FRAME_CHECKSUM_LEN) as u64)
            .filter(|&n| n <= remaining)
            .ok_or("Invalid account frame size")?;
        remaining -= size;
        let length = usize::try_from(size)?;
        bytes
            .try_reserve(length - FRAME_HEADER_LEN)
            .map_err(|_| "Account frame too large")?;
        bytes.resize(length, 0);
        read_all(&mut file, &mut bytes[FRAME_HEADER_LEN..])?;
        let (generation, payload, _) =
            decode_frame(&bytes, 1).map_err(|_| "Invalid account database frame")?;
        if Some(generation) != db.generation.checked_add(1) {
            return Err("Invalid account database sequence".into());
        }
        db = Database::decode(payload)?;
        if db.generation != generation {
            return Err("Invalid account generation".into());
        }
    }
    let legacy = db.groups.is_empty() && db.next_group_id == 0;
    if legacy {
        db.add_builtins();
        if let Some(index) = db
            .accounts
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, a)| a.name.eq_ignore_ascii_case("System").then_some(i))
        {
            let suffix = (1u64..)
                .find(|n| {
                    let name = format!("System_{n}");
                    !db.accounts
                        .iter()
                        .any(|a| a.name.eq_ignore_ascii_case(&name))
                })
                .ok_or("Cannot reserve System username")?;
            db.accounts[index].name = format!("System_{suffix}");
        }
    }
    let mut names = BTreeSet::new();
    let mut profiles = BTreeSet::new();
    let mut groups = BTreeSet::new();
    if db.groups.len() < 3
        || db.groups[0].id != ADMINISTRATORS
        || db.groups[0].name != "Administrators"
        || db.groups[1].id != USERS
        || db.groups[1].name != "Users"
        || db.groups[2].id != SYSTEM_GROUP
        || db.groups[2].name != "System"
        || db.groups.windows(2).any(|pair| pair[0].id >= pair[1].id)
        || db.groups.iter().any(|g| {
            g.id >= db.next_group_id
                || !valid_group(&g.name)
                || !groups.insert(g.name.to_ascii_lowercase())
                || g.description.len() > 128
                || GroupPrivileges::from_bits(g.privileges).is_none()
        })
        || db.accounts.first().is_none_or(|a| {
            a.id != SYSTEM_USER
                || !a.system
                || !a.enabled
                || a.name != "System"
                || a.groups != [SYSTEM_GROUP]
                || !a.profile.is_empty()
                || a.pending_logout != 0
                || a.pending_delete
        })
        || db.accounts.windows(2).any(|pair| pair[0].id >= pair[1].id)
        || !db.accounts.iter().any(|a| a.administrator() && a.enabled)
        || db.accounts.iter().skip(1).any(|a| {
            a.system
                || a.name.eq_ignore_ascii_case("System")
                || !valid_name(&a.name)
                || !valid_name(&a.profile)
                || a.id >= db.next_id
                || !names.insert(a.name.to_ascii_lowercase())
                || !profiles.insert(a.profile.to_ascii_lowercase())
                || !a.groups.contains(&USERS)
                || a.groups.contains(&SYSTEM_GROUP)
                || a.groups
                    .iter()
                    .any(|id| db.groups.binary_search_by_key(id, |g| g.id).is_err())
                || (a.pending_delete && (a.pending_logout == 0 || a.enabled))
        })
    {
        return Err("Invalid account database".into());
    }
    if legacy {
        let upgraded = db.clone();
        persist(&mut db, upgraded)?;
    }
    Ok(db)
}

pub fn persist(db: &mut Database, mut next: Database) -> Result<()> {
    if !next.accounts.iter().any(|a| a.administrator() && a.enabled) {
        return Err("Last administrator".into());
    }
    next.generation = db.generation.checked_add(1).ok_or("Invalid generation")?;
    let frame = encode_frame(1, next.generation, &next)?;
    let (mut file, size) = File::open_with_size(
        PATH,
        OpenFlags::Open | OpenFlags::ReadWrite | OpenFlags::WriteThrough,
    )?;
    if file.append(&frame)? != frame.len() {
        file.set_len(size)?;
        return Err("Incomplete account write".into());
    }
    file.flush()?;
    *db = next;
    Ok(())
}

fn group_request(
    db: &mut Database,
    kind: u8,
    mut id: u64,
    flag: bool,
    first: &[u8],
    administrator: bool,
) -> Result<Vec<u8>> {
    let mut response = OK.to_le_bytes().to_vec();
    if matches!(kind, ACCOUNT_GROUPS | GROUP_MEMBERS) {
        let after = u64::from_le_bytes(first.try_into()?);
        if kind == ACCOUNT_GROUPS {
            let account = db
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or("Unknown account")?;
            let start = db.groups.partition_point(|g| g.id <= after);
            for group in db.groups[start..]
                .iter()
                .filter(|g| account.groups.contains(&g.id))
                .take(ACCOUNT_PAGE_SIZE)
            {
                response.extend_from_slice(&group.id.to_le_bytes());
            }
        } else {
            db.groups
                .binary_search_by_key(&id, |g| g.id)
                .map_err(|_| "Unknown group")?;
            let start = db.accounts.partition_point(|a| a.id <= after);
            for member in db.accounts[start..]
                .iter()
                .filter(|a| a.groups.contains(&id))
                .take(ACCOUNT_PAGE_SIZE)
            {
                response.extend_from_slice(&member.id.to_le_bytes());
            }
        }
        return Ok(response);
    }
    if kind != ENUMERATE_GROUPS {
        if !administrator {
            return Err("Administrator approval required".into());
        }
        let mut next = db.clone();
        let generation = db.generation.checked_add(1).ok_or("Invalid generation")?;
        if matches!(kind, CREATE_GROUP | RENAME_GROUP) {
            let name = from_utf8(first)?;
            if !valid_group(name)
                || db.groups.iter().any(|g| {
                    g.name.eq_ignore_ascii_case(name) && (kind == CREATE_GROUP || g.id != id)
                })
            {
                return Err("Invalid group name".into());
            }
        }
        if kind == CREATE_GROUP {
            id = db.next_group_id;
            next.next_group_id = id.checked_add(1).ok_or("Group ID limit")?;
            next.groups.push(Group {
                id,
                name: from_utf8(first)?.into(),
                ..Default::default()
            });
        } else {
            let index = db
                .groups
                .binary_search_by_key(&id, |g| g.id)
                .map_err(|_| "Unknown group")?;
            if id <= SYSTEM_GROUP && !(id == ADMINISTRATORS && kind == GROUP_MEMBER) {
                return Err("Reserved group".into());
            }
            match kind {
                RENAME_GROUP => next.groups[index].name = from_utf8(first)?.into(),
                GROUP_DESCRIPTION => {
                    let description = from_utf8(first)?;
                    if description.chars().any(char::is_control) {
                        return Err("Invalid group description".into());
                    }
                    next.groups[index].description = description.into();
                }
                GROUP_MEMBER => {
                    let member = u64::from_le_bytes(first.try_into()?);
                    let account = next
                        .accounts
                        .iter_mut()
                        .find(|a| a.id == member && !a.system && a.pending_logout == 0)
                        .ok_or("Unknown or inactive account")?;
                    if account.groups.contains(&id) == flag {
                        return Ok(response);
                    }
                    if flag {
                        account.groups.push(id);
                    } else {
                        account.groups.retain(|group| *group != id);
                        account.pending_logout = generation;
                    }
                }
                DELETE_GROUP | GROUP_PRIVILEGES => {
                    let revoked = if kind == DELETE_GROUP {
                        next.groups.remove(index);
                        true
                    } else {
                        let granted =
                            GroupPrivileges::from_bits(u64::from_le_bytes(first.try_into()?))
                                .ok_or("Invalid group privileges")?;
                        next.groups[index].privileges = granted.bits();
                        db.groups[index].privileges & !granted.bits() != 0
                    };
                    if revoked {
                        for account in next.accounts.iter_mut().filter(|a| a.groups.contains(&id)) {
                            if account.pending_logout == 0 {
                                account.pending_logout = generation;
                            }
                            if kind == DELETE_GROUP {
                                account.groups.retain(|group| *group != id);
                            }
                        }
                    }
                }
                _ => return Err("Invalid group request".into()),
            }
        }
        persist(db, next)?;
        if kind != CREATE_GROUP {
            return Ok(response);
        }
    }
    let start = if kind == CREATE_GROUP {
        db.groups.len() - 1
    } else {
        db.groups.partition_point(|g| g.id <= id)
    };
    for group in db.groups[start..].iter().take(GROUP_PAGE_SIZE) {
        response.extend_from_slice(&group.id.to_le_bytes());
        response.extend_from_slice(&group.privileges.to_le_bytes());
        response.extend_from_slice(&[group.name.len() as u8, group.description.len() as u8]);
        response.extend_from_slice(group.name.as_bytes());
        response.extend_from_slice(group.description.as_bytes());
    }
    Ok(response)
}

pub fn request(db: &mut Database, pid: u64, data: &[u8]) -> Result<Vec<u8>> {
    let (header, body) = data.split_first_chunk::<11>().ok_or("Invalid request")?;
    let (first, second) = body
        .split_at_checked(header[2] as usize)
        .ok_or("Invalid length")?;
    if first.len() > 128 || second.len() > 128 || header[1] > 1 {
        return Err("Invalid account request".into());
    }
    let kind = header[0];
    let flag = header[1] != 0;
    let mut id = u64::from_le_bytes(header[3..].try_into()?);
    let endpoint = Endpoint::SessionInformation.open(0)?;
    let owner = endpoint.query::<QueueOwner>()?.pid;
    let mut queue = MessageQueue::create(QueueConfig::new(4, 1024))?;
    let mut events = Events::new(&IoDomain::new(0)?, 1)?;
    events.queue(1, &queue)?;
    Message::new(
        ACCOUNT_CALLER,
        &pid.to_le_bytes(),
        &[Grant::queue(queue.handle())],
    )?
    .try_send(&endpoint)?;
    if events.next(Some(Duration::from_secs(2)))? != Some(1) {
        return Err("No session response".into());
    }
    let reply = queue.receive()?.ok_or("Missing response")?;
    if reply.descriptor().sender != owner || reply.descriptor().kind != ACCOUNT_CALLER {
        return Err("Invalid sender".into());
    }
    let Some([OK, user, elevated]) = words(reply.payload()) else {
        return Err("Access denied".into());
    };
    let caller = db
        .accounts
        .iter()
        .find(|a| a.id == user && (a.active() || kind == CURRENT_ACCOUNT))
        .ok_or("Inactive account")?;
    let administrator = elevated == 1 && caller.administrator();
    let privileges = db.privileges(caller, administrator);
    let mut response = OK.to_le_bytes().to_vec();
    if kind == ACCOUNT_PRIVILEGES {
        response.extend_from_slice(&privileges.bits().to_le_bytes());
        return Ok(response);
    }
    if matches!(
        kind,
        ACCOUNT_GROUPS
            | GROUP_MEMBERS
            | ENUMERATE_GROUPS
            | CREATE_GROUP
            | RENAME_GROUP
            | DELETE_GROUP
            | GROUP_DESCRIPTION
            | GROUP_PRIVILEGES
            | GROUP_MEMBER
    ) {
        return group_request(db, kind, id, flag, first, administrator);
    }
    if kind == CURRENT_ACCOUNT || kind == CHANGE_PASSWORD {
        id = user
    }
    if !matches!(kind, ENUMERATE | CURRENT_ACCOUNT) {
        let delegated = match kind {
            CHANGE_PASSWORD => true,
            CREATE_ACCOUNT => {
                !flag
                    && matches!(id, 0 | u64::MAX)
                    && privileges.contains(GroupPrivileges::CREATE_ACCOUNTS)
            }
            SET_ENABLED | SET_PASSWORD => {
                let access = if kind == SET_ENABLED {
                    !flag && privileges.contains(GroupPrivileges::DISABLE_ACCOUNTS)
                } else {
                    privileges.contains(GroupPrivileges::RESET_PASSWORDS)
                };
                access
                    && db
                        .accounts
                        .iter()
                        .any(|a| a.id == id && a.groups == [USERS])
            }
            _ => false,
        };
        if !administrator && !delegated {
            return Err("Administrator approval required".into());
        }
        let new_password = match kind {
            CREATE_ACCOUNT | CHANGE_PASSWORD => Some(second),
            SET_PASSWORD => Some(first),
            _ => None,
        };
        if new_password.is_some_and(|password| password.len() < 15) {
            return Err("Use at least 15 characters for the password.".into());
        }
        let mut next = db.clone();
        if matches!(kind, CREATE_ACCOUNT | RENAME_ACCOUNT) {
            let name = from_utf8(first)?;
            if !valid_name(name)
                || name.eq_ignore_ascii_case("System")
                || db.accounts.iter().any(|a| {
                    a.name.eq_ignore_ascii_case(name) && (kind == CREATE_ACCOUNT || a.id != id)
                })
            {
                return Err("Invalid account name".into());
            }
        }
        if kind == CREATE_ACCOUNT {
            let source = if id == u64::MAX { user } else { id };
            if source != 0 && !db.accounts.iter().any(|a| a.id == source && !a.system) {
                return Err("Invalid settings source".into());
            }
            id = db.next_id;
            let mut account = Account::new(id, from_utf8(first)?, flag, second)?;
            let mut buffer = vec![0; 4096];
            let names = loop {
                let capacity = buffer.len();
                match list_dir(r"C:\Users", &mut buffer) {
                    Ok(names) => break names,
                    Err(Error::BufferTooSmall(size)) if size > capacity => {
                        buffer
                            .try_reserve(size - capacity)
                            .map_err(|_| "Cannot allocate profile list")?;
                        buffer.resize(size, 0);
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let mut suffix = id;
            while names
                .clone()
                .any(|name| name.eq_ignore_ascii_case(&account.profile))
                || db
                    .accounts
                    .iter()
                    .any(|prior| prior.profile.eq_ignore_ascii_case(&account.profile))
            {
                let tail = format!("_{suffix}");
                let prefix = &account.name[..account.name.len().min(32 - tail.len())];
                account.profile = format!("{prefix}{tail}");
                suffix = suffix.checked_add(1).ok_or("Profile suffix overflow")?;
            }
            let directory = format!(r"C:\Users\{}", account.profile);
            next.next_id = id.checked_add(1).ok_or("Account ID limit")?;
            persist(db, next)?;
            create_dir(&directory)?;
            set_security(&directory, &profile_descriptor(id))?;
            for child in DIRECTORIES {
                create_dir(&format!(r"{directory}\{child}"))?;
            }
            provision(id, source)?;
            next = db.clone();
            next.accounts.push(account);
        } else {
            let index = next
                .accounts
                .iter()
                .position(|a| a.id == id)
                .ok_or("Unknown account")?;
            let account = &mut next.accounts[index];
            if account.system || account.pending_logout != 0 {
                return Err("Account is signing out".into());
            }
            match kind {
                RENAME_ACCOUNT => account.name = from_utf8(first)?.into(),
                SET_ENABLED if flag => account.enabled = true,
                SET_ENABLED | DELETE_ACCOUNT => {
                    account.enabled = false;
                    account.pending_delete = kind == DELETE_ACCOUNT;
                    account.pending_logout =
                        db.generation.checked_add(1).ok_or("Invalid generation")?;
                }
                SET_ADMIN => {
                    if !flag && account.administrator() {
                        account.pending_logout =
                            db.generation.checked_add(1).ok_or("Invalid generation")?;
                    }
                    account.groups.retain(|group| *group != ADMINISTRATORS);
                    if flag {
                        account.groups.push(ADMINISTRATORS)
                    }
                }
                SET_PASSWORD => account.set_password(first)?,
                CHANGE_PASSWORD if account.verify(first) => account.set_password(second)?,
                _ => return Err("Invalid operation".into()),
            }
        }
        persist(db, next)?;
    }
    let accounts = if kind == ENUMERATE {
        let start = db.accounts.partition_point(|a| a.id <= id);
        let remaining = &db.accounts[start..];
        &remaining[..remaining.len().min(ACCOUNT_PAGE_SIZE)]
    } else {
        let index = db
            .accounts
            .binary_search_by_key(&id, |a| a.id)
            .map_err(|_| "Unknown account")?;
        &db.accounts[index..=index]
    };
    for a in accounts {
        response.extend_from_slice(&a.id.to_le_bytes());
        response.extend_from_slice(&[
            a.enabled as u8 | ((a.system as u8) << 1),
            a.administrator() as u8,
            a.name.len() as u8,
            a.profile.len() as u8,
        ]);
        response.extend_from_slice(a.name.as_bytes());
        response.extend_from_slice(a.profile.as_bytes());
    }
    Ok(response)
}
