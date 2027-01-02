#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::error::Error;
use object::pe::{IMAGE_FILE_DLL, IMAGE_FILE_EXECUTABLE_IMAGE, IMAGE_SCN_MEM_EXECUTE};
use object::read::pe::PeFile64;
use object::{AddressSize, Architecture, LittleEndian, Object};
use registry_format::value::Value::{Bool, Str, U32, U64};
use registry_format::{IMAGE_CHECKSUM, Key, Message, Value, image_binding, value};
use serde::Deserialize;
use user_api::security::{DeviceInterfaceId, ObjectRights, Privileges};
use user_api::user_types::security::MAX_DEVICE_GRANTS;
use user_api::user_types::syscall::{MAX_REGISTRY_EDITS, MAX_REGISTRY_KEY_BYTES};
use user_std_abi::{
    DIRECTORY_AUTHENTICATION, DIRECTORY_DESKTOP_MANAGER, DIRECTORY_DISPLAY, DIRECTORY_LOGIN,
    DIRECTORY_SESSION_MANAGER, DIRECTORY_SESSIONS,
};

pub const MAX_MANIFEST: usize = 16 * 1024;
pub const MAX_IMAGE: usize = 64 * 1024 * 1024;
pub const MAX_SERVICES: usize = 128;
pub const IMAGE_DIRECTORY: &str = r"C:\system\services\";

pub fn service_binding(name: &str, key: &Key) -> [u8; 32] {
    let mut definition = key.clone();
    definition.values.remove(IMAGE_CHECKSUM);
    image_binding(name, &definition.encode_to_vec())
}

