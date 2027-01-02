#![no_std]

extern crate alloc;

mod disk;
mod gpt;
mod volume;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::error::Error;
use disk::Disk;
use fatfs::{FileSystem, FsOptions, Read, Write};
pub use gpt::{BASIC, EFI, Layout, Partition, Scheme};
use gpt::{FAT32_MAX_BYTES, FAT32_MIN_BLOCKS};
use registry_format::storage::Hive;
use registry_format::{
    Key, Message, Registry, RegistrySnapshot, SCHEMA_VERSION, SNAPSHOT_VERSION, encode_frame,
};
use serde::Deserialize;
use toml::{Spanned, from_str};
use user_acl::{AccessEntry, AccessTarget, FileRights, Inheritance, SecurityDescriptor};
use user_api::system::registry_read_key;
use uuid::Uuid;
use volume::{Volume, error};
use windward_accounts::{
    ADMINISTRATORS, DIRECTORIES, Database, SYSTEM_GROUP, SYSTEM_USER, USERS, hive_descriptor,
    profile_descriptor, valid_name,
};

const BOOT_MANIFEST: &str = "EFI/Leeward/boot.toml";
const EFI_LOADER: &str = if cfg!(target_arch = "aarch64") {
    "EFI/BOOT/BOOTAA64.EFI"
} else {
    "EFI/BOOT/BOOTX64.EFI"
};
const INIT: &str = r"C:\system\init.exe";
const INSTALLER: &str = r"C:\system\installer.exe";

#[derive(Deserialize)]
struct Boot {
    system: System,
    userspace: Userspace,
}

#[derive(Deserialize)]
struct System {
    partition: Spanned<String>,
    read_only: Spanned<bool>,
    setup: Spanned<bool>,
}

#[derive(Deserialize)]
struct Userspace {
    initial_process: Spanned<String>,
}

pub struct Drive {
    pub disk: Disk,
    pub layout: Arc<Layout>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    InstallVolume(u32),
    ReformatAndInstall,
}

pub struct Installation {
    index: usize,
    previous: Arc<Layout>,
    layout: Layout,
    system: Partition,
    efi: Partition,
}

struct SourceEntry {
    path: String,
    size: Option<u64>,
}

struct Source {
    partition: Partition,
    entries: Vec<SourceEntry>,
}

pub struct Installer {
    drives: Vec<Drive>,
    source: usize,
    system: Source,
    efi: Source,
    manifest: String,
    boot: Boot,
}

impl Source {
    fn open(disk: &mut Disk, partition: Partition) -> Result<Self, Box<dyn Error>> {
        let mut volume = Volume::new(disk, &partition)?;
        let fs = FileSystem::new(&mut volume, FsOptions::new()).map_err(error)?;
        let mut entries = Vec::new();
        let mut directories = vec![(String::new(), fs.root_dir())];
        while let Some((parent, directory)) = directories.pop() {
            for entry in directory.iter() {
                let entry = entry.map_err(error)?;
                let name = entry.file_name();
                if matches!(name.as_str(), "." | "..") {
                    continue;
                }
                if name.is_empty() || name.contains(['\\', '/', ':']) || name.ends_with([' ', '.'])
                {
                    return Err("Invalid entry on the installation media.".into());
                }
                let path = format!("{parent}{name}");
                if path.len() > 4096 {
                    return Err("Installation path is too long.".into());
                }
                if entry.is_dir() {
                    directories.push((format!("{path}/"), entry.to_dir()));
                }
                entries.push(SourceEntry {
                    path,
                    size: entry.is_file().then(|| entry.len()),
                });
            }
        }
        Ok(Self { partition, entries })
    }

