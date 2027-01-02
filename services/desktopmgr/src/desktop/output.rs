use super::direct::Phase;
use super::surface::Image;
use super::{Bitmap, Cursor};
use crate::input::notify;
use crate::{CONTROL, DesktopManager, Frame, PRESENTATION};
use alloc::vec::Vec;
use core::time::Duration;
use user_api::io::Operation;
use user_api::message::{Message, MessageQueue};
use user_api::system::monotonic;

use user_api::object::ObjectRights;
use user_rt::Dispatcher;
use user_std::graphics::{
    DamageRect, IOCTL_DISPLAY_PRESENT, ImageDesc, Images, Present, present_bytes,
};
use user_std::object::Endpoint;
use user_std::service::Result;
use windward_protocol::display;
use windward_protocol::surface::PixelFormat;
use windward_protocol::window::{self, Bounds};

pub(super) enum Paint<'a> {
    Clear,
    Image(&'a Bitmap, usize),
    Window(&'a Image),
}

impl DesktopManager {
    pub(crate) fn presentation(
        &mut self,
        _dispatcher: &mut Dispatcher<Self>,
        replies: &mut MessageQueue,
    ) -> Result<()> {
        while let Some(mut message) = replies.receive()? {
            let desc = message.descriptor();
            if self.display_pid == 0
                || desc.sender != self.display_pid
                || desc.count
                    != match desc.kind {
                        display::START_INPUT => 1,
                        display::STREAM => 2,
                        _ => 0,
                    }
                || desc.flags != 0
            {
                continue;
            }
            let adapter = message.attachments[0].take();
            let section = message.attachments[1].take();
            let Some((token, data)) = message.payload().split_first_chunk::<16>() else {
                continue;
            };
            let id = u64::from_le_bytes(token[..8].try_into()?);
            if desc.kind == display::CHECK_CAPTURE && data.len() == 8 {
                let caller = u64::from_le_bytes(data.try_into()?);
                let active = self
                    .seat
                    .as_ref()
                    .filter(|seat| seat.started)
                    .and_then(|seat| seat.session);
                let session = self
                    .outputs
                    .get(&id)
                    .filter(|o| o.token == *token)
                    .and_then(|o| o.session)
                    .or_else(|| {
                        self.seat
                            .as_ref()
                            .filter(|seat| seat.token == *token)
                            .and_then(|seat| seat.session)
                    });
                let allowed = active == session
                    && session.is_some_and(|s| {
                        self.desktops.lock().sessions.get(&s).is_some_and(|d| {
                            d.manager == caller && caller != 0 && d.notice.is_none()
                        })
                    });
                let mut response = message.payload().to_vec();
                response.extend_from_slice(&u64::from(allowed).to_le_bytes());
                if let Ok(endpoint) = Endpoint::DisplayPresentation.open(0) {
                    let _ = Message::new(display::CAPTURE_RESULT, &response, &[])?.send(&endpoint);
                }
                continue;
            }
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
                if data.len() != 9 || binding.started {
                    continue;
                }
                let width = u32::from_le_bytes(data[..4].try_into()?);
                let height = u32::from_le_bytes(data[4..8].try_into()?);
                if !(1..=i32::MAX as u32).contains(&width)
                    || !(1..=i32::MAX as u32).contains(&height)
                {
                    continue;
                }
                if binding.fullscreen == 0 && !self.outputs.get(&id).is_some_and(|output|
                    output.token == *token && output.session == binding.session &&
                    matches!(output.frame,Frame::Presented(mode) if (mode.width,mode.height)==(width,height))) {continue;}
                let Some(adapter) = adapter else {
                    continue;
                };
                let mut desks = self.desktops.lock();
                let Some(desktop) = desks.desktop_mut(binding.session) else {
                    continue;
                };
                if binding.fullscreen != 0 {
                    let Some(direct) = desktop.direct.as_mut().filter(|d| {
                        d.owner == binding.fullscreen
                            && d.output == id
                            && d.phase == Phase::Starting
                    }) else {
                        continue;
                    };
                    direct.phase = Phase::Active;
                    direct.deadline = Duration::MAX;
                }
                if binding.fullscreen != 0 && data[8] == 0 {
                    self.cursors.insert(
                        id,
                        Cursor {
                            adapter,
                            epoch: u64::from_le_bytes(token[8..].try_into()?),
                            position: None,
                            scale: 1000,
                            sequence: 0,
                            pending: false,
                            image: None,
                        },
                    );
                }
                let max = ((width - 1) as i32, (height - 1) as i32);
                desktop.seat.pointer = if desktop.seat.pointer_max == (0, 0) {
                    ((width / 2) as i32, (height / 2) as i32)
                } else {
                    let (x, y) = desktop.seat.pointer;
                    (x.min(max.0), y.min(max.1))
                };
                desktop.seat.pointer_max = max;
                desktop.changed();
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
                    if desc.kind == display::STOP {
                        let _ = Message::new(display::STOPPED, &output.token, &[])?
                            .send(&output.presentation);
                    }
                    self.outputs.remove(&id);
                }
                display::LAYER_RESULT if output.layers_pending && matches!(data, [0] | [1]) => {
                    output.layers_pending = false;
                    output.layers_disabled = data == [0] && output.requested.is_some();
                    output.overlay = if data == [1] { output.requested } else { None };
                    if let Some(images) = &output.images {
                        let mode = output.logical.unwrap_or(images.image());
                        output.damage.reset(mode.width, mode.height);
                    }
                }
                display::STREAM if matches!(output.frame, Frame::Connecting) => {
                    let (Some(adapter), Some(section)) = (adapter, section) else {
                        continue;
                    };
                    let (images, refresh) = Images::receive(data, section)?;
                    if !matches!(images.slots(), 2 | 3) {
                        continue;
                    }
                    output.refresh = refresh;
                    output.frame = Frame::Ready(images.image());
                    output.images = Some(images);
                    self.cursors.insert(
                        id,
                        Cursor {
                            adapter: adapter.duplicate(ObjectRights::SUBMIT)?,
                            epoch: output.generation,
                            position: None,
                            scale: 1000,
                            sequence: 0,
                            pending: false,
                            image: None,
                        },
                    );
                    output.adapter = Some(adapter);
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
        let mut desks = self.desktops.lock();
        for (session, desktop) in &mut desks.sessions {
            let mut left = 0i32;
            let mut height = 0;
            let mut topology = Vec::new();
            for (&id, output) in self
                .outputs
                .iter_mut()
                .filter(|(_, o)| o.session == Some(*session))
            {
                let (Frame::Ready(mode) | Frame::Presented(mode)) = output.frame else {
                    continue;
                };
                let mode = output.logical.unwrap_or(mode);
                let (x, y) = output.placement.unwrap_or((left, 0));
                if output.damage.origin != x || output.damage.top != y {
                    output.damage.origin = x;
                    output.damage.top = y;
                    output.damage.reset(mode.width, mode.height);
                }
                let bounds = Bounds {
                    x,
                    y,
                    width: mode.width,
                    height: mode.height,
                };
                let mut work_area = bounds;
                for w in desktop.windows.iter().filter(|w| !w.minimized) {
                    if let window::WindowRole::Panel {
                        edge,
                        exclusive: true,
                    } = w.role
                        && let Some(panel) = w.bounds.intersection(work_area)
                    {
                        match edge {
                            window::Edge::Top | window::Edge::Bottom => {
                                let delta = panel.height.min(work_area.height / 2);
                                work_area.height -= delta;
                                if edge == window::Edge::Top {
                                    work_area.y += delta as i32;
                                }
                            }
                            window::Edge::Left | window::Edge::Right => {
                                let delta = panel.width.min(work_area.width / 2);
                                work_area.width -= delta;
                                if edge == window::Edge::Left {
                                    work_area.x += delta as i32;
                                }
                            }
                        }
                    }
                }
                topology.push(window::Output {
                    id,
                    generation: output.generation,
                    bounds,
                    work_area,
                    refresh_millihertz: output.refresh,
                    scale_milli: output.scale,
                    transform: output.transform,
                });
                left = left.max(x.saturating_add_unsigned(mode.width));
                height = height.max(y.saturating_add_unsigned(mode.height));
            }
            if desktop.seat.active && desktop.seat.fullscreen == 0 && left > 0 {
                desktop.seat.pointer_max = (left - 1, height - 1);
                let (x, y) = desktop.seat.pointer;
                desktop.seat.pointer = (x.min(left - 1), y.min(height - 1));
            }
            if desktop.topology != topology {
                desktop.topology = topology;
                desktop.changed();
            }
        }
        drop(desks);
        let mut deadline = self.update_cursors(dispatcher, now)?;
        let mut desks = self.desktops.lock();
        for (id, desktop) in &mut desks.sessions {
            deadline = desktop.recover(now, deadline);
            if desktop.publish() {
                let retry = now + Duration::from_millis(32);
                deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
            }
            let rate = self
                .outputs
                .values()
                .filter(|o| o.session == Some(*id))
                .filter_map(|o| match o.frame {
                    Frame::Ready(_) | Frame::Presented(_) => {
                        Some(if o.refresh == 0 { 60_000 } else { o.refresh })
                    }
                    _ => None,
                })
                .max();
            let due = now >= desktop.next_sample && rate.is_some();
            let mut tick = false;
            let mut sampled = false;
            let mut retired = false;
            for window in &mut desktop.windows {
                let placement = desktop
                    .topology
                    .iter()
                    .filter_map(|output| {
                        let overlap = output.bounds.intersection(window.bounds)?;
                        Some((u64::from(overlap.width) * u64::from(overlap.height), output))
                    })
                    .max_by_key(|(area, _)| *area)
                    .map(|(_, output)| output);
                let visible = !window.minimized && placement.is_some();
                if visible && (due || window.buffers.immediate()) && window.buffers.needs_tick() {
                    sampled = true;
                    let first = window.buffers.image().is_none();
                    if let Some(rect) = window.buffers.update() {
                        desktop.redraw |= first;
                        let rect = Bounds {
                            x: window.bounds.x.saturating_add(rect.x),
                            y: window.bounds.y.saturating_add(rect.y),
                            ..rect
                        };
                        for output in self.outputs.values_mut().filter(|o| o.session == Some(*id)) {
                            output.damage.mark(Bounds {
                                x: rect.x.saturating_sub(output.damage.origin),
                                y: rect.y.saturating_sub(output.damage.top),
                                ..rect
                            });
                        }
                    }
                }
                let suspend = desktop
                    .direct
                    .as_ref()
                    .is_some_and(|d| d.window == window.id);
                if window.buffers.drive(
                    window.id,
                    window.bounds,
                    &window.events,
                    suspend || window.retiring,
                    due && visible,
                    placement,
                ) {
                    let retry = now + Duration::from_millis(10);
                    deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
                }
                tick |= visible && window.buffers.needs_tick();
                retired |= window.retiring && window.buffers.suspended();
            }
            if retired {
                desktop
                    .windows
                    .retain(|w| !w.retiring || !w.buffers.suspended());
                desktop.changed();
                deadline = Some(now);
            }
            if let Some(at) = desktop.switch_writer(id.get(), now) {
                deadline = Some(deadline.map_or(at, |d| d.min(at)));
            }
            if let Some(rate) = rate {
                if sampled {
                    desktop.next_sample =
                        now + Duration::from_nanos(1_000_000_000_000u64.div_ceil(u64::from(rate)));
                }
                if tick {
                    deadline =
                        Some(deadline.map_or(desktop.next_sample, |d| d.min(desktop.next_sample)));
                }
            }
            if core::mem::take(&mut desktop.redraw) {
                for output in self.outputs.values_mut().filter(|o| o.session == Some(*id)) {
                    output.damage.layout(desktop);
                }
            }
        }
        drop(desks);
        self.compose(dispatcher, now, deadline)
    }

    fn compose(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        now: Duration,
        mut deadline: Option<Duration>,
    ) -> Result<Option<Duration>> {
        let mut windows = Vec::new();
        for (&id, output) in &mut self.outputs {
            if dispatcher.service()?.inbox.peek()?.is_some()
                || dispatcher.queue(PRESENTATION)?.peek()?.is_some()
            {
                break;
            }
            if output.pending || output.layers_pending {
                continue;
            }
            let (Some(images), Some(adapter)) = (&output.images, &output.adapter) else {
                continue;
            };
            let mode = match output.frame {
                Frame::Ready(mode) => {
                    let mode = output.logical.unwrap_or(mode);
                    output.damage.reset(mode.width, mode.height);
                    for stale in &mut output.stale {
                        stale.reset(mode.width, mode.height);
                    }
                    mode
                }
                Frame::Presented(mode) if output.damage.pending() => output.logical.unwrap_or(mode),
                _ => continue,
            };
            let mut feedback = Vec::new();
            let (background, notice) = {
                let mut desks = self.desktops.lock();
                let Some(desktop) = desks.desktop_mut(output.session) else {
                    continue;
                };
                if matches!(output.frame, Frame::Ready(_)) {
                    output.damage.layout(desktop);
                }
                for window in desktop.windows.iter_mut().filter(|w| !w.minimized) {
                    if window
                        .bounds
                        .intersection(Bounds {
                            x: output.damage.origin,
                            y: output.damage.top,
                            width: mode.width,
                            height: mode.height,
                        })
                        .is_some()
                        && let Some(paint) = window.buffers.unsent
                    {
                        feedback.push((window.id, paint));
                    }
                }
                windows.extend(desktop.windows.iter().filter(|w| !w.minimized).filter_map(
                    |window| {
                        Some((
                            Bounds {
                                x: window.bounds.x.saturating_sub(output.damage.origin),
                                y: window.bounds.y.saturating_sub(output.damage.top),
                                ..window.bounds
                            },
                            window.buffers.image()?.clone(),
                        ))
                    },
                ));
                (desktop.background.clone(), desktop.notice.clone())
            };
            if images.slots() == 3 && !output.layers_disabled {
                let candidate = windows.last().and_then(|(rect, image)| {
                    let extent = image.layout.extent;
                    (output.logical.is_none()
                        && notice.is_none()
                        && image.layout.desc.format == PixelFormat::Xrgb8888
                        && rect.width == extent.width
                        && rect.height == extent.height
                        && rect.width <= mode.width
                        && rect.height <= mode.height
                        && rect
                            .intersection(Bounds {
                                x: 0,
                                y: 0,
                                width: mode.width,
                                height: mode.height,
                            })
                            .is_some())
                    .then_some(*rect)
                });
                if output.overlay != candidate {
                    let mut data = output.token.to_vec();
                    data.extend_from_slice(
                        &candidate
                            .unwrap_or(Bounds {
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            })
                            .to_le_bytes(),
                    );
                    if Message::new(display::LAYERS, &data, &[])?
                        .try_send(&output.presentation)
                        .is_ok()
                    {
                        output.layers_pending = true;
                        output.requested = candidate;
                    } else {
                        let retry = now + Duration::from_millis(5);
                        deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
                    }
                    windows.clear();
                    continue;
                }
            }
            let overlay = output.overlay.and_then(|_| windows.pop());
            let mut damage = Vec::<DamageRect>::new();
            output.damage.draw(|clip| {
                if let Some((rect, image)) = &overlay
                    && let Some(overlap) = clip.intersection(*rect)
                {
                    let local = Bounds {
                        x: overlap.x.saturating_sub(rect.x),
                        y: overlap.y.saturating_sub(rect.y),
                        ..overlap
                    };
                    Paint::Window(image).draw(images.ptr(2), &mode, image.layout.extent, local);
                }
                for stale in &mut output.stale {
                    stale.mark(clip);
                }
                if let Some(last) = damage.last_mut()
                    && last.y == clip.y as u32
                    && last.x + last.width == clip.x as u32
                    && last.height == clip.height
                {
                    last.width += clip.width;
                } else {
                    damage.push(DamageRect {
                        x: clip.x as u32,
                        y: clip.y as u32,
                        width: clip.width,
                        height: clip.height,
                    });
                }
            });
            let slot = (output.sequence % 2) as u32;
            let view = if output.logical.is_some() {
                output.scratch.as_mut_ptr().cast()
            } else {
                images.ptr(slot)
            };
            output.stale[slot as usize].draw(|clip| {
                let first = windows.iter().rposition(|(rect, image)| {
                    image.layout.desc.format == PixelFormat::Xrgb8888
                        && rect.width <= image.layout.extent.width
                        && rect.height <= image.layout.extent.height
                        && rect.intersection(clip) == Some(clip)
                });
                if first.is_none() {
                    Paint::Clear.draw(view, &mode, clip, clip);
                    if let Some(bitmap) = background.as_deref() {
                        let (bounds, scale) = bitmap.centered(&mode);
                        Paint::Image(bitmap, scale).draw(view, &mode, bounds, clip);
                    }
                }
                for (rect, image) in &windows[first.unwrap_or(0)..] {
                    Paint::Window(image).draw(view, &mode, *rect, clip);
                }
                if let Some((_, image)) = &notice {
                    let (rect, scale) = image.notice_bounds(&mode);
                    Paint::Image(image, scale).draw(view, &mode, rect, clip);
                }
            });
            windows.clear();
            if output.logical.is_some() {
                let physical = images.image();
                let (w, h) = (mode.width, mode.height);
                let dst = images.ptr(slot).cast::<u32>();
                for y in 0..physical.height {
                    for x in 0..physical.width {
                        let sx = |n: u32| (x as u64 * n as u64 / physical.width as u64) as u32;
                        let sy = |n: u32| (y as u64 * n as u64 / physical.height as u64) as u32;
                        let (u, v) = match output.transform & 3 {
                            1 => (sy(w), h - 1 - sx(h)),
                            2 => (w - 1 - sx(w), h - 1 - sy(h)),
                            3 => (w - 1 - sy(w), sx(h)),
                            _ => (sx(w), sy(h)),
                        };
                        let u = if output.transform & 4 != 0 {
                            w - 1 - u
                        } else {
                            u
                        };
                        let pixel =
                            output.scratch[v as usize * (mode.pitch as usize / 4) + u as usize];
                        unsafe {
                            dst.add(y as usize * (physical.pitch as usize / 4) + x as usize)
                                .write(pixel);
                        }
                    }
                }
                damage.clear();
            }
            let mode = images.image();
            output.sequence += 1;
            let token = output.token;
            let epoch = u64::from_le_bytes(token[8..].try_into()?);
            let bytes = present_bytes(
                Present {
                    epoch,
                    sequence: output.sequence,
                    slot,
                    ..Present::default()
                },
                &damage,
            );
            self.next_io += 1;
            let op = Operation::ioctl(adapter, IOCTL_DISPLAY_PRESENT, &bytes, None)?;
            let submitted = feedback.clone();
            if dispatcher
                .on_io(
                    self.next_io,
                    &self.display_domain,
                    op,
                    move |manager, _, result| {
                        let Some(output) =
                            manager.outputs.get_mut(&id).filter(|o| o.token == token)
                        else {
                            return Ok(());
                        };
                        output.pending = false;
                        if !submitted.is_empty()
                            && let Some(desktop) =
                                manager.desktops.lock().desktop_mut(output.session)
                        {
                            let timestamp = monotonic()?.as_nanos() as u64;
                            for &(window, paint) in &submitted {
                                if let Some(w) = desktop.window(window) {
                                    let event = if result.is_ok() {
                                        window::Event::Presented(paint)
                                    } else {
                                        window::Event::PresentationFailed(paint)
                                    };
                                    w.buffers.feedback.push_back((event, timestamp));
                                }
                            }
                        }
                        if let Err(error) = result {
                            user_std::log!("display {id} submission failed ({error})");
                            let logical = output.logical.unwrap_or(mode);
                            output.damage.reset(logical.width, logical.height);
                        } else if matches!(output.frame, Frame::Ready(_)) {
                            if Message::new(display::FIRST_PRESENT, &token, &[])?
                                .send(&output.presentation)
                                .is_ok()
                            {
                                output.frame = Frame::Presented(mode);
                            }
                        }
                        Ok(())
                    },
                )
                .is_ok()
            {
                output.pending = true;
                if !feedback.is_empty()
                    && let Some(desktop) = self.desktops.lock().desktop_mut(output.session)
                {
                    for (id, _) in feedback {
                        if let Some(w) = desktop.window(id) {
                            w.buffers.unsent = None;
                        }
                    }
                }
            } else {
                let logical = output.logical.unwrap_or(mode);
                output.damage.reset(logical.width, logical.height);
                let retry = now + Duration::from_millis(2);
                deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
            }
        }
        Ok(deadline)
    }
}

impl Bitmap {
    pub(super) fn notice_bounds(&self, mode: &ImageDesc) -> (Bounds, usize) {
        let (mut rect, scale) = self.centered(mode);
        rect.y = 0;
        (rect, scale)
    }

    pub(super) fn centered(&self, mode: &ImageDesc) -> (Bounds, usize) {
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
}

impl Paint<'_> {
    pub(super) fn draw(self, view: *mut u8, mode: &ImageDesc, rect: Bounds, clip: Bounds) {
        let mut rect = rect;
        if let Self::Window(image) = self {
            rect.width = rect.width.min(image.layout.extent.width);
            rect.height = rect.height.min(image.layout.extent.height);
        }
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
        for y in top..bottom {
            let row = y * mode.pitch as usize;
            for x in left..right {
                let color = match self {
                    Self::Clear => 0,
                    Self::Window(image) => {
                        let pixel = image.pixel(
                            (x as i32).abs_diff(rect.x) as usize,
                            (y as i32).abs_diff(rect.y) as usize,
                        );
                        if image.layout.desc.format == PixelFormat::Argb8888 {
                            let bg = unsafe { view.add(row).cast::<u32>().add(x).read() };
                            let alpha = 255 - (pixel >> 24);
                            let channel = |shift: u32| {
                                (((pixel >> shift) & 255)
                                    + (((bg >> shift) & 255) * alpha + 127) / 255)
                                    .min(255)
                                    << shift
                            };
                            channel(0) | channel(8) | channel(16)
                        } else {
                            pixel
                        }
                    }
                    Self::Image(image, scale) => {
                        let source_y = (y as i32 - rect.y) as usize / scale;
                        let source_x = (x as i32 - rect.x) as usize / scale;
                        image.pixels[source_y * image.width + source_x]
                    }
                };
                unsafe {
                    view.add(row).cast::<u32>().add(x).write(color);
                }
            }
        }
    }
}
