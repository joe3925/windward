use super::TIMEOUT;
use crate::graphics::{DamageRect, Images, Presentation};
use crate::ipc::words;
use crate::service;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ptr::copy_nonoverlapping;
use core::slice;
use core::sync::atomic::{Ordering, fence};
use user_api::memory::{Protection, Section, View};
use user_api::message::{Grant, Message};
use user_api::system::monotonic;
use user_api::user_types::status::{CommonErr, MsgErr, SyscallError};
use user_api::{Error, Handle, thread};
use windward_protocol::surface::{
    self, Access, Layout, MAX_RECTS, PixelFormat, Publication, SwapchainDesc,
};
use windward_protocol::window::{Bounds, Event};

fn control(manager: &Handle, message: Message<'_>) -> Result<(), Error> {
    let mut deadline = None;
    loop {
        match message.send(manager) {
            Err(error @ Error::Syscall(SyscallError::Message(MsgErr::QueueFull, _))) => {
                let now = monotonic()?;
                if now >= *deadline.get_or_insert(now + TIMEOUT) {
                    return Err(error);
                }
                thread::yield_now()?;
            }
            result => return result,
        }
    }
}

pub struct SingleBuffer;
pub struct DoubleBuffer;

pub enum PresentError<T> {
    Retry(T),
    Failed(Error),
}

struct Mapping {
    generation: u64,
    layout: Layout,
    views: Vec<View>,
    _sections: Vec<Section>,
    previous: Option<usize>,
    refresh: u32,
    scale_milli: u32,
    transform: u32,
    available: bool,
    first: bool,
    prepared: Option<[u64; 4]>,
}

pub(super) struct Direct {
    pub images: Images,
    pub stream: Presentation,
    pub first: bool,
    pub layout: Layout,
    pub refresh: u32,
}

#[derive(Default)]
pub(super) struct Buffers {
    pub direct: Option<Direct>,
    pub completion_time: u64,
    mapping: Option<Mapping>,
    pub cancel: Option<[u64; 4]>,
    pub dirty: Option<Bounds>,
}

#[must_use]
pub struct Surface<'a, Mode> {
    manager: &'a Handle,
    pixels: *mut u8,
    layout: Layout,
    pub redraw: Bounds,
    pub generation: u64,
    pub refresh_millihertz: u32,
    pub scale_milli: u32,
    pub transform: u32,
    direct: Option<(&'a mut Presentation, u32)>,
    first: &'a mut bool,
    access: Option<Access<'a>>,
    grant: Option<[u64; 4]>,
    cancel: &'a mut Option<[u64; 4]>,
    mode: PhantomData<Mode>,
}

impl<M> Surface<'_, M> {
    pub fn extent(&self) -> Bounds {
        self.layout.extent
    }

    pub fn pitch(&self) -> usize {
        self.layout.pitch
    }

    pub fn format(&self) -> PixelFormat {
        self.layout.desc.format
    }

    pub fn rows_mut(&mut self) -> impl ExactSizeIterator<Item = &mut [u32]> {
        let width = self.layout.extent.width as usize;
        let pitch = self.pitch() / 4;
        self.pixels_mut()
            .chunks_exact_mut(pitch)
            .map(move |row| &mut row[..width])
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { slice::from_raw_parts_mut(self.pixels.cast(), self.layout.bytes / 4) }
    }
}

impl Surface<'_, SingleBuffer> {
    pub fn present(self) -> Result<(), Error> {
        let extent = self.layout.extent;
        self.present_rect(extent)
    }

    pub fn present_rect(mut self, rect: Bounds) -> Result<(), Error> {
        if self.layout.extent.intersection(rect) != Some(rect) {
            return Err(Error::InvalidArgument);
        }
        let dirty = if *self.first {
            self.layout.extent
        } else {
            rect
        };
        if let Some((stream, slot)) = &mut self.direct {
            stream.present(
                *slot,
                &[DamageRect {
                    x: dirty.x as u32,
                    y: dirty.y as u32,
                    width: dirty.width,
                    height: dirty.height,
                }],
            )?;
        } else {
            self.access.as_ref().unwrap().publish(dirty);
        }
        *self.first = false;
        Ok(())
    }
}

