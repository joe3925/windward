mod image;
mod installer;

use object::Architecture;
use registry_format::{
    Key, Registry, RegistrySnapshot, SERVICES_ROOT, SNAPSHOT_VERSION, SNAPSHOTS, WAL_PATH,
    encode_frame, recover,
};
use std::collections::BTreeSet;
use std::env::args_os;
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{File, create_dir_all, read, read_dir, remove_file, rename};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use user_api::user_types::device::display::MONITOR_INTERFACE;
use windward_util::{
    MAX_IMAGE, MAX_MANIFEST, image_name, parse, set_values, validate_image, validate_services,
};

fn read_optional(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    match read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("cannot read {} ({error})", path.display()).into()),
    }
}

fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| format!("cannot read {} ({error})", path.display()))?;
    if bytes.len() > limit {
        return Err(format!("{} exceeds {limit} bytes", path.display()).into());
    }
    Ok(bytes)
}

struct Service {
    name: String,
    key: Key,
    executable: Option<PathBuf>,
}

impl Service {
    fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let bytes = read_limited(path, MAX_MANIFEST)?;
        let (name, key) = parse(from_utf8(&bytes)?)
            .map_err(|error| format!("invalid manifest {} ({error})", path.display()))?;
        Ok(Self {
            name,
            key,
            executable: None,
        })
    }
}

#[derive(PartialEq)]
enum Mode {
    Install,
    Register,
    Seed(Architecture),
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = args_os().skip(1).collect();
    let mut packages = Vec::new();
    let (root, mode) = match args.as_slice() {
        [cmd, rest @ ..] if cmd == "installer" => return installer::run(rest),
        [cmd, root, manifest, exe] if cmd == "install-service" => {
            let mut service = Service::load(Path::new(manifest))?;
            service.executable = Some(PathBuf::from(exe));
            packages.push(service);
            (root, Mode::Install)
        }
        [cmd, root, rest @ ..] if cmd == "register-services" && rest.len() <= 1 => {
            let builtins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../services");
            for entry in read_dir(builtins)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    let mut filename = entry.file_name();
                    filename.push(".toml");
                    let path = entry.path().join(filename);
                    if path.try_exists()? || entry.path().join("Cargo.toml").try_exists()? {
                        let mut service = Service::load(&path)?;
                        if let Some(dir) = rest.first() {
                            service.executable = Some(Path::new(dir).join(image_name(&service.key)?));
                        }
                        packages.push(service);
                    }
                }
            }
            if packages.is_empty() {
                return Err("no built-in service manifests found".into());
            }
            packages.sort_by(|a, b| a.name.cmp(&b.name));
            (root, Mode::Register)
        }
        _ => return Err("usage: cargo xtask installer [--help]\n       cargo xtask register-services <offline-system-root> [exe-directory]\n       cargo xtask install-service <offline-system-root> <manifest.toml> <executable.exe>".into()),
    };
    apply_services(Path::new(root), packages, mode, Vec::new())
}

fn registry_key<'a>(registry: &'a mut Registry, path: &str) -> Result<&'a mut Key, Box<dyn Error>> {
    let mut parts = path.split(['/', '\\']);
    if path.len() > 4096
        || parts.clone().count() > 32
        || parts
            .clone()
            .any(|part| matches!(part, "" | "." | "..") || part.contains('\0'))
    {
        return Err(format!("invalid registry path {path}").into());
    }
    let mut key = registry
        .root
        .entry(parts.next().unwrap().into())
        .or_default();
    for part in parts {
        key = key.sub_keys.entry(part.into()).or_default();
    }
    Ok(key)
}

