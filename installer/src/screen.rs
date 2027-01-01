use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::Infallible;
use core::ptr::write_volatile;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use embedded_graphics::mono_font::{MonoTextStyle, ascii::FONT_10X20};
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::{Baseline, Text};
use user_api::io::{BlockingQueue, ioctl};
use user_api::memory::{Protection, Section, View};
use user_api::object::{ObjectRights, ObjectTag};
use user_api::system::monotonic;
use user_api::user_types::device::display::{
    DisplayMode, FORMAT_BGR, FORMAT_RGB, IOCTL_MONITOR_ACQUIRE, IOCTL_MONITOR_CONFIGURE,
    IOCTL_MONITOR_LIST, MONITOR_ACTIVE, MONITOR_CONNECTED, MonitorAcquire, MonitorConfigure,
    MonitorRecord,
};
use user_api::{Error, Handle};
use user_std::input::CursorImage;
use user_std::object::monitor_path;
use user_std::service::Result;

pub const BLACK: u32 = 0;
pub const GRAY: u32 = 0xaaaaaa;
pub const WHITE: u32 = 0xeeeeee;

fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    Ok(data.split_off(..N).ok_or(Error::InvalidData)?.try_into()?)
}
pub struct Screen {
    view: View,
    _section: Section,
    _device: Handle,
    mode: DisplayMode,
    left: u32,
    top: u32,
    pub width: u32,
    pub height: u32,
    color: u32,
    pub pointer: (u32, u32),
    pixels: Vec<u32>,
    dirty: (u32, u32, u32, u32),
    interval: Duration,
    pub next_frame: Duration,
    cursor: Arc<CursorImage>,
}

impl OriginDimensions for Screen {
    fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }
}

impl DrawTarget for Screen {
    type Color = BinaryColor;
    type Error = Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<BinaryColor>>>(
        &mut self,
        pixels: I,
    ) -> core::result::Result<(), Infallible> {
        for Pixel(point, _) in pixels {
            if point.x >= 0 && point.y >= 0 {
                self.rect(point.x as u32, point.y as u32, 1, 1, self.color);
            }
        }
        Ok(())
    }
}

impl Screen {
    pub fn open(io: &mut BlockingQueue, cursor: &Arc<CursorImage>) -> Result<Self> {
        let device = Handle::open(
            &monitor_path()?,
            ObjectTag::Device,
            ObjectRights::OBSERVE | ObjectRights::CONFIGURE | ObjectRights::ACQUIRE_MEMORY,
        )?;
        let mut bytes = vec![0; 65536];
        let (used, _) = ioctl(io, &device, IOCTL_MONITOR_LIST, &[], &mut bytes)?;
        let mut data = &bytes[..used];
        let count = u32::from_le_bytes(take(&mut data)?);
        for _ in 0..count {
            let record = MonitorRecord::from_le_bytes(take(&mut data)?);
            data.split_off(..record.path_len as usize)
                .ok_or(Error::InvalidData)?;
            let modes = data
                .split_off(..record.mode_count as usize * DisplayMode::SIZE)
                .ok_or(Error::InvalidData)?;
            if record.flags & MONITOR_CONNECTED == 0 || record.mode_count == 0 {
                continue;
            }
            if record.flags & MONITOR_ACTIVE == 0 {
                let config = MonitorConfigure {
                    id: record.id,
                    mode: if record.current < record.mode_count {
                        record.current
                    } else {
                        0
                    },
                    active: 1,
                };
                ioctl(
                    io,
                    &device,
                    IOCTL_MONITOR_CONFIGURE,
                    &config.to_le_bytes(),
                    &mut [],
                )?;
                continue;
            }
            let mode = DisplayMode::from_le_bytes(
                *modes
                    .as_chunks()
                    .0
                    .get(record.current as usize)
                    .ok_or(Error::InvalidData)?,
            );
            if !matches!(mode.format, FORMAT_BGR | FORMAT_RGB)
                || mode.bytes_per_pixel != 4
                || mode.pitch % 4 != 0
                || mode.width < 640
                || mode.height < 480
                || u64::from(mode.pitch) < u64::from(mode.width) * 4
                || u64::from(mode.height) * u64::from(mode.pitch) > mode.size
                || mode.size > isize::MAX as u64
            {
                continue;
            }
            let request = MonitorAcquire { id: record.id };
            let (_, section) = ioctl(
                io,
                &device,
                IOCTL_MONITOR_ACQUIRE,
                &request.to_le_bytes(),
                &mut [],
            )?;
            let section = section.ok_or(Error::InvalidData)?;
            let view = View::reserve(mode.size as usize)?;
            if section.map(view.handle(), Protection::ReadWrite)? < mode.size as usize {
                return Err(Error::InvalidData.into());
            }
            let rate = match mode.refresh_millihertz {
                0 => 240_000,
                rate => rate,
            };
            let mut screen = Self {
                view,
                _section: section,
                _device: device,
                mode,
                left: 0,
                top: 0,
                width: mode.width,
                height: mode.height,
                color: WHITE,
                pointer: (0, 0),
                pixels: vec![BLACK; mode.width as usize * mode.height as usize],
                dirty: (0, 0, mode.width, mode.height),
                interval: Duration::from_nanos(1_000_000_000_000u64.div_ceil(u64::from(rate))),
                next_frame: Duration::ZERO,
                cursor: cursor.clone(),
            };
            screen.present(false);
            screen.width = (mode.width - 32).min(960);
            screen.height = (mode.height - 24).min(580);
            screen.left = (mode.width - screen.width) / 2;
            screen.top = (mode.height - screen.height) / 2;
            screen.pointer = (screen.width / 2, screen.height / 2);
            return Ok(screen);
        }
        Err("No usable display.".into())
    }