const DIRECTORIES: &[(&str, u32)] = &[
    ("Authentication", DIRECTORY_AUTHENTICATION),
    ("DesktopManager", DIRECTORY_DESKTOP_MANAGER),
    ("Display", DIRECTORY_DISPLAY),
    ("Login", DIRECTORY_LOGIN),
    ("SessionManager", DIRECTORY_SESSION_MANAGER),
    ("Sessions", DIRECTORY_SESSIONS),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    r#type: String,
    name: String,
    user: String,
    image: String,
    start: String,
    restart: Option<String>,
    #[serde(default)]
    administrator: bool,
    #[serde(default)]
    install_services: bool,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    privileges: Vec<String>,
    #[serde(default)]
    directories: Vec<String>,
    #[serde(default)]
    devices: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    parameters: BTreeMap<String, Parameter>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum Parameter {
    Text(String),
    Number(u32),
    Flag(bool),
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.eq_ignore_ascii_case("init")
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

pub fn image_name(key: &Key) -> Result<&str, Box<dyn Error>> {
    let file = key
        .string("ImagePath")
        .and_then(|path| path.strip_prefix(IMAGE_DIRECTORY))
        .ok_or("service image outside system services directory")?;
    let stem = file
        .strip_suffix(".exe")
        .filter(|s| valid_name(s))
        .ok_or("invalid service executable")?;
    let base = stem
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            base.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
    {
        return Err("reserved executable name".into());
    }
    Ok(file)
}

fn set(key: &mut Key, name: impl Into<String>, data: value::Value) {
    key.values.insert(name.into(), Value { value: Some(data) });
}

pub fn set_values(
    key: &mut Key,
    values: BTreeMap<String, Parameter>,
) -> Result<(), Box<dyn Error>> {
    for (name, parameter) in values {
        if matches!(name.as_str(), "" | "." | "..") || name.contains(['/', '\\', '\0']) {
            return Err("invalid registry value name".into());
        }
        let data = match parameter {
            Parameter::Text(s) => Str(s),
            Parameter::Number(n) => U32(n),
            Parameter::Flag(b) => Bool(b),
        };
        set(key, name, data);
    }
    Ok(())
}

pub fn parse(text: &str) -> Result<(String, Key), Box<dyn Error>> {
    if text.len() > MAX_MANIFEST {
        return Err("service manifest too large".into());
    }
    let manifest: Manifest = toml::from_str(text)?;
    if manifest.r#type != "service" || !valid_name(&manifest.name) {
        return Err("invalid service type or name".into());
    }
    if !(1..=32).contains(&manifest.user.len())
        || !manifest
            .user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("invalid service account name".into());
    }
    let system = manifest.user.eq_ignore_ascii_case("System");
    let start = match manifest.start.as_str() {
        "automatic" => 2,
        "demand" => 3,
        "disabled" => 4,
        _ => return Err("invalid service start policy".into()),
    };
    let restart = manifest.restart.as_deref().unwrap_or("never");
    if !matches!(restart, "never" | "on-failure" | "always") {
        return Err("invalid service restart policy".into());
    }
    let mut key = Key::default();
    set(&mut key, "Type", Str("Service".into()));
    set(&mut key, "User", Str(manifest.user));
    set(
        &mut key,
        "ImagePath",
        Str(format!("{IMAGE_DIRECTORY}{}", manifest.image)),
    );
    image_name(&key)?;
    set(&mut key, "Start", U32(start));
    set(&mut key, "Restart", Str(restart.into()));
    if manifest.administrator {
        set(&mut key, "Administrator", Bool(true));
    }
    if manifest.install_services {
        set(&mut key, "InstallServices", Bool(true));
    }
    let mut privileges = Privileges::empty();
    for privilege in manifest.privileges {
        privileges |= match privilege.as_str() {
            "launch" => Privileges::LAUNCH,
            "delegate" => Privileges::DELEGATE,
            "assign-user" => Privileges::ASSIGN_USER,
            _ => return Err(format!("unknown service privilege {privilege}").into()),
        };
    }
    if !privileges.is_empty() {
        set(&mut key, "RequiredPrivileges", U32(privileges.bits()));
    }
    let mut required = manifest.dependencies;
    if !system && !required.iter().any(|name| name == "auth") {
        required.push("auth".into());
    }
    for (index, service) in required.into_iter().enumerate() {
        if !valid_name(&service) || service.eq_ignore_ascii_case(&manifest.name) {
            return Err(format!("invalid service dependency {service}").into());
        }
        let dependencies = key.sub_keys.entry("DependOnService".into()).or_default();
        set(dependencies, index.to_string(), Str(service));
    }
    for (index, name) in manifest.directories.into_iter().enumerate() {
        if !valid_name(&name) {
            return Err(format!("invalid service directory {name}").into());
        }
        let directory = match DIRECTORIES
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&name))
        {
            Some((_, id)) => U32(*id),
            None => Str(name),
        };
        let directories = key.sub_keys.entry("ObjectDirectories".into()).or_default();
        set(directories, index.to_string(), directory);
    }
    if manifest.devices.len() > MAX_DEVICE_GRANTS {
        return Err("too many service device grants".into());
    }
    for (interface, grants) in manifest.devices {
        if DeviceInterfaceId::new(&interface).is_none() || grants.is_empty() {
            return Err(format!("invalid device grant for {interface}").into());
        }
        let mut rights = ObjectRights::empty();
        for grant in grants {
            rights |= match grant.as_str() {
                "observe" => ObjectRights::OBSERVE,
                "submit" => ObjectRights::SUBMIT,
                "consume" => ObjectRights::CONSUME,
                "configure" => ObjectRights::CONFIGURE,
                "acquire-memory" => ObjectRights::ACQUIRE_MEMORY,
                _ => return Err(format!("unknown device right {grant}").into()),
            };
        }
        let devices = key.sub_keys.entry("Devices".into()).or_default();
        set(devices, interface, U64(rights.bits()));
    }
    if !manifest.parameters.is_empty() {
        set_values(
            key.sub_keys.entry("Parameters".into()).or_default(),
            manifest.parameters,
        )?;
    }
    let entries = 2
        + key.values.len()
        + key
            .sub_keys
            .values()
            .map(|child| 1 + child.values.len())
            .sum::<usize>();
    if entries > MAX_REGISTRY_EDITS || key.encoded_len() > MAX_REGISTRY_KEY_BYTES {
        return Err("service registry entry too large".into());
    }
    Ok((manifest.name, key))
}