fn apply_services(
    root: &Path,
    packages: Vec<Service>,
    mode: Mode,
    registry: Vec<installer::RegistryEntry>,
) -> Result<(), Box<dyn Error>> {
    let system = if root.join("System").is_dir() {
        root.join("System")
    } else {
        root.join("system")
    };
    let path = |guest: &str| {
        system.join(
            guest
                .strip_prefix("C:/system/")
                .expect("invalid registry path"),
        )
    };
    let snapshots = SNAPSHOTS.map(path);
    let first = read_optional(&snapshots[0])?;
    let second = read_optional(&snapshots[1])?;
    let wal = read_optional(&path(WAL_PATH))?;
    let mut recovered = recover([&first, &second], &wal)
        .map_err(|error| format!("cannot recover registry under {} ({error})", root.display()))?;
    let mut updated = Vec::new();
    for entry in registry {
        set_values(
            registry_key(&mut recovered.registry, &entry.path)?,
            entry.values,
        )?;
        updated.push(entry.path);
    }
    let services = registry_key(&mut recovered.registry, SERVICES_ROOT)?;

    let mut copies = Vec::new();
    let mut seen = BTreeSet::new();
    for Service {
        name,
        key,
        executable,
    } in packages
    {
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("duplicate service manifest for {name}").into());
        }
        if let Some(exe) = executable {
            copies.push((exe, image_name(&key)?.to_owned()));
        }
        let Some(service) = services.sub_keys.get_mut(&name) else {
            services.sub_keys.insert(name.clone(), key);
            updated.push(name);
            continue;
        };
        if mode != Mode::Register
            || service.string("Type") != Some("Service")
            || service.string("ImagePath") != key.string("ImagePath")
        {
            return Err(format!("{SERVICES_ROOT}/{name} is already in use").into());
        }
        let original = service.clone();
        service.sub_keys.remove("Peers");
        if let Some(devices) = service.sub_keys.get_mut("Devices")
            && let Some(rights) = devices.values.remove("1")
        {
            if devices
                .values
                .get(MONITOR_INTERFACE)
                .is_some_and(|current| current != &rights)
            {
                return Err(format!("conflicting monitor grants for {name}").into());
            }
            devices.values.insert(MONITOR_INTERFACE.into(), rights);
        }
        for (section, defaults) in key.sub_keys {
            if !matches!(
                section.as_str(),
                "DependOnService" | "ObjectDirectories" | "Parameters"
            ) {
                continue;
            }
            let current = service.sub_keys.entry(section.clone()).or_default();
            for (mut id, value) in defaults.values {
                if section != "Parameters" {
                    if current.values.values().any(|v| v == &value) {
                        continue;
                    }
                    let mut index = current.values.len();
                    while current.values.contains_key(&id) {
                        id = index.to_string();
                        index += 1;
                    }
                }
                current.values.entry(id).or_insert(value);
            }
        }
        if service != &original {
            updated.push(name);
        }
    }
    validate_services(services, true)?;

    let target = if matches!(mode, Mode::Seed(_)) {
        &snapshots[recovered.slot]
    } else {
        &snapshots[1 - recovered.slot]
    };
    let mut created = Vec::new();
    let mut write = |path: &Path, bytes: &[u8]| -> Result<(), Box<dyn Error>> {
        let mut file = File::create_new(path)
            .map_err(|error| format!("cannot create {} ({error})", path.display()))?;
        created.push(path.to_owned());
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("cannot write {} ({error})", path.display()))?;
        Ok(())
    };
    let result = (|| -> Result<(), Box<dyn Error>> {
        let destination = if system.join("Services").is_dir() && !system.join("services").is_dir() {
            system.join("Services")
        } else {
            system.join("services")
        };
        for (source, filename) in copies {
            let bytes = read_limited(&source, MAX_IMAGE)?;
            let machine = validate_image(&bytes)
                .map_err(|error| format!("invalid executable {} ({error})", source.display()))?;
            if let Mode::Seed(expected) = mode
                && machine != expected
            {
                return Err(format!(
                    "{} targets {machine:?}, expected {expected:?}",
                    source.display()
                )
                .into());
            }
            create_dir_all(&destination)?;
            let exe = destination.join(&filename);
            if mode == Mode::Register
                && exe.try_exists()?
                && read_limited(&exe, MAX_IMAGE)? == bytes
            {
                continue;
            }
            for entry in read_dir(&destination)? {
                if entry?
                    .file_name()
                    .eq_ignore_ascii_case(OsStr::new(&filename))
                {
                    return Err(format!("{} is already in use", exe.display()).into());
                }
            }
            write(&exe, &bytes)?;
        }
        if !updated.is_empty() {
            let sequence = recovered
                .replay
                .sequence
                .checked_add(1)
                .ok_or("registry sequence exhausted")?;
            let snapshot = RegistrySnapshot {
                registry: Some(recovered.registry),
            };
            let bytes = encode_frame(SNAPSHOT_VERSION, sequence, &snapshot)
                .map_err(|error| format!("cannot encode registry snapshot ({error})"))?;
            let pending = target.with_extension("pb.new");
            write(&pending, &bytes)?;
            rename(&pending, target)
                .map_err(|error| format!("cannot publish {} ({error})", target.display()))?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        for path in created {
            if let Err(reason) = remove_file(&path) {
                eprintln!("cannot remove {} ({reason})", path.display());
            }
        }
        return Err(error);
    }
    if updated.is_empty() {
        println!("All Windward services are already registered.");
    } else {
        println!("Updated {} in {}.", updated.join(", "), target.display());
    }
    Ok(())
}
