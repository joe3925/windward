use crate::{Mode, Service, apply_services, image};
use object::Architecture;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env::{consts::ARCH, var_os};
use std::error::Error;
use std::ffi::OsString;
use std::fs::{copy, create_dir_all, read_dir, read_to_string, write};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir_in;
use toml::from_str;
use user_acl::{FileRights, SecurityDescriptor};
use windward_protocol::session::{SYSTEM_GROUP, SYSTEM_USER};
use windward_util::{Parameter, image_name};

const USAGE: &str = "cargo xtask installer [--arch x86_64|aarch64] [--manifest FILE] [--output FILE.img|FILE.vhdx] [--debug] [--offline]";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installation {
    #[serde(default)]
    registry: Vec<RegistryEntry>,
    services: Vec<ServiceSource>,
    apps: Vec<PathBuf>,
    boot_drivers: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RegistryEntry {
    pub path: String,
    pub values: BTreeMap<String, Parameter>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceSource {
    manifest: PathBuf,
    package: Option<String>,
    executable: Option<PathBuf>,
}

pub fn run(args: &[OsString]) -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let mut args = args.iter();
    let mut arch = ARCH;
    let mut manifest = root.join("installation.toml");
    let mut output = None;
    let mut release = true;
    let mut offline = false;
    while let Some(option) = args.next() {
        match option.to_str() {
            Some("--arch") => arch = args.next().and_then(|v| v.to_str()).ok_or(USAGE)?,
            Some("--manifest") => manifest = PathBuf::from(args.next().ok_or(USAGE)?),
            Some("--output") => output = Some(PathBuf::from(args.next().ok_or(USAGE)?)),
            Some("--debug") => release = false,
            Some("--release") => release = true,
            Some("--offline") => offline = true,
            Some("--help" | "-h") => {
                println!(
                    "{USAGE}\nDefaults to installation.toml and target/windward-installer-<arch>.img in the Windward workspace."
                );
                return Ok(());
            }
            _ => return Err(USAGE.into()),
        }
    }
    let (arch, machine) = match arch {
        "x86_64" => ("x86_64", Architecture::X86_64),
        "aarch64" | "arm64" => ("aarch64", Architecture::Aarch64),
        _ => return Err(format!("unsupported architecture {arch}").into()),
    };
    let target = root.join("target");
    let output = output.unwrap_or_else(|| target.join(format!("windward-installer-{arch}.img")));
    let platform = root.join(format!("platforms/{arch}-uefi.toml"));
    let text = read_to_string(&manifest)
        .map_err(|error| format!("cannot read {} ({error})", manifest.display()))?;
    let installation: Installation = from_str(&text).map_err(|error| {
        format!(
            "invalid installation manifest {} ({error})",
            manifest.display()
        )
    })?;
    let base = manifest
        .parent()
        .ok_or("missing installation manifest directory")?;
    let mut services = Vec::new();
    let triple = format!("{arch}-pc-windows-msvc");
    let bin = target
        .join(&triple)
        .join(if release { "release" } else { "debug" });
    let mut userspace = Command::new(env!("CARGO"));
    userspace
        .current_dir(root)
        .args([
            "leeward-build",
            "--locked",
            "--target",
            &triple,
            "--target-dir",
        ])
        .arg(&target)
        .args([
            "-p",
            "windward_user_std",
            "--lib",
            "-p",
            "init",
            "--bin",
            "init",
            "-p",
            "installer",
            "--bin",
            "installer",
            "-p",
            "windowmgr",
            "--bin",
            "windowmgr",
        ]);
    if let Some(llvm) = var_os("WINDWARD_LLVM_BIN")
        && var_os("CLANG").is_none()
    {
        userspace.env("CLANG", PathBuf::from(llvm).join("clang"));
    }
    for entry in installation.services {
        let mut service = Service::load(&base.join(entry.manifest))?;
        let executable = match (entry.package, entry.executable) {
            (Some(package), None) => {
                let filename = image_name(&service.key)?;
                let name = filename
                    .strip_suffix(".exe")
                    .ok_or("invalid service filename")?;
                userspace.args(["-p", &package, "--bin", name]);
                bin.join(filename)
            }
            (None, Some(exe)) => base.join(exe),
            _ => return Err(format!("{} needs either package or executable", service.name).into()),
        };
        service.executable = Some(executable);
        services.push(service);
    }
    let mut apps = Vec::new();
    for app in installation.apps {
        let directory = base.join(app);
        if !directory.is_dir()
            || !directory
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return Err(format!(
                "expected a prebuilt .app directory at {}",
                directory.display()
            )
            .into());
        }
        apps.push(directory);
    }
    create_dir_all(&target)?;
    let staging = tempdir_in(&target)?;
    let stage = staging.path();
    let mut kernel = Command::new(env!("CARGO"));
    kernel
        .current_dir(root.join("../rustOS"))
        .env_remove("LEEWARD_DISK")
        .env_remove("LEEWARD_DISK_FORMAT")
        .env("INIT_PROCESS", r"C:\system\installer.exe")
        .args(["xtask", "build", "--platform"])
        .arg(platform)
        .arg("--staging-dir")
        .arg(stage);
    if let Some(drivers) = installation.boot_drivers {
        kernel.arg("--boot-drivers").arg(drivers.join(","));
    }
    for (name, mut command) in [("Leeward", kernel), ("Windward", userspace)] {
        if release {
            command.arg("--release");
        }
        if offline {
            command.env("CARGO_NET_OFFLINE", "true").arg("--offline");
        }
        let status = command.status()?;
        if !status.success() {
            return Err(format!("{name} build failed with {status}").into());
        }
    }
    let system = stage.join("system");
    let assets = system.join("assets");
    create_dir_all(&assets)?;
    for entry in read_dir(root.join("system/assets"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            copy(entry.path(), assets.join(entry.file_name()))?;
        }
    }
    for binary in ["installer.exe", "init.exe", "windowmgr.exe"] {
        copy(bin.join(binary), system.join(binary))?;
    }
    create_dir_all(system.join("lib"))?;
    copy(bin.join("user_std.dll"), system.join("lib/user_std.dll"))?;
    apply_services(stage, services, Mode::Seed(machine), installation.registry)?;
    let mut system = SecurityDescriptor::new(SYSTEM_USER);
    system.inherit = false;
    system.allow_group(SYSTEM_GROUP, FileRights::FULL_CONTROL);
    let mut metadata = Vec::new();
    system
        .append_record("", &mut metadata)
        .ok_or("invalid installer root permissions")?;
    create_dir_all(stage.join("$VFS"))?;
    write(stage.join("$VFS/Metadata"), metadata)?;
    image::write(stage, &output, &apps)?;
    println!("Created Windward {arch} installer at {}", output.display());
    Ok(())
}
