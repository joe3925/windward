use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions, format_volume};
use fscommon::StreamSlice;
use gpt::GptConfig;
use gpt::disk::LogicalBlockSize;
use gpt::mbr::ProtectiveMBR;
use gpt::partition_types::{BASIC, EFI};
use std::env::{consts::EXE_SUFFIX, split_paths, var_os};
use std::error::Error;
use std::fs::{File, Metadata, create_dir_all, read_dir, read_to_string, symlink_metadata};
use std::io::{ErrorKind, Seek, Write, copy};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::path::{Path, PathBuf, absolute};
use std::process::Command;
use tempfile::NamedTempFile;
use toml::{Table, Value, from_str, to_string};

const MIB: u64 = 1024 * 1024;
const MAX_DISK: u64 = (u32::MAX as u64 + 1) * 512;
const EFI_SIZE: u64 = 64 * MIB;
const BOOT_MANIFEST: &str = "EFI/Leeward/boot.toml";

struct Entry {
    path: String,
    file: Option<(PathBuf, u64)>,
}

fn check_name(path: &Path) -> Result<&str, Box<dyn Error>> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid image entry name {}", path.display()))?;
    let base = name
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    if name.len() > 255
        || name.ends_with(['.', ' '])
        || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
        || matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    {
        return Err(format!("invalid FAT file name {}", path.display()).into());
    }
    Ok(name)
}

fn check_type(path: &Path, metadata: &Metadata) -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    if metadata.file_attributes() & 0x400 != 0 {
        return Err(format!("unsupported reparse point {}", path.display()).into());
    }
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(format!("expected a regular file or directory at {}", path.display()).into());
    }
    Ok(())
}

fn collect(source: &Path, path: &str, entries: &mut Vec<Entry>) -> Result<(), Box<dyn Error>> {
    let metadata = symlink_metadata(source)?;
    check_type(source, &metadata)?;
    let mut prefix = String::new();
    if !path.is_empty() {
        if metadata.is_file() && metadata.len() > u64::from(u32::MAX) {
            return Err(format!("{path} exceeds the FAT32 file size limit").into());
        }
        entries.push(Entry {
            path: path.into(),
            file: metadata
                .is_file()
                .then(|| (source.to_owned(), metadata.len())),
        });
        if metadata.is_file() {
            return Ok(());
        }
        prefix = format!("{path}/");
    }
    let mut children = read_dir(source)?.collect::<Result<Vec<_>, _>>()?;
    children.sort_by_key(|child| child.file_name());
    for child in children {
        let child = child.path();
        let name = check_name(&child)?;
        collect(&child, &format!("{prefix}{name}"), entries)?;
    }
    Ok(())
}

