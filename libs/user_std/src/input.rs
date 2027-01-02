use crate::filesystem::{File, OpenFlags};
use crate::graphics::{FORMAT_ARGB, ImageDesc};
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
    pub hot_x: u32,
    pub hot_y: u32,
    pub pixels: Vec<u32>,
}

impl CursorImage {
    pub fn load(name: &str) -> service::Result<Self> {
        Self::load_from(CURSORS, name)
    }

    pub fn load_from(key_path: &str, name: &str) -> service::Result<Self> {
        let mut bytes = vec![0; registry_read_key(key_path, &mut [])?];
        let size = registry_read_key(key_path, &mut bytes)?;
        let key = Key::decode(bytes.get(..size).ok_or(Error::InvalidData)?)?;
        let path = key
            .string(name)
            .filter(|path| !path.is_empty())
            .ok_or("Missing cursor registry value")?;
        let (mut file, size) = File::open_with_size(path, OpenFlags::ReadOnly | OpenFlags::Open)?;
        if !(1..=64 * 64 * 4 + 128).contains(&size) {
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
        if let Some(body) = bytes.strip_prefix(b"CUR1") {
            let (head, body) = body.split_first_chunk().ok_or(Error::InvalidData)?;
            let (x, body) = body.split_first_chunk().ok_or(Error::InvalidData)?;
            let (y, body) = body.split_first_chunk().ok_or(Error::InvalidData)?;
            let image = ImageDesc::from_le_bytes(*head);
            let hot_x = u32::from_le_bytes(*x);
            let hot_y = u32::from_le_bytes(*y);
            if !image.valid()
                || image.width > 64
                || image.height > 64
                || image.format != FORMAT_ARGB
                || image.bytes_per_pixel != 4
                || image.pitch % 4 != 0
                || hot_x >= image.width
                || hot_y >= image.height
                || image.size != body.len() as u64
            {
                return Err(Error::InvalidData.into());
            }
            let pixels = body
                .chunks_exact(image.pitch as usize)
                .take(image.height as usize)
                .flat_map(|row| {
                    row.as_chunks()
                        .0
                        .iter()
                        .take(image.width as usize)
                        .copied()
                        .map(u32::from_le_bytes)
                })
                .collect();
            return Ok(Self {
                width: image.width,
                height: image.height,
                hot_x,
                hot_y,
                pixels,
            });
        }
        let text = from_utf8(&bytes)?;
        let width = text.lines().map(str::len).max().unwrap_or(0);
        let height = text.lines().count();
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err("Invalid cursor dimensions".into());
        }
        let mut pixels = vec![0; width * height];
        for (row, line) in pixels.chunks_exact_mut(width).zip(text.lines()) {
            for (pixel, byte) in row.iter_mut().zip(line.bytes()) {
                *pixel = match byte {
                    b'#' => 0xff000000,
                    b'.' => 0xffffffff,
                    b' ' => 0,
                    _ => return Err("Invalid cursor pixel".into()),
                };
            }
        }
        if pixels.iter().all(|&p| p == 0) {
            return Err("Empty cursor image".into());
        }
        Ok(Self {
            width: width as u32,
            height: height as u32,
            hot_x: 0,
            hot_y: 0,
            pixels,
        })
    }
}

pub fn move_pointer(position: &mut (i32, i32), max: (i32, i32), dx: i64, dy: i64) -> bool {
    let (x, y) = *position;
    *position = (
        i64::from(x).saturating_add(dx).clamp(0, i64::from(max.0)) as i32,
        i64::from(y).saturating_add(dy).clamp(0, i64::from(max.1)) as i32,
    );
    *position != (x, y)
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
