use crate::config::read;
use alloc::string::String;
use core::str::from_utf8;
use driver_package::Driver;
use registry_format::storage::walk;
use registry_format::{
    Message as _, Registry, SCHEMA_VERSION, SERVICES_ROOT, image_binding, image_checksum,
};
use user_api::message::Message;
use user_api::system::{driver_validate, pnp_rebuild_index, registry_update};
use user_api::user_types::object::QueueOwner;
use user_api::user_types::security::MAX_IMAGE_BYTES;
use user_api::user_types::syscall::MAX_DRIVER_MANIFEST_BYTES;
pub use user_std::abi::SESSION_INSTALL_DRIVER as INSTALL;
use user_std::abi::{ALREADY_INITIALIZED, OK, SERVICE_ADMIN_REQUIRED, SERVICE_INSTALL_FAILED};
use user_std::filesystem::{File, OpenFlags, delete_path};
use user_std::ipc::Packet;
use user_std::log;
use user_std::registry::read_key;
use user_std::service::Result;

pub fn request(packet: Packet, authorized: bool) -> Result<()> {
    let Some(reply) = packet.attachment else {
        return Ok(());
    };
    if !matches!(reply.query(), Ok(QueueOwner { pid }) if pid == packet.sender) {
        return Ok(());
    }
    let status = if !authorized {
        SERVICE_ADMIN_REQUIRED
    } else {
        let install = (|| -> Result<u64> {
            let (approved, paths) = packet
                .data
                .split_first_chunk::<32>()
                .ok_or("Missing package digest")?;
            let (manifest_path, image_path) = from_utf8(paths)?
                .split_once('\0')
                .ok_or("Missing driver image")?;
            let manifest = read(manifest_path, MAX_DRIVER_MANIFEST_BYTES)?;
            let image = read(image_path, MAX_IMAGE_BYTES)?;
            if image_checksum(&image_binding("DriverApproval", &manifest), &image) != *approved {
                return Err("Driver package changed after approval".into());
            }
            driver_validate(&manifest, &image)?;
            let driver = Driver::parse_installation(from_utf8(&manifest)?)?;
            let name = String::from(driver.name());
            let (dll_path, toml_path) = driver.paths(&name);
            let checksum = image_checksum(&image_binding(&name, &manifest), &image);
            let system = read_key("SYSTEM")?;
            let current = system.encode_to_vec();
            let mut registry = Registry {
                schema_version: SCHEMA_VERSION,
                ..Registry::default()
            };
            registry.root.insert("SYSTEM".into(), system);
            if walk(&registry, SERVICES_ROOT).is_some_and(|services| {
                services
                    .sub_keys
                    .keys()
                    .any(|s| s.eq_ignore_ascii_case(&name))
            }) {
                return Ok(ALREADY_INITIALIZED);
            }
            driver.register(&mut registry, &name, None, checksum)?;
            let updated = registry.root["SYSTEM"].encode_to_vec();
            let files = [
                (&dll_path, image.as_slice()),
                (&toml_path, manifest.as_slice()),
            ];
            let mut created = 0;
            let commit = (|| -> Result<()> {
                for (path, mut bytes) in files {
                    let mut file = File::open_with_flags(
                        path,
                        OpenFlags::CreateNew | OpenFlags::ReadWrite | OpenFlags::WriteThrough,
                    )?;
                    created += 1;
                    while !bytes.is_empty() {
                        let count = file.write(&bytes[..bytes.len().min(256 * 1024)])?;
                        if count == 0 {
                            return Err("Incomplete driver write".into());
                        }
                        bytes = &bytes[count..];
                    }
                    file.flush()?;
                }
                registry_update(&current, &updated)?;
                Ok(())
            })();
            if let Err(error) = commit {
                for (path, _) in files[..created].iter().rev() {
                    if let Err(reason) = delete_path(path) {
                        log!("init: cannot remove unregistered file {path} ({reason})");
                    }
                }
                return Err(error);
            }
            pnp_rebuild_index()?;
            Ok(OK)
        })();
        install.unwrap_or_else(|error| {
            log!("init: driver installation failed ({error})");
            SERVICE_INSTALL_FAILED
        })
    };
    let _ = Message::new(INSTALL, &status.to_le_bytes(), &[])?.try_send(&reply);
    Ok(())
}
