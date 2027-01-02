use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::Infallible;
use core::time::Duration;
use embedded_graphics::mono_font::{
    MonoTextStyle,
    ascii::{FONT_7X13, FONT_10X20},
};
use embedded_graphics::pixelcolor::BinaryColor;
use embedded_graphics::prelude::*;
use embedded_graphics::text::{Baseline, Text};
use user_api::io::BlockingQueue;
use user_api::system::monotonic;
use user_std::graphics::{DamageRect, Display};
use user_std::input::CursorImage;
use user_std::service::Result;

pub const BLACK: u32 = 0;
pub const GRAY: u32 = 0xaaaaaa;
pub const WHITE: u32 = 0xeeeeee;

pub struct Screen {
    display: Display,
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    color: u32,
    pub pointer: (i32, i32),
    pub pointer_max: (i32, i32),
    pixels: Vec<u32>,
    dirty: (u32, u32, u32, u32),
    interval: Duration,
    pub next_frame: Duration,
    cursor: Arc<CursorImage>,
    frame_pending: bool,
    sample_start: Duration,
    frames: u64,
    pub mouse_events: u64,
    rates: (u64, u64),
    rates_dirty: bool,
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
        let display = Display::primary(io, 640, 480)?;
        let mode = display.image();
        let width = (mode.width - 32).min(960);
        let height = (mode.height - 24).min(580);
        let rate = match display.refresh_millihertz {
            0 => 240_000,
            rate => rate,
        };
        Ok(Self {
            display,
            width,
            height,
            left: (mode.width - width) / 2,
            top: (mode.height - height) / 2,
            color: WHITE,
            pointer: ((mode.width / 2) as i32, (mode.height / 2) as i32),
            pointer_max: ((mode.width - 1) as i32, (mode.height - 1) as i32),
            pixels: vec![BLACK; width as usize * height as usize],
            dirty: (0, 0, width, height),
            interval: Duration::from_nanos(1_000_000_000_000u64.div_ceil(u64::from(rate))),
            next_frame: Duration::ZERO,
            cursor: cursor.clone(),
            frame_pending: false,
            sample_start: monotonic()?,
            frames: 0,
            mouse_events: 0,
            rates: (0, 0),
            rates_dirty: true,
        })
    }

    pub fn present(&mut self) {
        if self.frame_pending {
            match self.display.frame_ready() {
                Ok(false) => return,
                Ok(true) => self.frames += 1,
                Err(error) => user_std::log!("setup: display completion failed ({error})"),
            }
            self.frame_pending = false;
        }
        let dirty = self.dirty;
        let content = dirty.0 < dirty.2 && dirty.1 < dirty.3;
        if !content && !self.rates_dirty {
            return;
        }
        if self.rates_dirty {
            let (fps, mouse) = self.rates;
            let label = format!("{fps:>4} FPS   Mouse {mouse:>5} Hz");
            let x = self.width - 8 - 7 * label.len() as u32;
            self.rect(x, 7, self.width - x, 13, GRAY);
            self.color = BLACK;
            let style = MonoTextStyle::new(&FONT_7X13, BinaryColor::On);
            let _ = Text::with_baseline(&label, Point::new(x as i32, 7), style, Baseline::Top)
                .draw(self);
        }
        let (l, t, r, b) = self.dirty;
        self.dirty = dirty;
        let rect = DamageRect {
            x: self.left + l,
            y: self.top + t,
            width: r - l,
            height: b - t,
        };
        let result = self.display.draw(&[rect], |pixels, stride| {
            for row in t..b {
                let dst = (self.top + row) as usize * stride + self.left as usize;
                let src = row as usize * self.width as usize;
                pixels[dst + l as usize..dst + r as usize]
                    .copy_from_slice(&self.pixels[src + l as usize..src + r as usize]);
            }
        });
        match result {
            Ok(true) => {
                self.frame_pending = content;
                self.rates_dirty = false;
                self.dirty = (self.width, self.height, 0, 0);
            }
            Ok(false) => {}
            Err(error) => user_std::log!("setup: display update failed ({error})"),
        }
    }

    pub fn tick(&mut self, now: Duration, installing: bool) -> Duration {
        let cursor_ready = match self.display.cursor(&self.cursor, Some(self.pointer)) {
            Ok(ready) => ready,
            Err(error) => {
                user_std::log!("setup: cursor update failed ({error})");
                false
            }
        };
        if now >= self.next_frame {
            let phase_ns = now.as_nanos() % self.interval.as_nanos();
            let scheduled = now - Duration::from_nanos(phase_ns as u64);
            self.next_frame = scheduled + self.interval;
            self.present();
        }
        let elapsed = now.saturating_sub(self.sample_start);
        if elapsed >= Duration::from_secs(1) {
            let ms = elapsed.as_millis() as u64;
            let per_second = |count: u64| (count * 1000 + ms / 2) / ms;
            let rates = (per_second(self.frames), per_second(self.mouse_events));
            self.rates_dirty |= self.rates != rates;
            self.rates = rates;
            self.frames = 0;
            self.mouse_events = 0;
            self.sample_start = now;
        }
        let sample = self.sample_start + Duration::from_secs(1);
        let (l, t, r, b) = self.dirty;
        if installing || !cursor_ready || self.frame_pending || self.rates_dirty || (l < r && t < b)
        {
            self.next_frame.min(sample)
        } else {
            sample
        }
    }

    pub fn rect(&mut self, x: u32, y: u32, w: u32, h: u32, color: u32) {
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
        self.rates_dirty = true;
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

    pub fn progress(&mut self, stage: &str, percent: u64, path: &str) {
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
        self.rect(40, y + 36, width, 24, BLACK);
        let cols = width as usize / 10;
        if path.chars().count() > cols {
            let start = path.char_indices().rev().nth(cols - 4).unwrap().0;
            self.text(40, y + 38, GRAY, &format!("...{}", &path[start..]));
        } else {
            self.text(40, y + 38, GRAY, path);
        }
    }
}