impl Surface<'_, DoubleBuffer> {
    pub fn present(self) -> Result<u64, PresentError<Self>> {
        let extent = self.layout.extent;
        self.present_rect(extent)
    }

    pub fn present_rect(self, rect: Bounds) -> Result<u64, PresentError<Self>> {
        self.present_rects(&[rect])
    }

    pub fn present_rects(mut self, rects: &[Bounds]) -> Result<u64, PresentError<Self>> {
        if rects.is_empty()
            || rects.len() > MAX_RECTS
            || rects
                .iter()
                .any(|rect| self.layout.extent.intersection(*rect) != Some(*rect))
        {
            return Err(PresentError::Failed(Error::InvalidArgument));
        }
        let full = [self.layout.extent];
        let rects = if *self.first || self.layout.desc.discard {
            &full[..]
        } else {
            rects
        };
        let result = if let Some((stream, slot)) = &mut self.direct {
            let damage: Vec<_> = rects
                .iter()
                .map(|rect| DamageRect {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    width: rect.width,
                    height: rect.height,
                })
                .collect();
            stream.present(*slot, &damage).map(|id| id | (1 << 63))
        } else {
            let grant = self.grant.unwrap();
            let mut data = grant.map(u64::to_le_bytes).as_flattened().to_vec();
            for rect in rects {
                data.extend_from_slice(&rect.to_le_bytes());
            }
            fence(Ordering::Release);
            Message::new(surface::COMPLETE, &data, &[])
                .and_then(|m| m.try_send(self.manager))
                .map(|_| grant[3])
        };
        match result {
            Ok(id) => {
                self.grant = None;
                *self.first = false;
                Ok(id)
            }
            Err(Error::Syscall(
                SyscallError::Message(MsgErr::QueueFull, _)
                | SyscallError::Common(CommonErr::ResourceExhausted, _),
            )) => Err(PresentError::Retry(self)),
            Err(error) => Err(PresentError::Failed(error)),
        }
    }
}

impl<M> Drop for Surface<'_, M> {
    fn drop(&mut self) {
        if let Some(grant) = self.grant.take() {
            let data = grant.map(u64::to_le_bytes);
            if Message::new(surface::CANCEL, data.as_flattened(), &[])
                .and_then(|m| m.try_send(self.manager))
                .is_err()
            {
                *self.cancel = Some(grant);
            }
        }
    }
}

pub(super) fn cancel(manager: &Handle, pending: &mut Option<[u64; 4]>) -> Result<(), Error> {
    if let Some(grant) = pending {
        let data = grant.map(u64::to_le_bytes);
        control(
            manager,
            Message::new(surface::CANCEL, data.as_flattened(), &[])?,
        )?;
        *pending = None;
    }
    Ok(())
}

impl Buffers {
    pub fn ready(&self) -> bool {
        self.direct.as_ref().is_some_and(|d| !d.stream.pending)
            || self.mapping.as_ref().is_some_and(|m| m.prepared.is_some())
    }

    fn direct<'a, M>(&'a mut self, manager: &'a Handle) -> Option<Surface<'a, M>> {
        let direct = self.direct.as_mut().filter(|d| !d.stream.pending)?;
        let slot = (direct.stream.sequence % direct.images.slots as u64) as u32;
        let pixels = direct.images.ptr(slot);
        if !direct.first && !direct.layout.desc.discard && direct.images.slots > 1 {
            let previous = (slot + direct.images.slots - 1) % direct.images.slots;
            unsafe {
                copy_nonoverlapping(direct.images.ptr(previous), pixels, direct.layout.bytes);
            }
        }
        Some(Surface {
            manager,
            pixels,
            layout: direct.layout,
            first: &mut direct.first,
            redraw: self.dirty.take().unwrap_or(direct.layout.extent),
            generation: direct.stream.epoch,
            refresh_millihertz: direct.refresh,
            scale_milli: 1000,
            transform: 0,
            direct: Some((&mut direct.stream, slot)),
            access: None,
            grant: None,
            cancel: &mut self.cancel,
            mode: PhantomData,
        })
    }

