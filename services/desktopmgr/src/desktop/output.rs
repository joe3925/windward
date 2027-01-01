use super::{Bitmap, Cursor};
use crate::input::notify;
use crate::{CONTROL, DesktopManager, Frame, PRESENTATION};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::write_volatile;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use user_api::memory::View;
use user_api::message::{Grant, Message, MessageQueue};
use user_api::system::monotonic;
use user_api::user_types::device::display::{DisplayMode, FORMAT_CUSTOM, FORMAT_U8};
use user_rt::Dispatcher;
use user_std::input::CursorImage;
use user_std::object::Endpoint;
use user_std::service::Result;
use windward_protocol::display;
use windward_protocol::window::Bounds;

pub(super) enum Paint<'a> {
    Clear,
    Pointer(&'a CursorImage),
    Image(&'a Bitmap, usize),
}

impl DesktopManager {
    pub(crate) fn presentation(
        &mut self,
        _dispatcher: &mut Dispatcher<Self>,
        replies: &mut MessageQueue,
    ) -> Result<()> {
        while let Some(message) = replies.receive()? {
            let desc = message.descriptor();
            if self.display_pid == 0
                || desc.sender != self.display_pid
                || desc.count != 0
                || desc.flags != 0
            {
                continue;
            }
            let Some((token, data)) = message.payload().split_first_chunk::<16>() else {
                continue;
            };
            let id = u64::from_le_bytes(token[..8].try_into()?);
            if matches!(desc.kind, display::START_INPUT | display::STOP_INPUT) {
                let Some(binding) = self.seat.as_mut().filter(|b| b.token == *token) else {
                    continue;
                };
                if desc.kind == display::STOP_INPUT {
                    if data.is_empty() {
                        self.stop_input()?;
                    }
                    continue;
                }
                if data.len() != 8 || binding.started {
                    continue;
                }
                let width = u32::from_le_bytes(data[..4].try_into()?);
                let height = u32::from_le_bytes(data[4..].try_into()?);
                if !(1..=i32::MAX as u32).contains(&width)
                    || !(1..=i32::MAX as u32).contains(&height)
                {
                    continue;
                }
                let cursor = if binding.fullscreen == 0 {
                    let Some(output) = self.outputs.get(&id).filter(|output| {
                        output.token == *token && output.session == binding.session
                    }) else {
                        continue;
                    };
                    let (Frame::Presented(mode) | Frame::Ready(mode)) = output.frame else {
                        continue;
                    };
                    let Some(view) = &output.view else {
                        continue;
                    };
                    if (mode.width, mode.height) != (width, height) {
                        continue;
                    }
                    let rate = match mode.refresh_millihertz {
                        0 => 240_000,
                        rate => rate,
                    };
                    let interval =
                        Duration::from_nanos(1_000_000_000_000u64.div_ceil(u64::from(rate)));
                    Some(Cursor {
                        image: self.cursor_image.clone(),
                        view: view.clone(),
                        mode,
                        rect: None,
                        interval,
                        next_frame: Duration::ZERO,
                    })
                } else {
                    None
                };
                let mut desks = self.desktops.lock();
                let Some(desktop) = desks.desktop_mut(binding.session) else {
                    continue;
                };
                desktop.cursor = cursor;
                let max = ((width - 1) as i32, (height - 1) as i32);
                desktop.seat.pointer = if desktop.seat.pointer_max == (0, 0) {
                    ((width / 2) as i32, (height / 2) as i32)
                } else {
                    let (x, y) = desktop.seat.pointer;
                    (x.min(max.0), y.min(max.1))
                };
                desktop.seat.pointer_max = max;
                desktop.seat.fullscreen = binding.fullscreen;
                desktop.seat.active = true;
                desktop.focus(None);
                desktop.hover();
                desks.active = binding.session;
                desks.epoch = desks.epoch.wrapping_add(1);
                binding.started = true;
                drop(desks);
                notify(&self.input_wake)?;
                continue;
            }
            if matches!(desc.kind, display::STOP | display::LOST)
                && data.is_empty()
                && self.seat.as_ref().is_some_and(|seat| seat.token == *token)
            {
                self.stop_input()?;
            }
            let Some(output) = self
                .outputs
                .get_mut(&id)
                .filter(|output| output.token == *token)
            else {
                if desc.kind == display::STOP
                    && data.is_empty()
                    && let Ok(presentation) = Endpoint::DisplayPresentation.open(0)
                {
                    let _ = Message::new(display::STOPPED, token, &[])?.send(&presentation);
                }
                continue;
            };
            match desc.kind {
                display::STOP | display::LOST if data.is_empty() => {
                    output.view = None;
                    if desc.kind == display::STOP {
                        let _ = Message::new(display::STOPPED, &output.token, &[])?
                            .send(&output.presentation);
                    }
                    self.outputs.remove(&id);
                }
                display::MODE
                    if matches!(output.frame, Frame::Connecting)
                        && data.len() == DisplayMode::SIZE =>
                {
                    let mode = DisplayMode::from_le_bytes(data.try_into()?);
                    if mode.width != 0
                        && mode.width <= i32::MAX as u32
                        && mode.height != 0
                        && mode.height <= i32::MAX as u32
                        && (1..=4).contains(&mode.bytes_per_pixel)
                        && mode.size <= isize::MAX as u64
                        && u64::from(mode.width) * u64::from(mode.bytes_per_pixel)
                            <= u64::from(mode.pitch)
                        && u64::from(mode.height) * u64::from(mode.pitch) <= mode.size
                    {
                        output.frame = Frame::Waiting(mode);
                    }
                }
                display::MAPPED if data.is_empty() => {
                    if let Frame::Mapping(mode) = output.frame {
                        output.frame = Frame::Ready(mode);
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    pub(crate) fn render(&mut self, dispatcher: &mut Dispatcher<Self>) -> Result<Option<Duration>> {
        if dispatcher.service()?.inbox.peek()?.is_some()
            || dispatcher.queue(PRESENTATION)?.peek()?.is_some()
            || dispatcher.queue(CONTROL)?.peek()?.is_some()
        {
            return Ok(None);
        }
        let now = monotonic()?;
        let mut deadline = None;
        let service = dispatcher.service()?;
        let replies = dispatcher.queue(PRESENTATION)?;
        let mut desks = self.desktops.lock();
        for (id, desktop) in &mut desks.sessions {
            deadline = desktop.recover(now, deadline);
            if core::mem::take(&mut desktop.redraw) {
                for output in self.outputs.values_mut() {
                    if output.session == Some(*id)
                        && let Frame::Presented(mode) = output.frame
                    {
                        output.frame = Frame::Ready(mode);
                    }
                }
            }
        }
        drop(desks);
        let mut windows = Vec::new();
        for output in self.outputs.values_mut() {
            if service.inbox.peek()?.is_some() || replies.peek()?.is_some() {
                break;
            }
            if let Frame::Waiting(mode) = output.frame {
                let view = View::reserve(mode.size as usize)?;
                let grant = [Grant::view(view.handle())];
                if Message::new(display::MAP, &output.token, &grant)?
                    .send(&output.presentation)
                    .is_ok()
                {
                    output.view = Some(Arc::new(view));
                    output.frame = Frame::Mapping(mode);
                }
                continue;
            }
            let Some(view) = &output.view else {
                continue;
            };
            let Frame::Ready(mode) = output.frame else {
                continue;
            };
            let (cursor, background) =
                {
                    let mut desks = self.desktops.lock();
                    let Some(desktop) = desks.desktop_mut(output.session) else {
                        continue;
                    };
                    let mut cursor = desktop.take_cursor(view, &mut output.drawn);
                    if let Some(cursor) = &mut cursor {
                        cursor.image = self.cursor_image.clone();
                        cursor.rect = desktop.cursor_bounds(cursor);
                    }
                    windows.extend(desktop.windows.iter().filter_map(|window| {
                        Some((window.bounds, window.bitmap.as_ref()?.clone()))
                    }));
                    (cursor, desktop.background.clone())
                };
            for rect in output.drawn.drain(..) {
                Paint::Clear.draw(view, &mode, rect, rect);
            }
            if let Some(bitmap) = background.as_deref() {
                let (bounds, scale) = bitmap.centered(&mode);
                Paint::Image(bitmap, scale).draw(view, &mode, bounds, bounds);
                output.drawn.push(bounds);
            }
            for (rect, bitmap) in windows.drain(..) {
                let rect = bitmap.window_bounds(rect);
                Paint::Image(&bitmap, bitmap.scale).draw(view, &mode, rect, rect);
                output.drawn.push(rect);
            }
            if let Some(cursor) = cursor {
                if let Some(rect) = cursor.rect {
                    Paint::Pointer(&cursor.image).draw(view, &mode, rect, rect);
                }
                let mut desks = self.desktops.lock();
                if let Some(desktop) = desks.desktop_mut(output.session) {
                    let moved = desktop.cursor_bounds(&cursor) != cursor.rect;
                    desktop.cursor = Some(cursor);
                    drop(desks);
                    if moved {
                        notify(&self.input_wake)?;
                    }
                }
            }
            fence(Ordering::SeqCst);
            output.frame = Frame::Presented(mode);
            let _ = Message::new(display::FRAME, &output.token, &[])?.send(&output.presentation);
        }
        Ok(deadline)
    }
}

impl Bitmap {
    pub(super) fn centered(&self, mode: &DisplayMode) -> (Bounds, usize) {
        let scale = self
            .scale
            .min(mode.width as usize / self.width)
            .min(mode.height as usize / self.height);
        let width = (self.width * scale) as u32;
        let height = (self.height * scale) as u32;
        let bounds = Bounds {
            x: ((mode.width - width) / 2) as i32,
            y: ((mode.height - height) / 2) as i32,
            width,
            height,
        };
        (bounds, scale)
    }

    pub(super) fn window_bounds(&self, mut rect: Bounds) -> Bounds {
        rect.width = rect.width.min((self.width * self.scale) as u32);
        rect.height = rect.height.min((self.height * self.scale) as u32);
        rect
    }
}

impl Paint<'_> {
    pub(super) fn draw(self, view: &View, mode: &DisplayMode, rect: Bounds, clip: Bounds) {
        let bpp = mode.bytes_per_pixel as usize;
        let left = rect.x.max(clip.x).max(0) as usize;
        let top = rect.y.max(clip.y).max(0) as usize;
        let right = rect
            .x
            .saturating_add_unsigned(rect.width)
            .min(clip.x.saturating_add_unsigned(clip.width))
            .clamp(0, mode.width as i32) as usize;
        let bottom = rect
            .y
            .saturating_add_unsigned(rect.height)
            .min(clip.y.saturating_add_unsigned(clip.height))
            .clamp(0, mode.height as i32) as usize;
        if left >= right || top >= bottom {
            return;
        }
        let channels = match mode.format {
            FORMAT_U8 => [0, bpp, bpp],
            format if format & FORMAT_CUSTOM != 0 => {
                let [blue, green, red, _] = format.to_le_bytes();
                [red as usize, green as usize, blue as usize]
            }
            _ => [0, 1, 2],
        };
        for y in top..bottom {
            let row = y * mode.pitch as usize;
            for x in left..right {
                let color = match self {
                    Self::Clear => [0; 3],
                    Self::Pointer(image) => {
                        let Some(gray) =
                            image.pixel((x as i32 - rect.x) as usize, (y as i32 - rect.y) as usize)
                        else {
                            continue;
                        };
                        [gray; 3]
                    }
                    Self::Image(image, scale) => {
                        let source_y = (y as i32 - rect.y) as usize / scale;
                        let source_x = (x as i32 - rect.x) as usize / scale;
                        [image.pixels[source_y * image.width + source_x]; 3]
                    }
                };
                let offset = row + x * bpp;
                for (channel, value) in channels.into_iter().zip(color) {
                    if channel < bpp {
                        unsafe { write_volatile(view.as_ptr().add(offset + channel), value) };
                    }
                }
            }
        }
    }
}
