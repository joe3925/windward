use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::read_volatile;
use core::sync::atomic::{Ordering, fence};
use user_api::memory::{Protection, Section, View};
use user_api::message::Message;
use user_api::{Error, Handle};
use user_std::ipc::words;
use windward_protocol::surface::{
    self, Layout, MAX_RECTS, PresentPolicy, Publication, SwapchainDesc,
};
use windward_protocol::window::{Bounds, Event, Output};

pub(super) struct Pages {
    view: View,
    _section: Section,
}

impl Pages {
    fn map(bytes: usize, handle: Handle, access: Protection) -> Result<Self, Error> {
        let section = Section::from_handle(handle);
        let view = View::reserve(bytes)?;
        if section.map(view.handle(), access)? < bytes {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            view,
            _section: section,
        })
    }
}

pub(super) enum Pixels {
    Shared(Pages),
    Cached(Vec<u32>),
}

#[derive(Clone)]
pub(super) struct Image {
    pub layout: Layout,
    pub pixels: Arc<Pixels>,
}

impl Image {
    pub fn pixel(&self, x: usize, y: usize) -> u32 {
        let index = y * (self.layout.pitch / 4) + x;
        match self.pixels.as_ref() {
            Pixels::Shared(slot) => unsafe {
                read_volatile(slot.view.as_ptr().cast::<u32>().add(index))
            },
            Pixels::Cached(pixels) => pixels[index],
        }
    }
}

enum Storage {
    Single {
        source: Pages,
        control: Pages,
        cache: Image,
    },
    Buffered(Vec<Image>),
}

#[derive(PartialEq, Eq)]
enum Stage {
    New,
    Mapping,
    Announce,
    Ready,
    Prepare,
    Granted,
    Revoke,
    Releasing,
    Suspended,
    Error,
    Failed,
}

pub(crate) struct Buffers {
    desc: SwapchainDesc,
    pub endpoint: Option<Handle>,
    queued: VecDeque<(usize, u64, Bounds)>,
    granted: Option<usize>,
    displayed: Option<u64>,
    pub(super) feedback: VecDeque<(Event, u64)>,
    pub(super) unsent: Option<u64>,
    metrics: Option<[u64; 3]>,
    layout: Option<Layout>,
    generation: u64,
    paint: u64,
    stage: Stage,
    storage: Option<Storage>,
    front: Option<usize>,
    invalid: Option<Bounds>,
}

impl Buffers {
    pub fn new(desc: SwapchainDesc) -> Self {
        Self {
            desc,
            endpoint: None,
            queued: VecDeque::new(),
            granted: None,
            displayed: None,
            feedback: VecDeque::new(),
            unsent: None,
            metrics: None,
            layout: None,
            generation: 0,
            paint: 0,
            stage: Stage::New,
            storage: None,
            front: None,
            invalid: None,
        }
    }

    pub fn suspended(&self) -> bool {
        self.stage == Stage::Suspended
    }

    pub fn used(&self) -> usize {
        self.layout
            .filter(|_| self.storage.is_some())
            .map_or(0, |layout| {
                layout.bytes * layout.desc.buffers.max(2) as usize
            })
    }

    pub(super) fn image(&self) -> Option<&Image> {
        let slot = self.front?;
        Some(match self.storage.as_ref()? {
            Storage::Single { cache, .. } => cache,
            Storage::Buffered(slots) => &slots[slot],
        })
    }

    pub fn needs_tick(&self) -> bool {
        !self.queued.is_empty()
            || self.stage == Stage::Ready
            || (self.stage == Stage::Granted && self.invalid.is_some())
    }

    pub fn immediate(&self) -> bool {
        self.desc.policy == PresentPolicy::Immediate && !self.queued.is_empty()
    }

    pub fn bind(&mut self, desc: SwapchainDesc, endpoint: Handle) {
        let generation = self.generation;
        let paint = self.paint;
        *self = Self::new(desc);
        self.generation = generation;
        self.paint = paint;
        self.endpoint = Some(endpoint);
    }

    pub fn update(&mut self) -> Option<Bounds> {
        let layout = self.layout?;
        let changed = match self.storage.as_mut()? {
            Storage::Single {
                source,
                control,
                cache,
            } => {
                let state = unsafe { &*control.view.as_ptr().cast::<Publication>() };
                if state.dirty.load(Ordering::Acquire) == 0 {
                    return None;
                }
                let read = state.try_read()?;
                let rect = if self.front.is_none() {
                    layout.extent
                } else {
                    read.pending().intersection(layout.extent)?
                };
                let Pixels::Cached(pixels) = Arc::get_mut(&mut cache.pixels)? else {
                    return None;
                };
                let width = layout.pitch / 4;
                for y in rect.y as usize..rect.y as usize + rect.height as usize {
                    let start = y * width + rect.x as usize;
                    let row = &mut pixels[start..start + rect.width as usize];
                    let src = unsafe { source.view.as_ptr().cast::<u32>().add(start) };
                    for (i, pixel) in row.iter_mut().enumerate() {
                        *pixel = unsafe { read_volatile(src.add(i)) };
                    }
                }
                state.dirty.store(0, Ordering::Release);
                drop(read);
                self.front = Some(0);
                rect
            }
            Storage::Buffered(_) => {
                if self.desc.policy == PresentPolicy::Fifo && self.unsent.is_some() {
                    return None;
                }
                let (slot, paint, rect) = self.queued.pop_front()?;
                fence(Ordering::Acquire);
                if let Some(old) = self.displayed.replace(paint) {
                    self.feedback.push_back((Event::Released(old), 0));
                }
                if let Some(skipped) = self.unsent.replace(paint) {
                    self.feedback.push_back((Event::Discarded(skipped), 0));
                }
                self.front = Some(slot);
                rect
            }
        };
        Some(changed)
    }

