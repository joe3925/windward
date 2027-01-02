use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::str::from_utf8;
use object::LittleEndian;
use object::pe::{
    IMAGE_FILE_DLL, IMAGE_FILE_EXECUTABLE_IMAGE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
};
use object::read::pe::PeFile64;
use registry_format::{image_binding, image_checksum};
use serde::Deserialize;
use toml::from_str;
use user_api::system::driver_validate;
use user_api::user_types::security::{MAX_IMAGE_BYTES, MAX_IMAGE_LIBRARIES};
use user_api::user_types::syscall::MAX_DRIVER_MANIFEST_BYTES;
use user_std::Error;
use user_std::filesystem::{File, OpenFlags, list_dir};
use user_std::service::Result;
use windward_util::{MAX_MANIFEST, validate_image};

#[derive(Deserialize)]
struct Manifest {
    format: u32,
    application: Option<Application>,
}

#[derive(Deserialize)]
struct Application {
    executable: Option<String>,
}

pub(super) enum Target {
    File(String),
    Snapshot(Image),
    Driver { path: String, package: Vec<u8> },
}

impl Target {
    pub fn path(&self) -> &str {
        match self {
            Self::File(path) | Self::Driver { path, .. } => path,
            Self::Snapshot(image) => &image.path,
        }
    }
}

pub(super) struct Image {
    pub path: String,
    pub executable: Vec<u8>,
    pub libraries: Vec<(String, Vec<u8>)>,
}

fn valid_name(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
}

fn read(path: &str, limit: usize, cancelled: Option<&dyn Fn() -> bool>) -> Result<Vec<u8>> {
    if path.len() > 4096 {
        return Err("image path too long".into());
    }
    let (mut file, size) = File::open_with_size(path, OpenFlags::Open | OpenFlags::ReadOnly)?;
    let size = usize::try_from(size)?;
    if size == 0 || size > limit {
        return Err("invalid image file size".into());
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.resize(size, 0);
    for chunk in bytes.chunks_mut(256 * 1024) {
        let mut offset = 0;
        while offset < chunk.len() {
            if cancelled.is_some_and(|cancel| cancel()) {
                return Err(Error::SessionClosing.into());
            }
            let count = file.read(&mut chunk[offset..])?;
            if count == 0 {
                return Err("incomplete image file".into());
            }
            offset += count;
        }
    }
    Ok(bytes)
}

pub(super) enum Launch<'a> {
    Normal,
    Elevated {
        cancelled: &'a dyn Fn() -> bool,
    },
    Driver {
        manifest: &'a str,
        cancelled: &'a dyn Fn() -> bool,
    },
}

