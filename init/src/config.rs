use crate::{Manager, Service, request_start};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::str::from_utf8;
use core::time::Duration;
use registry_format::value::Value::{Bool, Str, U32, U64};
use registry_format::{Key, Message as _, SERVICES_ROOT, Value, image_checksum, value};
use user_api::Handle;
use user_api::io::IoDomain;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::{ObjectRights, Principal};
use user_api::process::ImageIntegrity;
use user_api::security::{DeviceInterfaceId, Privileges, create_context};
use user_api::user_types::message::{MAX_MESSAGE_BYTES, MIN_QUEUE_SLOTS};
use user_api::user_types::object::QueueOwner;
use user_std::filesystem::{File, OpenFlags};
use user_std::io::Events;
use user_std::log;
use user_std::object::{Directory, Endpoint};
use user_std::registry::{create_key, read_key};
use user_std::service::Result;
use windward_protocol::session::{AccountIdentity, SERVICE_IDENTITY, SYSTEM_USER};
use windward_util::{
    MAX_IMAGE, MAX_MANIFEST, parse, service_binding, validate_image, validate_services,
};

pub const PUBLISH: ObjectRights = ObjectRights::CREATE_CHILD.union(ObjectRights::REMOVE_CHILD);

pub fn core_service(name: &str) -> bool {
    ["auth", "sessionmgr", "login", "desktopmgr", "display"]
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Start {
    Automatic,
    Demand,
    Disabled,
}

#[derive(Clone, Copy)]
pub enum Restart {
    Never,
    OnFailure,
    Always,
}

pub struct Unit {
    pub name: String,
    pub user: Option<u64>,
    pub interfaces: Vec<DeviceInterfaceId>,
    pub context: Handle,
    pub integrity: ImageIntegrity,
    pub parameters: Vec<u8>,
    pub dependencies: Vec<usize>,
    pub missing_dependencies: bool,
    pub start: Start,
    pub administrator: bool,
    pub install_services: bool,
    pub restart: Restart,
}

pub fn service_identity(request: &[u8]) -> Result<AccountIdentity> {
    let auth = Endpoint::Authenticate.open(0)?;
    let sender = auth.query::<QueueOwner>()?.pid;
    let mut reply = MessageQueue::create(QueueConfig::new(MIN_QUEUE_SLOTS, MAX_MESSAGE_BYTES))?;
    let mut events = Events::new(&IoDomain::new(0)?, 1)?;
    events.queue(1, &reply)?;
    Message::new(SERVICE_IDENTITY, request, &[Grant::queue(reply.handle())])?.try_send(&auth)?;
    if events.next(Some(Duration::from_secs(2)))? != Some(1) {
        return Err("service identity request timed out".into());
    }
    let response = reply.receive()?.ok_or("missing service identity")?;
    if response.descriptor().sender != sender || response.descriptor().kind != SERVICE_IDENTITY {
        return Err("invalid service identity reply".into());
    }
    AccountIdentity::decode(response.payload())
        .ok_or_else(|| "invalid or disabled service account".into())
}

pub(crate) fn read(path: &str, limit: usize) -> Result<Vec<u8>> {
    if !matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        || path.len() > 4096
        || path.contains('\0')
    {
        return Err("invalid installation path".into());
    }
    let (mut file, size) = File::open_with_size(path, OpenFlags::ReadOnly | OpenFlags::Open)?;
    let size = usize::try_from(size)?;
    if size == 0 || size > limit {
        return Err("invalid installation file size".into());
    }
    let mut data = Vec::new();
    data.try_reserve_exact(size)?;
    data.resize(size, 0);
    let mut offset = 0;
    while offset < size {
        let end = size.min(offset + 256 * 1024);
        let count = file.read(&mut data[offset..end])?;
        if count == 0 {
            return Err("short installation file".into());
        }
        offset += count;
    }
    Ok(data)
}

fn entries<'a>(
    key: &'a Key,
    name: &str,
) -> impl Iterator<Item = (&'a str, Option<&'a value::Value>)> + use<'a> {
    key.sub_keys.get(name).into_iter().flat_map(|key| {
        key.values
            .iter()
            .map(|(name, data)| (name.as_str(), data.value.as_ref()))
    })
}