    fn copy_to(
        &self,
        source: &mut Disk,
        target: &mut Disk,
        partition: &Partition,
        manifest: Option<&str>,
        provision: &[(String, Option<Vec<u8>>)],
        mut copied: impl FnMut(&str, u64),
    ) -> Result<(), Box<dyn Error>> {
        let mut input = Volume::new(source, &self.partition)?;
        let mut output = Volume::new(target, partition)?;
        let incoming = FileSystem::new(&mut input, FsOptions::new()).map_err(error)?;
        output.format(if manifest.is_some() {
            *b"WINDWARDESP"
        } else {
            *b"WINDWARD   "
        })?;
        let outgoing = FileSystem::new(&mut output, FsOptions::new()).map_err(error)?;
        {
            let src = incoming.root_dir();
            let dst = outgoing.root_dir();
            let mut buffer = vec![0; 64 * 1024];
            for entry in &self.entries {
                if manifest.is_none()
                    && entry
                        .path
                        .split('/')
                        .next()
                        .is_some_and(|root| root.eq_ignore_ascii_case("$VFS"))
                {
                    continue;
                }
                let Some(mut left) = entry.size else {
                    dst.create_dir(&entry.path).map_err(error)?;
                    continue;
                };
                if manifest.is_some() && entry.path.eq_ignore_ascii_case(BOOT_MANIFEST) {
                    continue;
                }
                copied(&entry.path, 0);
                let mut file = src.open_file(&entry.path).map_err(error)?;
                let mut copy = dst.create_file(&entry.path).map_err(error)?;
                while left != 0 {
                    let count = left.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..count]).map_err(error)?;
                    copy.write_all(&buffer[..count]).map_err(error)?;
                    left -= count as u64;
                    copied(&entry.path, count as u64);
                }
                copy.flush().map_err(error)?;
            }
            if let Some(text) = manifest {
                copied(BOOT_MANIFEST, 0);
                let mut boot = dst.create_file(BOOT_MANIFEST).map_err(error)?;
                boot.write_all(text.as_bytes()).map_err(error)?;
                boot.flush().map_err(error)?;
            } else {
                for (path, contents) in provision {
                    if let Some(data) = contents {
                        copied(path, 0);
                        let mut file = dst.create_file(path).map_err(error)?;
                        file.write_all(data).map_err(error)?;
                        file.flush().map_err(error)?;
                    } else {
                        dst.create_dir(path).map_err(error)?;
                    }
                }
            }
        }
        outgoing.unmount().map_err(error)?;
        output.flush()?;
        Ok(())
    }
}

impl Installer {
    pub fn scan() -> Result<Self, Box<dyn Error>> {
        let mut drives = Vec::new();
        let mut source = None;
        for mut disk in Disk::discover()? {
            if disk.system && source.replace(drives.len()).is_some() {
                return Err("Multiple disks have the boot partition GUID.".into());
            }
            let layout = Arc::new(Layout::read(&mut disk)?);
            drives.push(Drive { disk, layout });
        }
        let source = source.ok_or("Waiting for the installation media.")?;
        let Drive { disk, layout } = &mut drives[source];
        let system = layout
            .partitions
            .iter()
            .find(|p| p.guid == disk.system_guid && p.kind == BASIC)
            .ok_or("Missing installer system partition.")?;
        let system = Source::open(disk, system.clone())?;
        for path in [INIT, INSTALLER, r"C:\$VFS\Metadata"]
            .map(String::from)
            .into_iter()
            .chain([Hive::System, Hive::Settings, Hive::Policy].map(|hive| {
                let [file, _, _] = hive.files();
                file
            }))
        {
            let name = path[3..].replace('\\', "/");
            if !system.entries.iter().any(|entry| {
                entry.path.eq_ignore_ascii_case(&name) && entry.size.is_some_and(|n| n != 0)
            }) {
                return Err(format!("Missing {path} on the installation media.").into());
            }
        }
        let partition = layout
            .partitions
            .iter()
            .find(|p| p.kind == EFI)
            .ok_or("Missing installer EFI partition.")?;
        let efi = Source::open(disk, partition.clone())?;
        if !efi.entries.iter().any(|entry| {
            entry.path.eq_ignore_ascii_case(EFI_LOADER) && entry.size.is_some_and(|n| n != 0)
        }) {
            return Err("Missing EFI loader on the installation media.".into());
        }
        let length = efi
            .entries
            .iter()
            .find(|entry| entry.path.eq_ignore_ascii_case(BOOT_MANIFEST))
            .and_then(|entry| entry.size)
            .filter(|size| (1..=65_536).contains(size))
            .ok_or("Invalid boot manifest.")?;
        let mut bytes = vec![0; length as usize];
        {
            let mut volume = Volume::new(disk, partition)?;
            let fs = FileSystem::new(&mut volume, FsOptions::new()).map_err(error)?;
            fs.root_dir()
                .open_file(BOOT_MANIFEST)
                .map_err(error)?
                .read_exact(&mut bytes)
                .map_err(error)?;
        }
        let manifest = String::from_utf8(bytes)?;
        let boot: Boot = from_str(&manifest)?;
        if Uuid::parse_str(boot.system.partition.get_ref()).map(|guid| guid.to_bytes_le())
            != Ok(disk.system_guid)
            || !*boot.system.read_only.get_ref()
            || !*boot.system.setup.get_ref()
            || !boot
                .userspace
                .initial_process
                .get_ref()
                .eq_ignore_ascii_case(INSTALLER)
        {
            return Err("The EFI manifest does not match the installation media.".into());
        }
        Ok(Self {
            drives,
            source,
            system,
            efi,
            manifest,
            boot,
        })
    }