pub(super) fn resolve(mut image: String, launch: Launch<'_>) -> Result<Target> {
    if !matches!(image.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
        || image.len() > 4096
        || !image[3..].split('\\').all(valid_name)
    {
        return Err(Error::InvalidArgument.into());
    }
    let relative = image[3..].to_ascii_lowercase();
    let cancelled = match launch {
        Launch::Normal => None,
        Launch::Elevated { cancelled } => Some(cancelled),
        Launch::Driver {
            manifest,
            cancelled,
        } => {
            if !relative.ends_with(".dll")
                || !manifest.to_ascii_lowercase().ends_with(".toml")
                || !manifest
                    .get(3..)
                    .is_some_and(|s| s.split('\\').all(valid_name))
            {
                return Err(Error::InvalidArgument.into());
            }
            let config = read(manifest, MAX_DRIVER_MANIFEST_BYTES, Some(cancelled))?;
            let dll = read(&image, MAX_IMAGE_BYTES, Some(cancelled))?;
            if cancelled() {
                return Err(Error::SessionClosing.into());
            }
            driver_validate(&config, &dll)?;
            let mut package =
                image_checksum(&image_binding("DriverApproval", &config), &dll).to_vec();
            package.extend_from_slice(manifest.as_bytes());
            package.push(0);
            package.extend_from_slice(image.as_bytes());
            return Ok(Target::Driver {
                path: image,
                package,
            });
        }
    };
    if relative.starts_with("system\\services\\") || relative == "system\\init.exe" {
        return Err(Error::SessionAccessDenied.into());
    }
    if relative.ends_with(".app") {
        let mut names = vec![0; 64 * 1024];
        let entry =
            if list_dir(&image, &mut names)?.any(|s| s.eq_ignore_ascii_case("manifest.toml")) {
                let bytes = read(&format!("{image}\\manifest.toml"), MAX_MANIFEST, cancelled)?;
                let manifest: Manifest = from_str(from_utf8(&bytes)?)?;
                if manifest.format != 1 {
                    return Err("unsupported application format".into());
                }
                manifest.application.and_then(|app| app.executable)
            } else {
                None
            };
        if let Some(entry) = entry {
            let mut parts = entry.split(['/', '\\']);
            if !parts.next().is_some_and(|s| s.eq_ignore_ascii_case("bin")) {
                return Err("package executable outside bin".into());
            }
            image.push_str("\\bin");
            for name in parts {
                if !valid_name(name) {
                    return Err("invalid package entry point".into());
                }
                image.push('\\');
                image.push_str(name);
            }
        } else {
            image.push_str("\\bin");
            let mut executables =
                list_dir(&image, &mut names)?.filter(|s| s.to_ascii_lowercase().ends_with(".exe"));
            let name = executables.next().ok_or("missing package executable")?;
            if executables.next().is_some() || !valid_name(name) {
                return Err("package needs an explicit entry point".into());
            }
            image.push('\\');
            image.push_str(name);
        }
    }
    let name = image.rsplit('\\').next().unwrap_or_default();
    if image.len() > 4096 || name.len() <= 4 || !name.to_ascii_lowercase().ends_with(".exe") {
        return Err(Error::InvalidArgument.into());
    }
    if cancelled.is_none()
        || image
            .get(..10)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("C:\\system\\"))
    {
        return Ok(Target::File(image));
    }
    let path = image;
    let (directory, _) = path.rsplit_once('\\').ok_or(Error::InvalidArgument)?;
    let executable = read(&path, MAX_IMAGE_BYTES, cancelled)?;
    validate_image(&executable)?;
    let mut remaining = MAX_IMAGE_BYTES - executable.len();
    let mut imports = Vec::new();
    let mut libraries: Vec<(String, Vec<u8>)> = Vec::new();
    let machine = if cfg!(target_arch = "aarch64") {
        IMAGE_FILE_MACHINE_ARM64
    } else {
        IMAGE_FILE_MACHINE_AMD64
    };
    loop {
        let bytes = libraries.last().map_or(&executable, |(_, bytes)| bytes);
        let pe = PeFile64::parse(bytes.as_slice())?;
        let header = &pe.nt_headers().file_header;
        let flags = header.characteristics.get(LittleEndian);
        let expected_dll = if libraries.is_empty() {
            0
        } else {
            IMAGE_FILE_DLL
        };
        if header.machine.get(LittleEndian) != machine
            || flags & IMAGE_FILE_EXECUTABLE_IMAGE == 0
            || flags & IMAGE_FILE_DLL != expected_dll
        {
            return Err("invalid PE machine or image type".into());
        }
        if let Some(table) = pe.import_table()? {
            let mut descriptors = table.descriptors()?;
            while let Some(descriptor) = descriptors.next()? {
                let name = from_utf8(table.name(descriptor.name.get(LittleEndian))?)?;
                if !valid_name(name) {
                    return Err("invalid DLL name".into());
                }
                let name = name.to_ascii_lowercase();
                if matches!(name.as_str(), "user_std.dll" | "user_std") || imports.contains(&name) {
                    continue;
                }
                if name.len() <= 4
                    || !name.ends_with(".dll")
                    || imports.len() >= MAX_IMAGE_LIBRARIES
                {
                    return Err("invalid DLL dependency".into());
                }
                imports.push(name);
            }
        }
        let Some(name) = imports.get(libraries.len()) else {
            break;
        };
        let bytes = read(&format!("{directory}\\{name}"), remaining, cancelled)?;
        remaining -= bytes.len();
        libraries.push((name.clone(), bytes));
    }
    Ok(Target::Snapshot(Image {
        path,
        executable,
        libraries,
    }))
}
