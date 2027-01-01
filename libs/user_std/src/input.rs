use crate::filesystem::{File, OpenFlags};
use crate::object::input_path;
use crate::service;
use alloc::vec;
use alloc::vec::Vec;
use core::str::from_utf8;
use registry_format::{Key, Message};
use user_api::Error;
use user_api::input::InputStream;
use user_api::io::BlockingQueue;
use user_api::message::{MessageQueue, NO_OVERFLOW, QueueConfig};
use user_api::system::registry_read_key;
use user_api::user_types::device::input::InputState;

pub const CURSORS: &str = "SETTINGS/Appearance/Cursors";

pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pixels: Vec<Option<u8>>,
}

impl CursorImage {
    pub fn load(name: &str) -> service::Result<Self> {
        let mut bytes = vec![0; registry_read_key(CURSORS, &mut [])?];
        let size = registry_read_key(CURSORS, &mut bytes)?;
        let key = Key::decode(bytes.get(..size).ok_or(Error::InvalidData)?)?;
        let path = key
            .string(name)
            .filter(|path| !path.is_empty())
            .ok_or("Missing cursor registry value")?;
        let (mut file, size) = File::open_with_size(path, OpenFlags::ReadOnly | OpenFlags::Open)?;
        if !(1..=64 * 66).contains(&size) {
            return Err("Invalid cursor file size".into());
        }
        let mut bytes = vec![0; size as usize];
        let mut offset = 0;
        while offset < bytes.len() {
            let count = file.read(&mut bytes[offset..])?;
            if count == 0 {
                return Err("Incomplete cursor file".into());
            }
            offset += count;
        }
        let text = from_utf8(&bytes)?;
        let width = text.lines().map(str::len).max().unwrap_or(0);
        let height = text.lines().count();
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err("Invalid cursor dimensions".into());
        }
        let mut pixels = vec![None; width * height];
        for (row, line) in pixels.chunks_exact_mut(width).zip(text.lines()) {
            for (pixel, byte) in row.iter_mut().zip(line.bytes()) {
                *pixel = match byte {
                    b'#' => Some(0),
                    b'.' => Some(255),
                    b' ' => None,
                    _ => return Err("Invalid cursor pixel".into()),
                };
            }
        }
        if pixels.iter().all(Option::is_none) {
            return Err("Empty cursor image".into());
        }
        Ok(Self {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }

    pub fn pixel(&self, x: usize, y: usize) -> Option<u8> {
        self.pixels[y * self.width as usize + x]
    }
}

pub fn open_input(
    io: &mut BlockingQueue,
) -> Result<(InputStream, MessageQueue, InputState), Error> {
    let path = input_path().map_err(|_| Error::InvalidData)?;
    let notifications = input_notifications()?;
    let (stream, initial) = InputStream::acquire(io, &path, &notifications)?;
    Ok((stream, notifications, initial))
}

pub fn input_notifications() -> Result<MessageQueue, Error> {
    MessageQueue::create(QueueConfig {
        max_slots: 16,
        max_bytes: 4096,
        flags: NO_OVERFLOW,
        ..QueueConfig::new(16, 4096)
    })
}
