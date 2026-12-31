use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::error;
use user_api::io::{BlockingQueue, IoDomain, ioctl};
use user_api::object::{ObjectRights, ObjectTag};
use user_api::user_types::device::storage::{
    DISK_READ_ONLY, DISK_SOURCE, DiskTransfer, IOCTL_DISK_FLUSH, IOCTL_DISK_INFO, IOCTL_DISK_READ,
    IOCTL_DISK_WRITE, MAX_DISK_TRANSFER, PHYSICAL_DISK_INTERFACE, PhysicalDiskInfo,
};
use user_api::user_types::object::DeviceInfo;
use user_api::user_types::status::{CommonErr, IO_STATUS_INVALID_HANDLE, SyscallError};
use user_api::{Error, Handle};

pub struct Disk {
    pub path: String,
    pub block_size: u32,
    pub blocks: u64,
    pub read_only: bool,
    pub system: bool,
    pub system_guid: [u8; 16],
    device: Handle,
    queue: BlockingQueue,
    packet: Vec<u8>,
}

fn control(
    queue: &mut BlockingQueue,
    device: &Handle,
    code: u32,
    input: &[u8],
    output: &mut [u8],
) -> Result<(), Error> {
    let (used, section) = ioctl(queue, device, code, input, output)?;
    if used != output.len() || section.is_some() {
        return Err(Error::InvalidData);
    }
    Ok(())
}

impl Disk {
    pub fn discover() -> Result<Vec<Self>, Box<dyn error::Error>> {
        let root = format!(r"\Links\Devices\{PHYSICAL_DISK_INTERFACE}");
        let directory = Handle::open(&root, ObjectTag::Directory, ObjectRights::ENUMERATE)?;
        let mut buffer = Vec::new();
        let names = loop {
            let size = buffer.len();
            match directory.list_into(&mut buffer) {
                Ok(names) => break names,
                Err(Error::BufferTooSmall(required)) if required > size => {
                    buffer.try_reserve_exact(required - size)?;
                    buffer.resize(required, 0);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let domain = IoDomain::new(0)?;
        let mut disks = Vec::new();
        for name in names {
            let path = format!(r"{root}\{name}");
            let device = match Handle::open(
                &path,
                ObjectTag::Device,
                ObjectRights::OBSERVE | ObjectRights::CONFIGURE,
            ) {
                Err(Error::Syscall(SyscallError::Common(CommonErr::InvalidHandle, _))) => continue,
                result => result?,
            };
            let info = device.query::<DeviceInfo>()?;
            if info.interface_id.as_str() != PHYSICAL_DISK_INTERFACE {
                return Err(Error::InvalidData.into());
            }
            if info.started == 0 || info.removed != 0 {
                continue;
            }
            let mut queue = BlockingQueue::new(&domain)?;
            let mut record = [0; PhysicalDiskInfo::SIZE];
            match control(&mut queue, &device, IOCTL_DISK_INFO, &[], &mut record) {
                Err(Error::Io {
                    status: IO_STATUS_INVALID_HANDLE,
                    ..
                }) => continue,
                result => result?,
            }
            let info = PhysicalDiskInfo::from_le_bytes(record);
            let block_size = info.logical_block_size;
            let blocks = info.total_logical_blocks;
            if !matches!(block_size, 512 | 1024 | 2048 | 4096)
                || blocks == 0
                || blocks.checked_mul(u64::from(block_size)).is_none()
            {
                return Err(format!("invalid disk geometry for {path}").into());
            }
            let mut system_guid = [0; 16];
            system_guid[..8].copy_from_slice(&info.system_guid_low.to_le_bytes());
            system_guid[8..].copy_from_slice(&info.system_guid_high.to_le_bytes());
            disks.push(Self {
                path,
                block_size,
                blocks,
                read_only: info.flags & (DISK_READ_ONLY | DISK_SOURCE) != 0,
                system: info.flags & DISK_SOURCE != 0,
                system_guid,
                device,
                queue,
                packet: Vec::new(),
            });
        }
        disks.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(disks)
    }

    fn check_range(&self, lba: u64, len: usize) -> Result<(), Error> {
        let block_size = self.block_size as usize;
        if !len.is_multiple_of(block_size)
            || lba
                .checked_add((len / block_size) as u64)
                .is_none_or(|end| end > self.blocks)
        {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    pub fn read(&mut self, mut lba: u64, bytes: &mut [u8]) -> Result<(), Box<dyn error::Error>> {
        self.check_range(lba, bytes.len())?;
        for chunk in bytes.chunks_mut(MAX_DISK_TRANSFER) {
            let transfer = DiskTransfer {
                lba,
                bytes: chunk.len() as u32,
            };
            control(
                &mut self.queue,
                &self.device,
                IOCTL_DISK_READ,
                &transfer.to_le_bytes(),
                chunk,
            )?;
            lba += chunk.len() as u64 / u64::from(self.block_size);
        }
        Ok(())
    }

    pub fn write(&mut self, mut lba: u64, bytes: &[u8]) -> Result<(), Box<dyn error::Error>> {
        if self.system || self.read_only {
            return Err("cannot write to the source or a read-only disk".into());
        }
        self.check_range(lba, bytes.len())?;
        for chunk in bytes.chunks(MAX_DISK_TRANSFER) {
            let transfer = DiskTransfer {
                lba,
                bytes: chunk.len() as u32,
            };
            self.packet.clear();
            self.packet.try_reserve(DiskTransfer::SIZE + chunk.len())?;
            self.packet.extend_from_slice(&transfer.to_le_bytes());
            self.packet.extend_from_slice(chunk);
            control(
                &mut self.queue,
                &self.device,
                IOCTL_DISK_WRITE,
                &self.packet,
                &mut [],
            )?;
            lba += chunk.len() as u64 / u64::from(self.block_size);
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), Box<dyn error::Error>> {
        control(
            &mut self.queue,
            &self.device,
            IOCTL_DISK_FLUSH,
            &[],
            &mut [],
        )?;
        Ok(())
    }
}
