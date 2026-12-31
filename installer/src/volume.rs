use crate::disk::Disk;
use crate::gpt::Partition;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::array;
use core::error::Error;
use core::fmt::{self, Display, Formatter};
use core::ops::Range;
use fatfs::{
    FatType, FormatVolumeOptions, IoBase, IoError, Read, Seek, SeekFrom, Write, format_volume,
};

const WINDOW_SIZE: usize = 32 * 1024;

#[derive(Debug)]
pub struct VolumeError(Box<dyn Error>);

impl Display for VolumeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl Error for VolumeError {}

impl IoError for VolumeError {
    fn is_interrupted(&self) -> bool {
        false
    }

    fn new_unexpected_eof_error() -> Self {
        Self("unexpected end of partition".into())
    }

    fn new_write_zero_error() -> Self {
        Self("write exceeds partition".into())
    }
}

pub fn error(error: fatfs::Error<VolumeError>) -> Box<dyn Error> {
    match error {
        fatfs::Error::Io(cause) => cause.0,
        other => other.to_string().into(),
    }
}

struct Window {
    lba: u64,
    data: Vec<u8>,
    dirty: Range<usize>,
}

impl Window {
    fn write_back(&mut self, disk: &mut Disk) -> Result<(), VolumeError> {
        if !self.dirty.is_empty() {
            let sector = disk.block_size as usize;
            let start = self.dirty.start / sector;
            let end = self.dirty.end.next_multiple_of(sector);
            disk.write(self.lba + start as u64, &self.data[start * sector..end])
                .map_err(VolumeError)?;
            self.dirty = 0..0;
        }
        Ok(())
    }
}

pub struct Volume<'a> {
    disk: &'a mut Disk,
    first: u64,
    length: u64,
    position: u64,
    id: u32,
    windows: [Window; 8],
}

impl<'a> Volume<'a> {
    pub fn new(disk: &'a mut Disk, partition: &Partition) -> Result<Self, Box<dyn Error>> {
        if !matches!(disk.block_size, 512 | 1024 | 2048 | 4096)
            || partition.first == 0
            || partition.blocks == 0
            || partition
                .first
                .checked_add(partition.blocks)
                .is_none_or(|end| end > disk.blocks)
        {
            return Err("invalid FAT partition geometry".into());
        }
        let length = partition
            .blocks
            .checked_mul(u64::from(disk.block_size))
            .ok_or("partition size overflow")?;
        Ok(Self {
            disk,
            first: partition.first,
            length,
            position: 0,
            id: u32::from_le_bytes(partition.guid[..4].try_into()?),
            windows: array::from_fn(|_| Window {
                lba: u64::MAX,
                data: Vec::new(),
                dirty: 0..0,
            }),
        })
    }

    fn window(&mut self) -> Result<&mut Window, VolumeError> {
        let start = self.position / WINDOW_SIZE as u64 * WINDOW_SIZE as u64;
        let lba = self.first + start / u64::from(self.disk.block_size);
        if let Some(index) = self.windows.iter().position(|window| window.lba == lba) {
            self.windows[..=index].rotate_right(1);
        } else {
            self.windows.rotate_right(1);
            let window = &mut self.windows[0];
            window.write_back(self.disk)?;
            window.lba = u64::MAX;
            let count = (self.length - start).min(WINDOW_SIZE as u64) as usize;
            window.data.resize(count, 0);
            self.disk.read(lba, &mut window.data).map_err(VolumeError)?;
            window.lba = lba;
        }
        Ok(&mut self.windows[0])
    }

    pub fn flush(&mut self) -> Result<(), VolumeError> {
        for window in &mut self.windows {
            window.write_back(self.disk)?;
        }
        if !self.disk.read_only && !self.disk.system {
            self.disk.flush().map_err(VolumeError)?;
        }
        Ok(())
    }

    pub fn format(&mut self, label: [u8; 11]) -> Result<(), Box<dyn Error>> {
        let sector = self.disk.block_size;
        let options = FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .bytes_per_sector(sector as u16)
            .volume_id(self.id)
            .volume_label(label);
        let hidden = u32::try_from(self.first).unwrap_or(u32::MAX).to_le_bytes();
        self.position = 0;
        let mut io = &mut *self;
        format_volume(&mut io, options).map_err(error)?;
        io.seek(SeekFrom::Start(50))?;
        let mut backup = [0; 2];
        io.read_exact(&mut backup)?;
        for offset in [0, u64::from(u16::from_le_bytes(backup)) * u64::from(sector)] {
            io.seek(SeekFrom::Start(offset + 28))?;
            io.write_all(&hidden)?;
        }
        io.seek(SeekFrom::Start(0))?;
        self.flush()?;
        Ok(())
    }
}

impl IoBase for &mut Volume<'_> {
    type Error = VolumeError;
}

impl Seek for &mut Volume<'_> {
    fn seek(&mut self, from: SeekFrom) -> Result<u64, VolumeError> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        };
        self.position = position
            .filter(|&pos| pos <= self.length)
            .ok_or_else(|| VolumeError("seek outside partition".into()))?;
        Ok(self.position)
    }
}

impl Read for &mut Volume<'_> {
    fn read(&mut self, output: &mut [u8]) -> Result<usize, VolumeError> {
        if output.is_empty() || self.position == self.length {
            return Ok(0);
        }
        let offset = self.position as usize % WINDOW_SIZE;
        let available = &self.window()?.data[offset..];
        let count = available.len().min(output.len());
        output[..count].copy_from_slice(&available[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Write for &mut Volume<'_> {
    fn write(&mut self, input: &[u8]) -> Result<usize, VolumeError> {
        if input.is_empty() {
            return Ok(0);
        }
        if self.disk.read_only || self.disk.system {
            return Err(VolumeError("cannot write to a read-only volume".into()));
        }
        if input.len() as u64 > self.length - self.position {
            return Err(VolumeError::new_write_zero_error());
        }
        let offset = self.position as usize % WINDOW_SIZE;
        let window = self.window()?;
        let count = input.len().min(window.data.len() - offset);
        let end = offset + count;
        window.data[offset..end].copy_from_slice(&input[..count]);
        window.dirty = if window.dirty.is_empty() {
            offset..end
        } else {
            window.dirty.start.min(offset)..window.dirty.end.max(end)
        };
        self.position += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> Result<(), VolumeError> {
        Volume::flush(self)
    }
}
