use crate::disk::Disk;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use crc32fast::hash;
use user_api::system::random;

pub const EFI: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
pub const BASIC: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];

const MIB: u64 = 1024 * 1024;
const HEADER_SIZE: usize = 92;
const ENTRY_SIZE: usize = 128;
const ENTRY_COUNT: usize = 128;
pub(crate) const FAT32_MIN_BLOCKS: u64 = 66_560;
pub(crate) const FAT32_MAX_BYTES: u64 = 8 << 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Blank,
    Gpt,
    Mbr,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub number: u32,
    pub name: String,
    pub kind: [u8; 16],
    pub guid: [u8; 16],
    pub first: u64,
    pub blocks: u64,
    pub attributes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub scheme: Scheme,
    pub partitions: Vec<Partition>,
    table: Option<Table>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Table {
    blocks: u64,
    first: u64,
    last: u64,
    guid: [u8; 16],
    primary: u64,
    backup: u64,
    mbr: Vec<u8>,
    entries: Vec<u8>,
}

fn dword(record: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(record[offset..offset + 4].try_into().unwrap())
}

fn qword(record: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(record[offset..offset + 8].try_into().unwrap())
}

fn guid() -> Result<[u8; 16], Box<dyn Error>> {
    let mut bytes = [0; 16];
    random(&mut bytes)
        .map_err(|_| "Cannot create a GPT identifier. Check the firmware random source.")?;
    bytes[7] = (bytes[7] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(bytes)
}

impl Table {
    fn insert(
        &mut self,
        name: &str,
        kind: [u8; 16],
        first: u64,
        blocks: u64,
    ) -> Result<Partition, Box<dyn Error>> {
        let (index, entry) = self
            .entries
            .as_chunks_mut::<ENTRY_SIZE>()
            .0
            .iter_mut()
            .enumerate()
            .find(|(_, entry)| entry[..16] == [0; 16])
            .ok_or("the GPT has no free partition slots")?;
        let guid = guid()?;
        entry.fill(0);
        entry[..16].copy_from_slice(&kind);
        entry[16..32].copy_from_slice(&guid);
        entry[32..40].copy_from_slice(&first.to_le_bytes());
        entry[40..48].copy_from_slice(&(first + blocks - 1).to_le_bytes());
        for (chunk, unit) in entry[56..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(name.encode_utf16())
        {
            *chunk = unit.to_le_bytes();
        }
        Ok(Partition {
            number: index as u32 + 1,
            name: name.into(),
            kind,
            guid,
            first,
            blocks,
            attributes: 0,
        })
    }
}

impl Layout {
    pub fn read(disk: &mut Disk) -> Result<Self, Box<dyn Error>> {
        let sector = disk.block_size as usize;
        let mut unknown = Self {
            scheme: Scheme::Unknown,
            partitions: Vec::new(),
            table: None,
        };
        if !matches!(sector, 512 | 1024 | 2048 | 4096)
            || disk.blocks < 3
            || disk.blocks.checked_mul(sector as u64).is_none()
        {
            return Ok(unknown);
        }
        let mut mbr = vec![0; sector];
        disk.read(0, &mut mbr)?;
        if mbr.iter().all(|byte| *byte == 0) {
            let blocks = disk.blocks.min(MIB / sector as u64);
            let mut area = vec![0; blocks as usize * sector];
            for start in [0, disk.blocks - blocks] {
                disk.read(start, &mut area)?;
                if area.iter().any(|byte| *byte != 0) {
                    return Ok(unknown);
                }
            }
            unknown.scheme = Scheme::Blank;
            return Ok(unknown);
        }
        if mbr[510..512] != [0x55, 0xaa] {
            return Ok(unknown);
        }
        let mut partitions = Vec::new();
        let mut protective = false;
        for (i, entry) in mbr[446..510].as_chunks::<16>().0.iter().enumerate() {
            let id = entry[4];
            if id == 0 {
                continue;
            }
            let first = u64::from(dword(entry, 8));
            let blocks = u64::from(dword(entry, 12));
            if id == 0xee {
                if protective || first != 1 {
                    return Ok(unknown);
                }
                protective = true;
                continue;
            }
            if first == 0 || blocks == 0 || first + blocks > disk.blocks {
                return Ok(unknown);
            }
            partitions.push(Partition {
                number: i as u32 + 1,
                name: format!("MBR type {id:02x}"),
                kind: if id == 0xef { EFI } else { [0; 16] },
                guid: [0; 16],
                first,
                blocks,
                attributes: u64::from(entry[0]),
            });
        }
        if !protective && !partitions.is_empty() {
            return Ok(Self {
                scheme: Scheme::Mbr,
                partitions,
                table: None,
            });
        }
        if !protective || !partitions.is_empty() {
            return Ok(unknown);
        }
        let end = disk.blocks - 1;
        let mut primary = vec![0; sector];
        let mut backup = vec![0; sector];
        for (current, other, header) in [(1, end, &mut primary), (end, 1, &mut backup)] {
            disk.read(current, header)?;
            let checksum = dword(header, 16);
            header[16..20].fill(0);
            if &header[..8] != b"EFI PART"
                || dword(header, 8) != 0x0001_0000
                || dword(header, 12) as usize != HEADER_SIZE
                || checksum != hash(&header[..HEADER_SIZE])
                || dword(header, 20) != 0
                || qword(header, 24) != current
                || qword(header, 32) != other
            {
                return Ok(unknown);
            }
        }
        let first = qword(&primary, 40);
        let last = qword(&primary, 48);
        let guid = primary[56..72].try_into().unwrap();
        let front = qword(&primary, 72);
        let back = qword(&backup, 72);
        let count = dword(&primary, 80) as usize;
        if primary[40..72] != backup[40..72]
            || primary[80..92] != backup[80..92]
            || guid == [0; 16]
            || first > last
            || front < 2
            || back <= last
            || !(1..=4096).contains(&count)
            || dword(&primary, 84) as usize != ENTRY_SIZE
        {
            return Ok(unknown);
        }
        let bytes = count * ENTRY_SIZE;
        let blocks = bytes.div_ceil(sector) as u64;
        if front.checked_add(blocks).is_none_or(|n| n > first)
            || back.checked_add(blocks).is_none_or(|n| n > end)
        {
            return Ok(unknown);
        }
        let mut entries = vec![0; bytes.next_multiple_of(sector)];
        let mut copy = vec![0; entries.len()];
        disk.read(front, &mut entries)?;
        disk.read(back, &mut copy)?;
        entries.truncate(bytes);
        if entries != copy[..bytes] || hash(&entries) != dword(&primary, 88) {
            return Ok(unknown);
        }
        let mut ids = BTreeSet::new();
        for (i, entry) in entries.as_chunks::<ENTRY_SIZE>().0.iter().enumerate() {
            let kind = entry[..16].try_into().unwrap();
            if kind == [0; 16] {
                continue;
            }
            let id = entry[16..32].try_into().unwrap();
            let start = qword(entry, 32);
            let stop = qword(entry, 40);
            if id == [0; 16] || !ids.insert(id) || start < first || stop > last || start > stop {
                return Ok(unknown);
            }
            let name = entry[56..]
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .take_while(|unit| *unit != 0);
            partitions.push(Partition {
                number: i as u32 + 1,
                name: char::decode_utf16(name)
                    .map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
                kind,
                guid: id,
                first: start,
                blocks: stop - start + 1,
                attributes: qword(entry, 48),
            });
        }
        partitions.sort_unstable_by_key(|part| part.first);
        if partitions
            .windows(2)
            .any(|pair| pair[0].first + pair[0].blocks > pair[1].first)
        {
            return Ok(unknown);
        }
        Ok(Self {
            scheme: Scheme::Gpt,
            partitions,
            table: Some(Table {
                blocks: disk.blocks,
                first,
                last,
                guid,
                primary: front,
                backup: back,
                mbr,
                entries,
            }),
        })
    }

    pub fn new(disk: &Disk) -> Result<Self, Box<dyn Error>> {
        if disk.system || disk.read_only {
            return Err("cannot format the boot disk or a read-only disk".into());
        }
        let sector = disk.block_size as usize;
        if !matches!(sector, 512 | 1024 | 2048 | 4096)
            || disk.blocks.checked_mul(sector as u64).is_none()
        {
            return Err("unsupported disk geometry".into());
        }
        let table_blocks = (ENTRY_COUNT * ENTRY_SIZE).div_ceil(sector) as u64;
        let backup = disk
            .blocks
            .checked_sub(table_blocks + 1)
            .filter(|&n| n > table_blocks + 2)
            .ok_or("disk is too small for GPT")?;
        let mut mbr = vec![0; sector];
        mbr[447..454].copy_from_slice(&[0, 2, 0, 0xee, 0xff, 0xff, 0xff]);
        mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
        mbr[458..462].copy_from_slice(
            &u32::try_from(disk.blocks - 1)
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
        let mut layout = Self {
            scheme: Scheme::Gpt,
            partitions: Vec::new(),
            table: Some(Table {
                blocks: disk.blocks,
                first: table_blocks + 2,
                last: backup - 1,
                guid: guid()?,
                primary: 2,
                backup,
                mbr,
                entries: vec![0; ENTRY_COUNT * ENTRY_SIZE],
            }),
        };
        layout.add_efi(None)?;
        let efi = &layout.partitions[0];
        let first = efi.first + efi.blocks;
        let blocks = (backup - first)
            .min(u64::from(u32::MAX))
            .min(FAT32_MAX_BYTES / sector as u64);
        if blocks < FAT32_MIN_BLOCKS {
            return Err("disk is too small for the Windward FAT32 volume".into());
        }
        let table = layout.table.as_mut().unwrap();
        layout
            .partitions
            .push(table.insert("Windward", BASIC, first, blocks)?);
        Ok(layout)
    }

    pub(crate) fn add_efi(&mut self, selected: Option<u32>) -> Result<(), Box<dyn Error>> {
        let table = self.table.as_mut().ok_or("a valid GPT is required")?;
        if self.partitions.iter().any(|part| part.kind == EFI) {
            return Err(
                "EFI partition already exists. Reformat the drive before installation.".into(),
            );
        }
        let alignment = MIB / table.mbr.len() as u64;
        let blocks = (64 * alignment)
            .max(FAT32_MIN_BLOCKS)
            .next_multiple_of(alignment);
        let mut start = table.first.next_multiple_of(alignment);
        let mut best = (0, 0);
        for part in &self.partitions {
            best = best.max((part.first.saturating_sub(start), start));
            start = (part.first + part.blocks).next_multiple_of(alignment);
        }
        best = best.max(((table.last + 1).saturating_sub(start), start));
        if best.0 < blocks {
            let part = self
                .partitions
                .iter_mut()
                .find(|p| Some(p.number) == selected && p.kind == BASIC)
                .ok_or("No space for the EFI partition.")?;
            let end = (part.first + part.blocks)
                .checked_sub(blocks)
                .map(|n| n - n % alignment)
                .filter(|n| *n >= part.first + FAT32_MIN_BLOCKS)
                .ok_or("The partition is too small for Windward and EFI.")?;
            part.blocks = end - part.first;
            let offset = (part.number as usize - 1) * ENTRY_SIZE + 40;
            table.entries[offset..offset + 8].copy_from_slice(&(end - 1).to_le_bytes());
            best.1 = end;
        }
        self.partitions
            .push(table.insert("EFI", EFI, best.1, blocks)?);
        self.partitions.sort_unstable_by_key(|part| part.first);
        Ok(())
    }

    pub fn write(&self, disk: &mut Disk) -> Result<(), Box<dyn Error>> {
        let table = self.table.as_ref().ok_or("a valid GPT is required")?;
        let sector = disk.block_size as usize;
        if disk.system || disk.read_only || disk.blocks != table.blocks || sector != table.mbr.len()
        {
            return Err("disk is protected or its geometry changed".into());
        }
        let end = disk.blocks - 1;
        let mut entries = table.entries.clone();
        entries.resize(entries.len().next_multiple_of(sector), 0);
        let mut header = vec![0; sector];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        header[40..48].copy_from_slice(&table.first.to_le_bytes());
        header[48..56].copy_from_slice(&table.last.to_le_bytes());
        header[56..72].copy_from_slice(&table.guid);
        header[80..84].copy_from_slice(&((table.entries.len() / ENTRY_SIZE) as u32).to_le_bytes());
        header[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        header[88..92].copy_from_slice(&hash(&table.entries).to_le_bytes());
        for (current, other, location) in [(end, 1, table.backup), (1, end, table.primary)] {
            header[16..20].fill(0);
            header[24..32].copy_from_slice(&current.to_le_bytes());
            header[32..40].copy_from_slice(&other.to_le_bytes());
            header[72..80].copy_from_slice(&location.to_le_bytes());
            let checksum = hash(&header[..HEADER_SIZE]);
            header[16..20].copy_from_slice(&checksum.to_le_bytes());
            disk.write(location, &entries)?;
            disk.write(current, &header)?;
            if current == 1 {
                disk.write(0, &table.mbr)?;
            }
            disk.flush()?;
        }
        Ok(())
    }
}