impl Manager {
    pub fn register(&mut self, name: &str, key: &Key, source: Option<&str>) -> Result<()> {
        let image = key.string("ImagePath").ok_or("missing service ImagePath")?;
        let user = match (
            key.string("User"),
            key.values.get("UserId").and_then(|v| v.value.as_ref()),
        ) {
            (Some(name), None) if name.eq_ignore_ascii_case("System") && source.is_none() => None,
            (Some(name), Some(U64(id)))
                if !name.eq_ignore_ascii_case("System") && *id > SYSTEM_USER =>
            {
                Some(*id)
            }
            _ if source.is_none() => {
                log!("init: skipping {name}, missing or invalid service account");
                return Ok(());
            }
            _ => return Err("service requires a dedicated account".into()),
        };
        if user.is_some() && core_service(name) {
            return Err("reserved service requires System".into());
        }
        let start = match key.number("Start") {
            Some(2) => Start::Automatic,
            Some(3) => Start::Demand,
            Some(4) => Start::Disabled,
            _ => return Err("invalid service Start".into()),
        };
        let flag = |field: &str| -> Result<bool> {
            match key.values.get(field) {
                None => Ok(false),
                Some(data) => match data.value {
                    Some(Bool(enabled)) => Ok(enabled),
                    _ => Err(format!("invalid service {field}").into()),
                },
            }
        };
        let administrator = flag("Administrator")?;
        let install_services = flag("InstallServices")?;
        let restart = match key.string("Restart") {
            None if !key.values.contains_key("Restart") => Restart::Never,
            Some("never") => Restart::Never,
            Some("on-failure") => Restart::OnFailure,
            Some("always") => Restart::Always,
            _ => return Err("invalid service restart policy".into()),
        };
        let privileges = if key.values.contains_key("RequiredPrivileges") {
            key.number("RequiredPrivileges")
                .and_then(Privileges::from_bits)
                .ok_or("invalid service privileges")?
        } else {
            Privileges::empty()
        };
        let mut devices = Vec::new();
        for (interface, rights) in entries(key, "Devices") {
            let interface = DeviceInterfaceId::new(interface).ok_or("invalid device interface")?;
            let Some(U64(rights)) = rights else {
                return Err("invalid device grant".into());
            };
            let rights = ObjectRights::from_bits(*rights).ok_or("invalid device rights")?;
            devices.push((interface, rights));
        }
        if user.is_some()
            && (administrator
                || install_services
                || !privileges.is_empty()
                || devices
                    .iter()
                    .any(|(_, rights)| !ObjectRights::OBSERVE.contains(*rights))
                || entries(key, "ObjectDirectories").any(|(_, id)| !matches!(id, Some(Str(_)))))
        {
            return Err("service requests system-only permissions".into());
        }
        let executable = if let Some(source) = source {
            let bytes = read(source, MAX_IMAGE)?;
            validate_image(&bytes)?;
            Some(bytes)
        } else {
            None
        };
        let binding = service_binding(name, key);
        let checksum = if let Some(bytes) = &executable {
            image_checksum(&binding, bytes)
        } else if let Some(checksum) = key.checksum() {
            checksum
        } else {
            log!("init: skipping {name}, missing or invalid checksum");
            return Ok(());
        };
        let context = create_context(image, privileges, &devices)?;
        let mut created = Vec::new();
        let mut output = None;
        let setup = (|| -> Result<()> {
            for (_, id) in entries(key, "ObjectDirectories") {
                let (parent, component) = match id {
                    Some(U32(id)) => {
                        let object = Directory::ALL
                            .iter()
                            .copied()
                            .find(|item| *item as u32 == *id)
                            .ok_or("unknown object directory")?;
                        let parent = if object == Directory::Sessions {
                            &self.root
                        } else {
                            &self.directory
                        };
                        (parent, object.name()?)
                    }
                    Some(Str(name)) => (&self.directory, name.clone()),
                    _ => return Err("invalid service object directory".into()),
                };
                let directory = parent.create_directory(&component)?;
                created.push((parent, component));
                directory.set_access(Principal::Everyone, ObjectRights::TRAVERSE)?;
                directory.set_access(Principal::Context(&context), PUBLISH)?;
            }
            if let Some(mut bytes) = executable.as_deref() {
                let file = output.insert(File::open_with_flags(
                    image,
                    OpenFlags::CreateNew | OpenFlags::WriteOnly | OpenFlags::WriteThrough,
                )?);
                while !bytes.is_empty() {
                    let count = file.write(&bytes[..bytes.len().min(256 * 1024)])?;
                    if count == 0 {
                        return Err("short service image write".into());
                    }
                    bytes = &bytes[count..];
                }
                file.flush()?;
                let mut registered = key.clone();
                registered.set_checksum(checksum);
                create_key(&format!("{SERVICES_ROOT}/{name}"), &registered)?;
            }
            Ok(())
        })();
        if let Err(error) = setup {
            if let Some(file) = output
                && let Err(reason) = file.delete()
            {
                log!("init: cannot remove {image} ({reason})");
            }
            for (parent, component) in created.into_iter().rev() {
                if let Err(reason) = parent.remove(&component) {
                    log!("init: cannot remove {component} ({reason})");
                }
            }
            return Err(error);
        }
        let unit = Unit {
            name: String::from(name),
            user,
            interfaces: devices.into_iter().map(|(id, _)| id).collect(),
            context,
            integrity: ImageIntegrity { binding, checksum },
            parameters: key
                .sub_keys
                .get("Parameters")
                .map(Key::encode_to_vec)
                .unwrap_or_default(),
            dependencies: Vec::new(),
            missing_dependencies: false,
            start,
            administrator,
            install_services,
            restart,
        };
        self.services.push(Service {
            unit,
            active: None,
            launch_at: None,
            failures: 0,
            waiters: Vec::new(),
        });
        Ok(())
    }