pub fn write(staging: &Path, output: &Path, apps: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let output = absolute(output)?;
    #[cfg(windows)]
    if matches!(output.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)))
    {
        return Err("the installer output must be a file".into());
    }
    check_name(&output)?;
    let vhdx = match output.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("img") => false,
        Some(ext) if ext.eq_ignore_ascii_case("vhdx") => true,
        _ => return Err("the installer output must end in .img or .vhdx".into()),
    };
    match symlink_metadata(&output) {
        Ok(metadata) if metadata.is_file() => check_type(&output, &metadata)?,
        Ok(_) => return Err(format!("cannot replace {}", output.display()).into()),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut entries = Vec::new();
    collect(staging, "", &mut entries)?;
    if !apps.is_empty()
        && !entries
            .iter()
            .any(|entry| entry.path.eq_ignore_ascii_case("Applications"))
    {
        entries.push(Entry {
            path: "Applications".into(),
            file: None,
        });
    }
    for app in apps {
        let name = check_name(app)?;
        if !app.is_dir() {
            return Err(format!("expected an application directory at {}", app.display()).into());
        }
        collect(app, &format!("Applications/{name}"), &mut entries)?;
    }
    let (efi_files, system_files): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|entry| entry.path == "EFI" || entry.path.starts_with("EFI/"));
    let mut config: Table = from_str(&read_to_string(staging.join(BOOT_MANIFEST))?)?;
    let mut cluster = 512;
    let volume_size = loop {
        let mut bytes = 16 * MIB + cluster;
        for entry in &system_files {
            let name = entry.path.rsplit('/').next().unwrap();
            bytes += 32 * (1 + name.encode_utf16().count().div_ceil(13) as u64);
            bytes += match &entry.file {
                Some((_, size)) => size.next_multiple_of(cluster),
                None => cluster + 64,
            };
            if bytes > MAX_DISK {
                return Err("installer disk exceeds 2 TiB".into());
            }
        }
        let clusters = bytes.div_ceil(cluster);
        if clusters <= 1 << 20 || cluster == 32768 {
            let fat_bytes = (4 * (clusters + 2)).next_multiple_of(512);
            let volume = 32 * 512 + 2 * fat_bytes + bytes;
            break volume.next_multiple_of(MIB).max(256 * MIB);
        }
        cluster *= 2;
    };
    let disk_size = EFI_SIZE + volume_size + 4 * MIB;
    if disk_size > MAX_DISK {
        return Err("installer disk exceeds 2 TiB".into());
    }
    let parent = output.parent().ok_or("missing image directory")?;
    create_dir_all(parent)?;
    let mut image = NamedTempFile::new_in(parent)?;
    let disk = image.as_file_mut();
    disk.set_len(disk_size)?;
    ProtectiveMBR::with_lb_size((disk_size / 512 - 1) as u32).overwrite_lba0(disk)?;
    let block = LogicalBlockSize::Lb512;
    let mut table = GptConfig::new()
        .writable(true)
        .initialized(false)
        .logical_block_size(block)
        .create_from_device(Box::new(&mut *disk), None)?;
    table.update_partitions(Default::default())?;
    let efi = table.add_partition("EFI", EFI_SIZE, EFI, 0, Some(2048))?;
    let system = table.add_partition("Windward", volume_size, BASIC, 0, Some(2048))?;
    let efi_start = table.partitions()[&efi].bytes_start(block)?;
    let os = &table.partitions()[&system];
    let system_start = os.bytes_start(block)?;
    let settings = config
        .get_mut("system")
        .and_then(Value::as_table_mut)
        .ok_or("missing boot system settings")?;
    settings.insert("partition".into(), Value::String(os.part_guid.to_string()));
    settings.insert("read_only".into(), Value::Boolean(true));
    settings.insert("setup".into(), Value::Boolean(true));
    let boot = to_string(&config)?;
    table.write()?;

    for (start, size, cluster_size, label, files) in [
        (efi_start, EFI_SIZE, 512, *b"WINDWARDESP", efi_files),
        (
            system_start,
            volume_size,
            cluster as u32,
            *b"WINDWARD   ",
            system_files,
        ),
    ] {
        let mut partition = StreamSlice::new(&mut *disk, start, start + size)?;
        let options = FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .bytes_per_cluster(cluster_size)
            .volume_label(label);
        format_volume(&mut partition, options)?;
        partition.rewind()?;
        let fs = FileSystem::new(partition, FsOptions::new())?;
        let root = fs.root_dir();
        for Entry { path, file } in files {
            if let Some((source, size)) = file {
                if root.open_file(&path).is_ok() {
                    return Err(format!("duplicate FAT file {path}").into());
                }
                let mut destination = root.create_file(&path)?;
                if path == BOOT_MANIFEST {
                    destination.write_all(boot.as_bytes())?;
                } else if copy(&mut File::open(source)?, &mut destination)? != size {
                    return Err(format!("{path} changed during image creation").into());
                }
                destination.flush()?;
            } else {
                if root.open_dir(&path).is_ok() {
                    return Err(format!("duplicate FAT directory {path}").into());
                }
                root.create_dir(&path)?;
            }
        }
        drop(root);
        fs.unmount()?;
    }
    disk.sync_all()?;
    let raw = image.into_temp_path();
    if vhdx {
        let tool = var_os("QEMU_IMG")
            .map(PathBuf::from)
            .or_else(|| {
                split_paths(&var_os("PATH")?)
                    .map(|dir| dir.join(format!("qemu-img{EXE_SUFFIX}")))
                    .find(|path| path.is_file())
            })
            .or_else(|| cfg!(windows).then(|| PathBuf::from("C:/Program Files/qemu/qemu-img.exe")))
            .filter(|path| path.is_file())
            .ok_or("set QEMU_IMG to the path to qemu-img to create VHDX files")?;
        let converted = NamedTempFile::new_in(parent)?.into_temp_path();
        let status = Command::new(tool)
            .args(["convert", "-f", "raw", "-O", "vhdx"])
            .arg(&raw)
            .arg(&converted)
            .status()?;
        if !status.success() {
            return Err(format!("qemu-img convert failed with {status}").into());
        }
        converted.persist(output)?;
    } else {
        raw.persist(output)?;
    }
    Ok(())
}