    pub fn single<'a>(
        &'a mut self,
        manager: &'a Handle,
    ) -> service::Result<Surface<'a, SingleBuffer>> {
        if self.direct.is_some() {
            return self
                .direct(manager)
                .ok_or_else(|| Error::InvalidArgument.into());
        }
        let mapping = self
            .mapping
            .as_mut()
            .filter(|m| m.available && m.layout.desc.buffers == 1)
            .ok_or("single-buffered surface unavailable")?;
        let state = unsafe { &*mapping.views[1].as_ptr().cast::<Publication>() };
        let access = loop {
            if let Some(guard) = state.try_write() {
                break guard;
            }
            let _ = thread::yield_now();
        };
        Ok(Surface {
            manager,
            pixels: mapping.views[0].as_ptr(),
            layout: mapping.layout,
            direct: None,
            generation: mapping.generation,
            refresh_millihertz: mapping.refresh,
            scale_milli: mapping.scale_milli,
            transform: mapping.transform,
            redraw: self.dirty.take().unwrap_or(mapping.layout.extent),
            first: &mut mapping.first,
            access: Some(access),
            grant: None,
            cancel: &mut self.cancel,
            mode: PhantomData,
        })
    }

    pub fn double<'a>(&'a mut self, manager: &'a Handle) -> Option<Surface<'a, DoubleBuffer>> {
        if self.direct.is_some() {
            return self.direct(manager);
        }
        let mapping = self.mapping.as_mut()?;
        let grant = mapping.prepared.take()?;
        let pixels = mapping.views[grant[2] as usize].as_ptr();
        if let Some(previous) = mapping.previous
            && !mapping.layout.desc.discard
        {
            unsafe {
                copy_nonoverlapping(
                    mapping.views[previous].as_ptr(),
                    pixels,
                    mapping.layout.bytes,
                );
            }
        }
        Some(Surface {
            manager,
            pixels,
            layout: mapping.layout,
            direct: None,
            generation: mapping.generation,
            refresh_millihertz: mapping.refresh,
            scale_milli: mapping.scale_milli,
            transform: mapping.transform,
            redraw: self.dirty.take().unwrap_or(mapping.layout.extent),
            first: &mut mapping.first,
            access: None,
            grant: Some(grant),
            cancel: &mut self.cancel,
            mode: PhantomData,
        })
    }

    pub fn receive(
        &mut self,
        manager: &Handle,
        id: u64,
        kind: u32,
        data: &[u8],
    ) -> service::Result<Option<Event>> {
        let (header, body) = data.split_first_chunk::<16>().ok_or(Error::InvalidData)?;
        let [target, generation] = words(header).ok_or(Error::InvalidData)?;
        if target != id || generation == 0 {
            return Err(Error::InvalidData.into());
        }
        if kind == surface::OFFER {
            let [width, height, settings, pitch, bytes] = words(body).ok_or(Error::InvalidData)?;
            let desc = SwapchainDesc::decode(settings).ok_or(Error::InvalidData)?;
            let mut layout = Layout::new(width.try_into()?, height.try_into()?, desc)
                .ok_or(Error::InvalidData)?;
            if pitch % 4 != 0
                || pitch < width * 4
                || pitch.checked_mul(height) != Some(bytes)
                || bytes > surface::MAX_BYTES as u64
            {
                return Err(Error::InvalidData.into());
            }
            layout.pitch = pitch as usize;
            layout.bytes = bytes as usize;
            let mapped = (0..desc.buffers.max(2) as usize)
                .map(|slot| {
                    let bytes = layout.view_bytes(slot);
                    let view = View::reserve(bytes)?;
                    let section = Section::new(bytes)?;
                    if section.map(view.handle(), Protection::ReadWrite)? < bytes {
                        return Err(Error::InvalidData);
                    }
                    Ok((view, section))
                })
                .collect::<Result<Vec<_>, Error>>();
            let Ok(pages) = mapped else {
                control(manager, Message::new(surface::FAILED, header, &[])?)?;
                return Ok(Some(Event::SurfaceFailed));
            };
            let (views, sections): (Vec<_>, Vec<_>) = pages.into_iter().unzip();
            let grants: Vec<_> = sections
                .iter()
                .map(|section| Grant::view(section.handle()))
                .collect();
            control(manager, Message::new(surface::MAP, header, &grants)?)?;
            self.mapping = Some(Mapping {
                generation,
                layout,
                views,
                _sections: sections,
                previous: None,
                refresh: 0,
                scale_milli: 1000,
                transform: 0,
                available: false,
                first: true,
                prepared: None,
            });
            return Ok(None);
        }
        if kind == surface::REVOKE || kind == surface::FAILED {
            if self
                .mapping
                .as_ref()
                .is_some_and(|m| m.generation == generation)
            {
                self.mapping = None;
                self.dirty = None;
                self.cancel = None;
            }
            if kind == surface::REVOKE {
                control(manager, Message::new(surface::RELEASED, header, &[])?)?;
                return Ok(Some(Event::SurfaceRevoked));
            }
            return Ok(Some(Event::SurfaceFailed));
        }
        let Some(mapping) = self.mapping.as_mut().filter(|m| m.generation == generation) else {
            return Ok(None);
        };
        match kind {
            surface::AVAILABLE => {
                let [rate, scale, transform] = words(body).ok_or(Error::InvalidData)?;
                if scale == 0 {
                    return Err(Error::InvalidData.into());
                }
                mapping.refresh = rate.try_into()?;
                mapping.scale_milli = scale.try_into()?;
                mapping.transform = transform.try_into()?;
                mapping.available = true;
                self.dirty = Some(mapping.layout.extent);
                Ok(Some(Event::SurfaceAvailable))
            }
            surface::PREPARE if mapping.available && mapping.layout.desc.buffers > 1 => {
                let [slot, paint, previous] = words(body).ok_or(Error::InvalidData)?;
                if slot >= mapping.views.len() as u64
                    || (previous != u64::MAX
                        && (previous == slot || previous >= mapping.views.len() as u64))
                    || paint == 0
                    || mapping.prepared.is_some()
                {
                    return Err(Error::InvalidData.into());
                }
                mapping.previous = (previous != u64::MAX).then_some(previous as usize);
                mapping.prepared = Some([id, generation, slot, paint]);
                Ok(Some(Event::Prepare))
            }
            surface::FEEDBACK => {
                let (bytes, time) = body.split_first_chunk().ok_or(Error::InvalidData)?;
                self.completion_time = u64::from_le_bytes(time.try_into()?);
                Ok(Some(
                    Event::from_le_bytes(*bytes).ok_or(Error::InvalidData)?,
                ))
            }
            surface::PAINT if mapping.available => {
                let rect = Bounds::from_le_bytes(body.try_into()?);
                self.dirty = Some(self.dirty.map_or(rect, |old| old.union(rect)));
                Ok(Some(Event::Paint))
            }
            _ => Err(Error::InvalidData.into()),
        }
    }
}