    pub fn resolve_services(&mut self, definitions: &Key, order: &[&str], installed: Option<&str>) {
        self.services
            .sort_by_key(|s| order.iter().position(|&name| name == s.unit.name));
        for index in 0..self.services.len() {
            let (previous, rest) = self.services.split_at_mut(index);
            let unit = &mut rest[0].unit;
            unit.dependencies.clear();
            let Some(key) = definitions.sub_keys.get(&unit.name) else {
                unit.missing_dependencies = true;
                continue;
            };
            unit.missing_dependencies = false;
            for (_, dependency) in entries(key, "DependOnService") {
                let Some(Str(name)) = dependency else {
                    unit.missing_dependencies = true;
                    break;
                };
                let Some(i) = previous.iter().position(|s| s.unit.name == *name) else {
                    unit.missing_dependencies = true;
                    break;
                };
                unit.dependencies.push(i);
                unit.missing_dependencies |= previous[i].unit.start == Start::Disabled
                    || previous[i].unit.missing_dependencies;
            }
            if unit.start == Start::Automatic && installed.is_none_or(|name| name == unit.name) {
                if unit.missing_dependencies {
                    log!("init: {} has unavailable dependencies", unit.name);
                } else {
                    request_start(&mut self.services, index, Duration::ZERO);
                }
            }
        }
    }

    pub fn install(&mut self, payload: &[u8]) -> Result<()> {
        let (requester, payload) = if let Some(request) = payload.strip_prefix(&[0]) {
            let (id, paths) = request
                .split_first_chunk::<8>()
                .ok_or("missing service caller")?;
            (Some(u64::from_le_bytes(*id)), paths)
        } else {
            (None, payload)
        };
        let (manifest, executable) = from_utf8(payload)?
            .split_once('\0')
            .ok_or("expected manifest and executable paths")?;
        let (name, mut key) = parse(from_utf8(&read(manifest, MAX_MANIFEST)?)?)?;
        let account = key.string("User").ok_or("missing service account")?;
        if core_service(&name) || account.eq_ignore_ascii_case("System") {
            return Err("runtime installation cannot assign System".into());
        }
        let identity = service_identity(account.as_bytes())?;
        if requester.is_some_and(|id| id != identity.user) {
            return Err("service account differs from delegated installer".into());
        }
        key.values.insert(
            "UserId".into(),
            Value {
                value: Some(U64(identity.user)),
            },
        );
        let mut definitions = read_key(SERVICES_ROOT)?;
        if definitions.sub_keys.insert(name.clone(), key).is_some() {
            return Err("service or driver already installed".into());
        }
        let order = validate_services(&definitions, false)?;
        self.register(&name, &definitions.sub_keys[&name], Some(executable))?;
        self.resolve_services(&definitions, &order, Some(&name));
        log!("init: installed {name}");
        Ok(())
    }
}