    pub fn drives(&self) -> &[Drive] {
        &self.drives
    }

    pub fn prepare(&self, path: &str, action: Action) -> Result<Installation, Box<dyn Error>> {
        let index = self
            .drives
            .iter()
            .position(|drive| drive.disk.path.eq_ignore_ascii_case(path))
            .ok_or("Select a physical disk.")?;
        let drive = &self.drives[index];
        let disk = &drive.disk;
        if disk.system || disk.read_only {
            return Err("Cannot install to the source or a read-only disk.".into());
        }
        if action != Action::ReformatAndInstall
            && drive.layout.partitions.iter().any(|p| p.kind == EFI)
        {
            return Err(
                "An EFI partition already exists. Reformat this drive to install Windward.".into(),
            );
        }
        let (layout, system) = match action {
            Action::Install if drive.layout.scheme != Scheme::Blank => {
                return Err("Select a GPT volume or reformat the entire drive.".into());
            }
            Action::Install | Action::ReformatAndInstall => {
                let layout = Layout::new(disk)?;
                let system = layout
                    .partitions
                    .iter()
                    .find(|p| p.kind == BASIC)
                    .ok_or("Missing system partition.")?
                    .clone();
                (layout, system)
            }
            Action::InstallVolume(number) => {
                let mut layout = (*drive.layout).clone();
                let system = layout
                    .partitions
                    .iter()
                    .find(|p| p.number == number && p.kind == BASIC)
                    .ok_or("Select a GPT basic data volume.")?;
                if system.attributes & ((1 << 60) | 1) != 0 {
                    return Err("This volume is read-only or required by the platform.".into());
                }
                layout.add_efi(Some(number))?;
                let system = layout
                    .partitions
                    .iter()
                    .find(|p| p.number == number)
                    .ok_or("Missing target partition.")?
                    .clone();
                (layout, system)
            }
        };
        let efi = layout
            .partitions
            .iter()
            .find(|p| p.kind == EFI)
            .ok_or("Missing EFI partition.")?
            .clone();
        for (source, part) in [(&self.system, &system), (&self.efi, &efi)] {
            let capacity = part.blocks * u64::from(disk.block_size);
            let cluster = capacity.div_ceil(8 << 30).next_power_of_two().min(8) * 4096;
            let used: u64 = source
                .entries
                .iter()
                .map(|file| file.size.unwrap_or(0) + cluster)
                .sum();
            if !(FAT32_MIN_BLOCKS..=u64::from(u32::MAX)).contains(&part.blocks)
                || capacity > FAT32_MAX_BYTES
                || used > capacity - capacity / 32
            {
                return Err("The selected volume cannot hold this FAT32 installation.".into());
            }
        }
        Ok(Installation {
            index,
            previous: Arc::clone(&drive.layout),
            layout,
            system,
            efi,
        })
    }