    pub fn receive(&mut self, kind: u32, body: &[u8], handles: Vec<Handle>, budget: usize) {
        let Some(layout) = self.layout else { return };
        if kind == surface::INVALIDATE {
            if let Ok(bytes) = body.try_into()
                && let Some(rect) = Bounds::from_le_bytes(bytes).intersection(layout.extent)
            {
                self.invalid = Some(self.invalid.map_or(rect, |old| old.union(rect)));
            }
            return;
        }
        let Some((generation, tail)) = body.split_first_chunk::<8>() else {
            return;
        };
        if u64::from_le_bytes(*generation) != self.generation {
            return;
        }
        match kind {
            surface::MAP if self.stage == Stage::Mapping && tail.is_empty() => {
                if handles.len() != layout.desc.buffers.max(2) as usize {
                    self.stage = Stage::Error;
                    return;
                }
                let mapped = (|| {
                    if layout.bytes * handles.len() > budget {
                        return Err(Error::Allocation);
                    }
                    Ok(if layout.desc.buffers == 1 {
                        let [source, publication]: [Handle; 2] =
                            handles.try_into().map_err(|_| Error::InvalidData)?;
                        let a = Pages::map(layout.bytes, source, Protection::ReadOnly)?;
                        let control =
                            Pages::map(layout.view_bytes(1), publication, Protection::ReadWrite)?;
                        let mut pixels = Vec::new();
                        pixels
                            .try_reserve_exact(layout.bytes / 4)
                            .map_err(|_| Error::Allocation)?;
                        pixels.resize(layout.bytes / 4, 0);
                        Storage::Single {
                            source: a,
                            control,
                            cache: Image {
                                layout,
                                pixels: Arc::new(Pixels::Cached(pixels)),
                            },
                        }
                    } else {
                        let mut slots = Vec::with_capacity(handles.len());
                        for target in handles {
                            let slot = Pages::map(layout.bytes, target, Protection::ReadOnly)?;
                            slots.push(Image {
                                layout,
                                pixels: Arc::new(Pixels::Shared(slot)),
                            });
                        }
                        Storage::Buffered(slots)
                    })
                })();
                self.storage = mapped.ok();
                self.stage = if self.storage.is_some() {
                    Stage::Announce
                } else {
                    Stage::Error
                };
            }
            surface::RELEASED if self.stage == Stage::Releasing && tail.is_empty() => {
                self.storage = None;
                self.queued.clear();
                self.displayed = None;
                self.unsent = None;
                self.granted = None;
                self.feedback.clear();
                self.front = None;
                self.invalid = None;
                self.stage = Stage::New;
            }
            surface::FAILED if self.stage == Stage::Mapping && tail.is_empty() => {
                self.stage = Stage::Failed
            }
            surface::COMPLETE | surface::CANCEL if self.stage == Stage::Granted => {
                let Some((grant, data)) = tail.split_first_chunk::<16>() else {
                    return;
                };
                let Some(slot) = self.granted else { return };
                if words(grant) != Some([slot as u64, self.paint]) {
                    return;
                }
                if kind == surface::CANCEL && data.is_empty() {
                    self.granted = None;
                    self.stage = Stage::Prepare;
                } else if kind == surface::COMPLETE {
                    let (rects, tail) = data.as_chunks::<16>();
                    if !tail.is_empty() || rects.is_empty() || rects.len() > MAX_RECTS {
                        return;
                    }
                    let mut dirty = None::<Bounds>;
                    for bytes in rects {
                        let rect = Bounds::from_le_bytes(*bytes);
                        if layout.extent.intersection(rect) != Some(rect) {
                            return;
                        }
                        dirty = Some(dirty.map_or(rect, |r| r.union(rect)));
                    }
                    let mut rect = if self.front.is_none() || self.desc.discard {
                        layout.extent
                    } else {
                        dirty.unwrap()
                    };
                    if self.desc.policy == PresentPolicy::Mailbox {
                        while let Some((_, id, old)) = self.queued.pop_front() {
                            rect = rect.union(old);
                            self.feedback.push_back((Event::Discarded(id), 0));
                        }
                    }
                    self.queued.push_back((slot, self.paint, rect));
                    self.granted = None;
                    self.stage = Stage::Prepare;
                }
            }
            _ => {}
        }
    }

