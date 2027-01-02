use crate::DesktopManager;
use alloc::sync::Arc;
use core::time::Duration;
use user_api::Handle;
use user_api::io::Operation;
use user_rt::Dispatcher;
use user_std::graphics::{IOCTL_DISPLAY_CURSOR, cursor_bytes};
use user_std::input::CursorImage;
use user_std::service::Result;

pub(crate) struct Cursor {
    pub adapter: Handle,
    pub epoch: u64,
    pub scale: u32,
    pub sequence: u64,
    pub pending: bool,
    pub position: Option<(i32, i32)>,
    pub image: Option<Arc<CursorImage>>,
}

impl DesktopManager {
    pub(super) fn update_cursors(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        now: Duration,
    ) -> Result<Option<Duration>> {
        let mut deadline = None;
        self.cursors.retain(|id, cursor| {
            self.outputs
                .get(id)
                .is_some_and(|o| o.generation == cursor.epoch)
                || self
                    .seat
                    .as_ref()
                    .is_some_and(|seat| seat.token[8..] == cursor.epoch.to_le_bytes())
        });
        for (&id, cursor) in self.cursors.iter_mut().filter(|(_, c)| !c.pending) {
            let mut desks = self.desktops.lock();
            let position = self
                .seat
                .as_ref()
                .filter(|s| s.started)
                .and_then(|s| desks.desktop_mut(s.session))
                .filter(|d| d.seat.active && !d.exclusive())
                .and_then(|d| {
                    let (x, y) = d.seat.pointer;
                    if d.seat.fullscreen != 0 || d.topology.is_empty() {
                        return self
                            .seat
                            .as_ref()
                            .filter(|s| s.token[..8] == id.to_le_bytes())
                            .map(|_| (x, y));
                    }
                    let output = self.outputs.get(&id)?;
                    let bounds = d.topology.iter().find(|o| o.id == id)?.bounds;
                    let (x, y) = (
                        x.saturating_sub(bounds.x) as u32,
                        y.saturating_sub(bounds.y) as u32,
                    );
                    if x >= bounds.width || y >= bounds.height {
                        return None;
                    }
                    let physical = output.images.as_ref()?.image();
                    let x = if output.transform & 4 != 0 {
                        bounds.width - 1 - x
                    } else {
                        x
                    };
                    let (x, y, w, h) = match output.transform & 3 {
                        1 => (bounds.height - 1 - y, x, bounds.height, bounds.width),
                        2 => (
                            bounds.width - 1 - x,
                            bounds.height - 1 - y,
                            bounds.width,
                            bounds.height,
                        ),
                        3 => (y, bounds.width - 1 - x, bounds.height, bounds.width),
                        _ => (x, y, bounds.width, bounds.height),
                    };
                    Some((
                        (x as u64 * physical.width as u64 / w as u64) as i32,
                        (y as u64 * physical.height as u64 / h as u64) as i32,
                    ))
                });
            drop(desks);
            let scale = self.outputs.get(&id).map_or(1000, |output| output.scale);
            let shape = scale != cursor.scale
                || cursor
                    .image
                    .as_ref()
                    .is_none_or(|image| !Arc::ptr_eq(image, &self.cursor_image));
            if position != cursor.position || shape {
                let image = &self.cursor_image;
                let epoch = cursor.epoch;
                cursor.sequence += 1;
                let bytes = cursor_bytes(
                    epoch,
                    cursor.sequence,
                    position,
                    shape.then_some((image.as_ref(), scale)),
                )?;
                self.next_io += 1;
                let operation =
                    Operation::ioctl(&cursor.adapter, IOCTL_DISPLAY_CURSOR, &bytes, None)?;
                if dispatcher
                    .on_io(
                        self.next_io,
                        &self.display_domain,
                        operation,
                        move |manager, _, result| {
                            if let Some(cursor) =
                                manager.cursors.get_mut(&id).filter(|c| c.epoch == epoch)
                            {
                                cursor.pending = false;
                                if let Err(error) = result {
                                    user_std::log!("cursor update failed ({error})");
                                    manager.cursors.remove(&id);
                                }
                            }
                            Ok(())
                        },
                    )
                    .is_ok()
                {
                    cursor.pending = true;
                    cursor.position = position;
                    cursor.scale = scale;
                    cursor.image = Some(image.clone());
                } else {
                    deadline = Some(now + Duration::from_millis(2));
                }
            }
        }
        Ok(deadline)
    }
}