    pub fn install(
        &mut self,
        plan: Installation,
        accounts: &Database,
        mut progress: impl FnMut(&'static str, u64, &str),
    ) -> Result<(), Box<dyn Error>> {
        let [system, user] = accounts.accounts.as_slice() else {
            return Err("Expected System and one administrator.".into());
        };
        if !system.system
            || system.id != SYSTEM_USER
            || system.groups != [SYSTEM_GROUP]
            || user.system
            || user.groups.contains(&SYSTEM_GROUP)
            || !user.groups.contains(&USERS)
            || !user.administrator()
            || !user.enabled
            || user.id != 1000
            || user.profile != user.name
            || !valid_name(&user.name)
        {
            return Err("Invalid administrator account.".into());
        }
        let defaults = "SETTINGS/DefaultUser";
        let mut data = vec![0; registry_read_key(defaults, &mut [])?];
        let length = registry_read_key(defaults, &mut data)?;
        let template = Key::decode(data.get(..length).ok_or("Invalid user template")?)?;
        let mut registry = Registry {
            schema_version: SCHEMA_VERSION,
            ..Default::default()
        };
        registry
            .root
            .entry("USERS".into())
            .or_default()
            .sub_keys
            .insert(format!("{}", user.id), template);
        let hive = encode_frame(
            SNAPSHOT_VERSION,
            0,
            &RegistrySnapshot {
                registry: Some(registry),
            },
        )?;
        let profile = format!("Users/{}", user.profile);
        let user_hive = Hive::User(user.id);
        let hive_directory = user_hive.directory();
        let hive_path = &hive_directory[3..];
        let mut metadata = Vec::new();
        let read = FileRights::READ | FileRights::TRAVERSE | FileRights::LIST_DIRECTORY;
        let execute = read | FileRights::EXECUTE;
        let modify = FileRights::MODIFY;
        let none = FileRights::empty();
        let traverse = FileRights::TRAVERSE;
        let settings = FileRights::READ | FileRights::WRITE | traverse;
        for (path, administrators, users) in [
            ("", modify, read),
            ("system", modify, execute),
            ("system/assets", modify, read),
            ("system/lib", execute, execute),
            ("system/services", execute, execute),
            ("system/kernel.exe", read, none),
            ("system/init.exe", execute, none),
            ("system/installer.exe", execute, none),
            ("system/mod", read, read),
            ("system/toml", read, read),
            ("system/security", none, none),
            ("system/registry", read, traverse),
            ("system/registry/System", read, none),
            (
                "system/registry/Settings",
                settings,
                FileRights::READ | traverse,
            ),
            (
                "system/registry/Policy",
                settings,
                FileRights::READ | traverse,
            ),
            ("system/registry/Users", read, traverse),
            ("Programs", modify, execute),
            ("Users", read, traverse),
        ]
        .into_iter()
        .chain(
            self.system
                .entries
                .iter()
                .filter(|entry| {
                    entry.path.eq_ignore_ascii_case("applications") && entry.size.is_none()
                })
                .map(|_| ("applications", modify, execute)),
        ) {
            let mut acl = SecurityDescriptor::new(SYSTEM_USER);
            acl.inherit = false;
            acl.allow_group(SYSTEM_GROUP, FileRights::FULL_CONTROL);
            let inheritance =
                if matches!(path, "system/registry/Settings" | "system/registry/Policy") {
                    Inheritance::ThisObject
                } else {
                    Inheritance::FilesAndDirectories
                };
            for (group, allow) in [(ADMINISTRATORS, administrators), (USERS, users)] {
                if !allow.is_empty() {
                    acl.entries.push(AccessEntry {
                        target: AccessTarget::Group(group),
                        allow,
                        deny: none,
                        inheritance,
                    });
                }
            }
            if path == "system" {
                acl.entries.push(AccessEntry {
                    target: AccessTarget::Group(ADMINISTRATORS),
                    allow: none,
                    deny: FileRights::RENAME | FileRights::DELETE,
                    inheritance: Inheritance::ThisObject,
                });
            }
            acl.append_record(path, &mut metadata)
                .ok_or("Invalid installation permissions.")?;
        }
        profile_descriptor(user.id)
            .append_record(&profile, &mut metadata)
            .ok_or("Invalid profile permissions.")?;
        hive_descriptor(user.id)
            .append_record(hive_path, &mut metadata)
            .ok_or("Invalid registry permissions.")?;
        let mut provision = vec![
            ("Programs".into(), None),
            ("Users".into(), None),
            (profile.clone(), None),
            ("system/security".into(), None),
            (
                "system/security/accounts.db".into(),
                Some(encode_frame(1, accounts.generation, accounts)?),
            ),
            (hive_path.into(), None),
            (user_hive.files()[0][3..].into(), Some(hive)),
            ("$VFS".into(), None),
            ("$VFS/Metadata".into(), Some(metadata)),
        ];
        for name in DIRECTORIES {
            provision.push((format!("{profile}/{name}"), None));
        }
        let [source, target] = self
            .drives
            .get_disjoint_mut([self.source, plan.index])
            .map_err(|_| "Invalid installation target.")?;
        if !Arc::ptr_eq(&target.layout, &plan.previous)
            || target.disk.read_only
            || target.disk.system
            || Layout::read(&mut target.disk)? != *target.layout
            || Layout::read(&mut source.disk)? != *source.layout
        {
            return Err("Disk layout changed. Refresh the drive list.".into());
        }
        let mut manifest = self.manifest.clone();
        let partition = format!("'{}'", Uuid::from_bytes_le(plan.system.guid));
        let init = format!("'{INIT}'");
        let mut edits = [
            (self.boot.system.partition.span(), partition.as_str()),
            (self.boot.system.read_only.span(), "false"),
            (self.boot.system.setup.span(), "false"),
            (self.boot.userspace.initial_process.span(), init.as_str()),
        ];
        edits.sort_unstable_by_key(|(span, _)| Reverse(span.start));
        for (span, value) in edits {
            manifest.replace_range(span, value);
        }
        let total: u64 = self
            .system
            .entries
            .iter()
            .chain(&self.efi.entries)
            .filter_map(|entry| entry.size)
            .sum();
        let mut done = 0;
        for (source_files, partition, config, stage) in [
            (&self.system, &plan.system, None, "Copying system files"),
            (
                &self.efi,
                &plan.efi,
                Some(manifest.as_str()),
                "Installing the EFI loader",
            ),
        ] {
            let mut percent = done * 98 / total;
            let formatting = if config.is_some() {
                "Formatting the EFI partition"
            } else {
                "Formatting the system volume"
            };
            progress(formatting, percent, "");
            source_files.copy_to(
                &mut source.disk,
                &mut target.disk,
                partition,
                config,
                &provision,
                |path, bytes| {
                    done += bytes;
                    let next = done * 98 / total;
                    if bytes == 0 || next > percent {
                        percent = next;
                        progress(stage, percent, path);
                    }
                },
            )?;
        }
        progress("Writing the partition table", 98, "");
        plan.layout.write(&mut target.disk)?;
        progress("Checking the partition table", 99, "");
        target.layout = Arc::new(Layout::read(&mut target.disk)?);
        if *target.layout != plan.layout {
            return Err("Could not verify the new partition table.".into());
        }
        progress("Installation complete", 100, "");
        Ok(())
    }
}