pub fn validate_services(
    services: &Key,
    require_dependencies: bool,
) -> Result<Vec<&str>, Box<dyn Error>> {
    let mut names = BTreeSet::new();
    let mut images = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut pending = BTreeMap::new();
    for (name, key) in &services.sub_keys {
        if key.string("Type") != Some("Service") {
            names.insert(name.to_ascii_lowercase());
            if let Some(path) = key.string("ImagePath") {
                images.insert(path.replace('/', "\\").to_ascii_lowercase());
            }
        }
    }
    for (name, key) in &services.sub_keys {
        if key.string("Type") != Some("Service") {
            continue;
        }
        if pending.len() >= MAX_SERVICES {
            return Err("too many services".into());
        }
        if !valid_name(name) || !names.insert(name.to_ascii_lowercase()) {
            return Err(format!("invalid or duplicate service name {name}").into());
        }
        let file = image_name(key)?;
        if !images.insert(format!("{IMAGE_DIRECTORY}{file}").to_ascii_lowercase()) {
            return Err(format!("duplicate service image {file}").into());
        }
        let start = key
            .number("Start")
            .filter(|n| (2..=4).contains(n))
            .ok_or("invalid service Start")?;
        let mut dependencies = BTreeSet::new();
        if let Some(required) = key.sub_keys.get("DependOnService") {
            for value in required.values.values() {
                let Some(Str(dependency)) = &value.value else {
                    return Err("invalid service dependency".into());
                };
                if !valid_name(dependency) {
                    return Err(format!("invalid dependency for {name}").into());
                }
                if require_dependencies {
                    let target = services
                        .sub_keys
                        .get(dependency)
                        .filter(|k| k.string("Type") == Some("Service"))
                        .ok_or_else(|| format!("{name} requires unknown service {dependency}"))?;
                    if start != 4 && target.number("Start") == Some(4) {
                        return Err(format!("{name} requires disabled service {dependency}").into());
                    }
                }
                if !dependencies.insert(dependency.as_str()) {
                    return Err(format!("duplicate dependency {dependency} for {name}").into());
                }
            }
        }
        if let Some(grants) = key.sub_keys.get("ObjectDirectories") {
            for grant in grants.values.values() {
                let directory = match &grant.value {
                    Some(U32(id)) => DIRECTORIES
                        .iter()
                        .find(|(_, n)| n == id)
                        .map(|(name, _)| *name)
                        .ok_or("invalid service directory ID")?,
                    Some(Str(name)) if valid_name(name) => name.as_str(),
                    _ => return Err("invalid service directory".into()),
                };
                if !directories.insert(directory.to_ascii_lowercase()) {
                    return Err(format!("duplicate object directory {directory}").into());
                }
            }
        }
        pending.insert(name.as_str(), dependencies);
    }
    let mut order = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let (&name, _) = pending
            .iter()
            .find(|(_, deps)| deps.iter().all(|dep| !pending.contains_key(dep)))
            .ok_or("cyclic service dependencies")?;
        pending.remove(name);
        order.push(name);
    }
    Ok(order)
}

pub fn validate_image(image: &[u8]) -> Result<Architecture, Box<dyn Error>> {
    if image.len() > MAX_IMAGE {
        return Err("service executable too large".into());
    }
    let pe = PeFile64::parse(image)?;
    let headers = pe.nt_headers();
    let flags = headers.file_header.characteristics.get(LittleEndian);
    if pe.architecture().address_size() != Some(AddressSize::U64)
        || flags & (IMAGE_FILE_EXECUTABLE_IMAGE | IMAGE_FILE_DLL) != IMAGE_FILE_EXECUTABLE_IMAGE
    {
        return Err("expected a 64-bit PE executable".into());
    }
    let entry = headers
        .optional_header
        .address_of_entry_point
        .get(LittleEndian);
    let size = headers.optional_header.size_of_image.get(LittleEndian);
    let mut executable = false;
    for section in pe.section_table().iter() {
        let (start, length) = section.pe_address_range();
        let offset = section.pointer_to_raw_data.get(LittleEndian);
        let raw = section.size_of_raw_data.get(LittleEndian);
        if offset
            .checked_add(raw)
            .is_none_or(|end| end as usize > image.len())
            || start
                .checked_add(length.max(raw))
                .is_none_or(|end| end > size)
        {
            return Err("invalid PE section bounds".into());
        }
        executable |= section.characteristics.get(LittleEndian) & IMAGE_SCN_MEM_EXECUTE != 0
            && section.pe_file_range_at(entry).is_some();
    }
    if entry == 0 || !executable {
        return Err("invalid service entry point".into());
    }
    Ok(pe.architecture())
}