    pub fn drive(
        &mut self,
        id: u64,
        bounds: Bounds,
        events: &Handle,
        suspend: bool,
        due: bool,
        output: Option<&Output>,
    ) -> bool {
        let desired = Layout::new(bounds.width, bounds.height, self.desc);
        let events = self.endpoint.as_ref().unwrap_or(events);
        if (suspend || desired != self.layout)
            && !matches!(
                self.stage,
                Stage::New | Stage::Revoke | Stage::Releasing | Stage::Suspended
            )
        {
            self.stage = if matches!(self.stage, Stage::Error | Stage::Failed) {
                Stage::New
            } else {
                Stage::Revoke
            };
        }
        if self.stage == Stage::Suspended && !suspend {
            self.stage = Stage::New;
        }
        if self.stage == Stage::New {
            if suspend {
                self.stage = Stage::Suspended;
                return false;
            }
            self.layout = desired;
            if desired.is_none() {
                self.generation += 1;
                self.stage = Stage::Error;
            }
        }
        let send = |kind, bytes: &[u8]| {
            Message::new(kind, bytes, &[])
                .and_then(|m| m.send(events))
                .is_ok()
        };
        let metrics = output.map_or([0, 1000, 0], |o| {
            [
                o.refresh_millihertz.into(),
                o.scale_milli.into(),
                o.transform.into(),
            ]
        });
        if matches!(
            self.stage,
            Stage::Ready | Stage::Prepare | Stage::Granted | Stage::Announce
        ) && (self.stage == Stage::Announce || self.metrics != Some(metrics))
        {
            let message =
                [id, self.generation, metrics[0], metrics[1], metrics[2]].map(u64::to_le_bytes);
            if !send(surface::AVAILABLE, message.as_flattened()) {
                return true;
            }
            self.metrics = Some(metrics);
            if self.stage == Stage::Announce {
                self.stage = if self.desc.buffers > 1 {
                    Stage::Prepare
                } else {
                    Stage::Ready
                };
            }
        }
        while let Some((event, timestamp)) = self.feedback.front() {
            let mut data = [0; 40];
            data[..8].copy_from_slice(&id.to_le_bytes());
            data[8..16].copy_from_slice(&self.generation.to_le_bytes());
            data[16..32].copy_from_slice(&event.to_le_bytes());
            data[32..].copy_from_slice(&timestamp.to_le_bytes());
            if !send(surface::FEEDBACK, &data) {
                return true;
            }
            self.feedback.pop_front();
        }
        loop {
            let header = [id, self.generation].map(u64::to_le_bytes);
            match self.stage {
                Stage::New => {
                    let offer = [
                        id,
                        self.generation + 1,
                        bounds.width.into(),
                        bounds.height.into(),
                        self.desc.encode(),
                        self.layout.unwrap().pitch as u64,
                        self.layout.unwrap().bytes as u64,
                    ]
                    .map(u64::to_le_bytes);
                    if !send(surface::OFFER, offer.as_flattened()) {
                        return true;
                    }
                    self.generation += 1;
                    self.stage = Stage::Mapping;
                }
                Stage::Prepare => {
                    let Some(Storage::Buffered(slots)) = &self.storage else {
                        return false;
                    };
                    if self.queued.len() >= self.desc.max_frames_in_flight as usize
                        && self.desc.policy != PresentPolicy::Mailbox
                    {
                        return false;
                    }
                    let Some(slot) = (0..slots.len())
                        .find(|i| Some(*i) != self.front && !self.queued.iter().any(|q| q.0 == *i))
                    else {
                        return false;
                    };
                    if Arc::strong_count(&slots[slot].pixels) != 1 {
                        return true;
                    }
                    let previous = self.queued.back().map(|entry| entry.0).or(self.front);
                    let grant = [
                        id,
                        self.generation,
                        slot as u64,
                        self.paint + 1,
                        previous.map_or(u64::MAX, |s| s as u64),
                    ]
                    .map(u64::to_le_bytes);
                    if !send(surface::PREPARE, grant.as_flattened()) {
                        return true;
                    }
                    self.granted = Some(slot);
                    self.paint += 1;
                    self.stage = Stage::Granted;
                }
                Stage::Ready | Stage::Granted => {
                    if due && let Some(rect) = self.invalid {
                        let mut data = [0; 32];
                        data[..16].copy_from_slice(header.as_flattened());
                        data[16..].copy_from_slice(&rect.to_le_bytes());
                        if !send(surface::PAINT, &data) {
                            return true;
                        }
                        self.invalid = None;
                    }
                    return false;
                }
                Stage::Revoke => {
                    if !send(surface::REVOKE, header.as_flattened()) {
                        return true;
                    }
                    self.stage = Stage::Releasing;
                }
                Stage::Error => {
                    if !send(surface::FAILED, header.as_flattened()) {
                        return true;
                    }
                    self.stage = Stage::Failed;
                }
                _ => return false,
            }
        }
    }
}