    fn flush_dirty(&mut self) {
        let stride = self.mode.pitch as usize / 4;
        let (left, top, right, bottom) = self.dirty;
        for row in top..bottom {
            let base = (row + self.top) as usize * stride + self.left as usize;
            let source = row as usize * self.width as usize;
            for col in left as usize..right as usize {
                unsafe {
                    write_volatile(
                        self.view.as_ptr().cast::<u32>().add(base + col),
                        self.pixels[source + col],
                    )
                };
            }
        }
        self.dirty = (self.width, self.height, 0, 0);
    }

    pub fn present(&mut self, cursor: bool) {
        self.flush_dirty();
        let stride = self.mode.pitch as usize / 4;
        if !cursor {
            fence(Ordering::SeqCst);
            return;
        }
        let (x, y) = self.pointer;
        let right = (x + self.cursor.width).min(self.width);
        let bottom = (y + self.cursor.height).min(self.height);
        self.dirty = (x, y, right, bottom);
        for row in y..bottom {
            let base = (self.top + row) as usize * stride + self.left as usize;
            for col in x..right {
                if let Some(gray) = self.cursor.pixel((col - x) as usize, (row - y) as usize) {
                    unsafe {
                        let ptr = self.view.as_ptr().cast::<u32>().add(base + col as usize);
                        write_volatile(ptr, u32::from(gray) * 0x010101);
                    }
                }
            }
        }
        fence(Ordering::SeqCst);
    }

    pub fn tick(&mut self, now: Duration, cursor: bool) {
        if now >= self.next_frame {
            let phase_ns = now.as_nanos() % self.interval.as_nanos();
            let scheduled = now - Duration::from_nanos(phase_ns as u64);
            self.next_frame = scheduled + self.interval;
            self.present(cursor);
        }
    }

    pub fn rect(&mut self, x: u32, y: u32, w: u32, h: u32, c: u32) {
        let color = if self.mode.format == FORMAT_RGB {
            c.swap_bytes() >> 8
        } else {
            c
        };
        let end = x.saturating_add(w).min(self.width);
        let bottom = y.saturating_add(h).min(self.height);
        if x >= end || y >= bottom {
            return;
        }
        let (l, t, r, b) = self.dirty;
        self.dirty = (l.min(x), t.min(y), r.max(end), b.max(bottom));
        for row in y..bottom {
            let offset = row as usize * self.width as usize;
            self.pixels[offset + x as usize..offset + end as usize].fill(color);
        }
    }

    pub fn text(&mut self, x: u32, y: u32, color: u32, s: &str) {
        self.color = color;
        let style = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let point = Point::new(x as i32, y as i32);
        let _ = Text::with_baseline(s, point, style, Baseline::Top).draw(self);
    }

    pub fn frame(&mut self, title: &str, keys: &str) {
        self.rect(0, 0, self.width, self.height, BLACK);
        let w = self.width;
        let h = self.height;
        self.rect(0, 0, w, 28, GRAY);
        self.text((w - 140) / 2, 4, BLACK, "Windward Setup");
        for inset in [0, 4] {
            for x in [inset, w - 1 - inset] {
                self.rect(x, 28, 1, h - 56, GRAY);
            }
        }
        self.text((w - title.len() as u32 * 10) / 2, 48, WHITE, title);
        self.rect(0, h - 28, w, 28, GRAY);
        self.text((w - keys.len() as u32 * 10) / 2, h - 24, BLACK, keys);
    }

    pub fn progress(&mut self, stage: &str, percent: u64) {
        let y = self.height / 2;
        let width = self.width - 80;
        self.rect(40, y - 40, width, 32, BLACK);
        self.text(40, y - 36, WHITE, stage);
        self.text(self.width - 80, y - 36, WHITE, &format!("{percent:>3}%"));
        self.rect(40, y, width, 24, GRAY);
        self.rect(41, y + 1, width - 2, 22, BLACK);
        let blocks = (width - 6) / 12;
        let start = 40 + (width - (blocks * 12 - 2)) / 2;
        for i in 0..blocks * percent.min(100) as u32 / 100 {
            self.rect(start + i * 12, y + 4, 10, 16, GRAY);
        }
        if percent == 0 {
            self.present(false);
        } else if let Ok(now) = monotonic() {
            self.tick(now, false);
        }
    }
}
