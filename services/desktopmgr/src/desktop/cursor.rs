use super::Desktop;
use super::output::Paint;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use user_api::memory::View;
use user_api::user_types::device::display::DisplayMode;
use windward_protocol::window::Bounds;

use user_std::input::CursorImage;

pub(crate) struct Cursor {
    pub(super) image: Arc<CursorImage>,
    pub(super) view: Arc<View>,
    pub(super) mode: DisplayMode,
    pub(super) rect: Option<Bounds>,
    pub(super) interval: Duration,
    pub(super) next_frame: Duration,
}

impl Desktop {
    pub(crate) fn take_cursor(
        &mut self,
        view: &Arc<View>,
        drawn: &mut Vec<Bounds>,
    ) -> Option<Cursor> {
        let cursor = self
            .cursor
            .take_if(|cursor| Arc::ptr_eq(&cursor.view, view))?;
        if let Some(rect) = cursor.rect {
            drawn.push(rect);
        }
        Some(cursor)
    }

    pub(super) fn cursor_bounds(&self, cursor: &Cursor) -> Option<Bounds> {
        if !self.seat.active || self.exclusive() {
            return None;
        }
        Some(Bounds {
            x: self.seat.pointer.0,
            y: self.seat.pointer.1,
            width: cursor.image.width,
            height: cursor.image.height,
        })
    }

    pub(crate) fn update_cursor(&mut self, now: Duration) -> Option<Duration> {
        let next = self.cursor_bounds(self.cursor.as_ref()?);
        let cursor = self.cursor.as_mut()?;
        if next == cursor.rect {
            return None;
        }
        if next.is_some() && now < cursor.next_frame {
            return Some(cursor.next_frame);
        }
        let mode = &cursor.mode;
        let view = &cursor.view;
        if let Some(old) = cursor.rect {
            Paint::Clear.draw(view, mode, old, old);
            if let Some(image) = &self.background {
                let (rect, scale) = image.centered(mode);
                Paint::Image(image, scale).draw(view, mode, rect, old);
            }
            for window in &self.windows {
                if let Some(image) = &window.bitmap {
                    let rect = image.window_bounds(window.bounds);
                    Paint::Image(image, image.scale).draw(view, mode, rect, old);
                }
            }
        }
        if let Some(rect) = next {
            Paint::Pointer(&cursor.image).draw(view, mode, rect, rect);
            let due = cursor.next_frame.saturating_add(cursor.interval);
            cursor.next_frame = if due > now {
                due
            } else {
                now.saturating_add(cursor.interval)
            };
        }
        cursor.rect = next;
        fence(Ordering::SeqCst);
        None
    }
}
