use crate::{Manager, Service, request_start};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::str::from_utf8;
use core::time::Duration;
use registry_format::value::Value::{Bool, Str, U32, U64};
use registry_format::{Key, Message, SERVICES_ROOT, value};
use user_api::Handle;
use user_api::object::{ObjectRights, Principal};
use user_api::security::{DeviceInterfaceId, Privileges, create_context};
use user_api::system::{registry_create_key, registry_read_key};
use user_std::filesystem::{File, OpenFlags};
use user_std::log;
use user_std::object::Directory;
use user_std::service::Result;
use windward_util::{MAX_IMAGE, MAX_MANIFEST, parse, validate_image, validate_services};

pub const PUBLISH: ObjectRights = ObjectRights::CREATE_CHILD.union(ObjectRights::REMOVE_CHILD);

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
    pub context: Handle,
    pub parameters: Vec<u8>,
    pub dependencies: Vec<usize>,
    pub start: Start,
    pub administrator: bool,
    pub restart: Restart,
}

pub fn registry() -> Result<Key> {
    let mut bytes = vec![0; 16 * 1024];
    loop {
        let length = registry_read_key(SERVICES_ROOT, &mut bytes)?;
        if length <= bytes.len() {
            return Ok(Key::decode(&bytes[..length])?);
        }
        bytes.try_reserve_exact(length - bytes.len())?;
        bytes.resize(length, 0);
    }
}

fn read(path: &str, limit: usize) -> Result<Vec<u8>> {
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
    pub fn register(&mut self, name: &str, key: &Key, executable: Option<&[u8]>) -> Result<()> {
        let image = key.string("ImagePath").ok_or("missing service ImagePath")?;
        let start = match key.number("Start") {
            Some(2) => Start::Automatic,
            Some(3) => Start::Demand,
            Some(4) => Start::Disabled,
            _ => return Err("invalid service Start".into()),
        };
        let administrator = match key.values.get("Administrator") {
            None => false,
            Some(data) => match data.value {
                Some(Bool(enabled)) => enabled,
                _ => return Err("invalid service Administrator".into()),
            },
        };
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
        let mut dependencies = Vec::new();
        for (_, dependency) in entries(key, "DependOnService") {
            let Some(Str(dependency)) = dependency else {
                return Err("invalid service dependency".into());
            };
            dependencies.push(
                self.services
                    .iter()
                    .position(|s| s.unit.name == *dependency)
                    .ok_or("missing service dependency")?,
            );
        }
        let mut devices = Vec::new();
        for (interface, rights) in entries(key, "Devices") {
            let interface = DeviceInterfaceId::new(interface).ok_or("invalid device interface")?;
            let Some(U64(rights)) = rights else {
                return Err("invalid device grant".into());
            };
            let rights = ObjectRights::from_bits(*rights).ok_or("invalid device rights")?;
            devices.push((interface, rights));
        }
        let context = create_context(image, privileges, &devices, &[&self.group])?;
        let private = Directory::Private.name()?;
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
                let (_, _, directory) = created.push_mut((parent, component, directory));
                directory.set_access(Principal::Everyone, ObjectRights::TRAVERSE)?;
                directory.set_access(Principal::Identity(&context), PUBLISH)?;
                if parent == &self.directory {
                    let internal = directory.create_directory(&private)?;
                    internal.set_access(Principal::Group(&self.group), ObjectRights::TRAVERSE)?;
                    internal.set_access(Principal::Identity(&context), PUBLISH)?;
                }
            }
            if let Some(mut bytes) = executable {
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
                registry_create_key(&format!("{SERVICES_ROOT}/{name}"), &key.encode_to_vec())?;
            }
            Ok(())
        })();
        if let Err(error) = setup {
            if let Some(file) = output
                && let Err(reason) = file.delete()
            {
                log!("init: cannot remove {image} ({reason})");
            }
            for (parent, component, directory) in created.into_iter().rev() {
                if parent == &self.directory {
                    let _ = directory.remove(&private);
                }
                if let Err(reason) = parent.remove(&component) {
                    log!("init: cannot remove {component} ({reason})");
                }
            }
            return Err(error);
        }
        let unit = Unit {
            name: String::from(name),
            context,
            parameters: key
                .sub_keys
                .get("Parameters")
                .map(Message::encode_to_vec)
                .unwrap_or_default(),
            dependencies,
            start,
            administrator,
            restart,
        };
        let index = self.services.len();
        self.services.push(Service {
            unit,
            active: None,
            launch_at: None,
            failures: 0,
        });
        if start == Start::Automatic {
            request_start(&mut self.services, index, Duration::ZERO);
        }
        Ok(())
    }

    pub fn install(&mut self, payload: &[u8]) -> Result<()> {
        let (manifest, executable) = from_utf8(payload)?
            .split_once('\0')
            .ok_or("expected manifest and executable paths")?;
        let (name, key) = parse(from_utf8(&read(manifest, MAX_MANIFEST)?)?)?;
        let mut definitions = registry()?;
        if definitions.sub_keys.insert(name.clone(), key).is_some() {
            return Err("service or driver already installed".into());
        }
        validate_services(&definitions)?;
        let bytes = read(executable, MAX_IMAGE)?;
        validate_image(&bytes)?;
        self.register(&name, &definitions.sub_keys[&name], Some(&bytes))?;
        log!("init: installed {name}");
        Ok(())
    }
}
