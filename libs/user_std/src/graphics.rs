use crate::input::CursorImage;
use crate::object::monitor_path;
use crate::service::Result;
pub use crate::window::{
    CaptureStream, DoubleBuffer, PresentError, PresentationStats, SingleBuffer, Surface, Swapchain,
};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::slice;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;
use user_api::io::{
    BlockingQueue, Completion, CompletionQueue, IoCompletion, IoDomain, Operation, ioctl,
};
use user_api::memory::{Protection, Section, View};
use user_api::object::{ObjectRights, ObjectTag};
pub use user_api::user_types::device::display::*;
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::DeviceInfo;
use user_api::{Error, Handle};
pub use windward_protocol::surface::{
    CPU_LINEAR, PARTIAL_DAMAGE, PixelFormat, PresentPolicy, SRGB, SwapchainDesc,
};

pub struct OutputInfo {
    pub record: MonitorRecord,
    pub path: String,
    pub modes: Vec<ModeTiming>,
}

pub fn enumerate(io: &mut BlockingQueue) -> Result<(Vec<u8>, Vec<OutputInfo>)> {
    let path = monitor_path()?;
    let device = Handle::open(&path, ObjectTag::Device, ObjectRights::OBSERVE)
        .map_err(|e| format!("opening {path} ({e})"))?;
    if device.query::<DeviceInfo>()?.interface_id.as_str() != MONITOR_INTERFACE {
        return Err(Error::InvalidData.into());
    }
    let mut bytes = vec![0; 4096];
    let (used, _) = loop {
        match ioctl(io, &device, IOCTL_MONITOR_LIST, &[], &mut bytes) {
            Err(Error::BufferTooSmall(n)) if n > bytes.len() && n <= MAX_MESSAGE_BYTES as usize => {
                bytes.resize(n, 0)
            }
            result => break result?,
        }
    };
    bytes.truncate(used);
    let (count, mut data) = bytes.split_first_chunk().ok_or(Error::InvalidData)?;
    let mut outputs = Vec::new();
    for _ in 0..u32::from_le_bytes(*count) {
        let record = MonitorRecord::from_le_bytes(
            data.split_off(..MonitorRecord::SIZE)
                .ok_or(Error::InvalidData)?
                .try_into()?,
        );
        if record.version != DISPLAY_VERSION
            || outputs
                .iter()
                .any(|o: &OutputInfo| o.record.id == record.id)
        {
            return Err(Error::InvalidData.into());
        }
        let path = String::from_utf8(
            data.split_off(..record.path_len as usize)
                .ok_or(Error::InvalidData)?
                .to_vec(),
        )?;
        let length = (record.mode_count as usize)
            .checked_mul(ModeTiming::SIZE)
            .ok_or(Error::Overflow)?;
        let modes = data
            .split_off(..length)
            .ok_or(Error::InvalidData)?
            .as_chunks()
            .0
            .iter()
            .copied()
            .map(ModeTiming::from_le_bytes)
            .collect();
        outputs.push(OutputInfo {
            record,
            path,
            modes,
        });
    }
    if !data.is_empty() {
        return Err(Error::InvalidData.into());
    }
    Ok((bytes, outputs))
}

pub struct Adapter {
    pub device: Handle,
    pub caps: DisplayCaps,
    io: BlockingQueue,
}

impl Adapter {
    pub fn open(info: &OutputInfo) -> Result<Self> {
        let device = Handle::open(
            &info.path,
            ObjectTag::Device,
            ObjectRights::OBSERVE
                | ObjectRights::CONFIGURE
                | ObjectRights::ACQUIRE_MEMORY
                | ObjectRights::SUBMIT,
        )
        .map_err(|e| format!("opening {} ({e})", info.path))?;
        if device.query::<DeviceInfo>()?.interface_id.as_str() != ADAPTER_INTERFACE {
            return Err(Error::InvalidData.into());
        }
        let mut io = BlockingQueue::new(&IoDomain::new(0)?)?;
        let mut bytes = [0; DisplayCaps::SIZE];
        let (used, _) = ioctl(&mut io, &device, IOCTL_DISPLAY_CAPS, &[], &mut bytes)?;
        let caps = DisplayCaps::from_le_bytes(bytes);
        if used != bytes.len()
            || caps.version != DISPLAY_VERSION
            || caps.generation != info.record.generation
        {
            return Err(Error::InvalidData.into());
        }
        Ok(Self { device, io, caps })
    }

    pub fn commit(&mut self, mode: u32, flags: u32, layers: &[LayerState]) -> Result<()> {
        if layers.len() > self.caps.layers as usize {
            return Err(Error::InvalidArgument.into());
        }
        let mut data = DisplayCommit {
            version: DISPLAY_VERSION,
            generation: self.caps.generation,
            mode,
            flags,
            layers: layers.len() as u32,
        }
        .to_le_bytes()
        .to_vec();
        for layer in layers {
            data.extend_from_slice(&layer.to_le_bytes());
        }
        ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_COMMIT,
            &data,
            &mut [],
        )?;
        Ok(())
    }

    pub fn connect(&mut self, connected: bool) -> Result<()> {
        ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_CONNECT,
            &[connected as u8],
            &mut [],
        )?;
        Ok(())
    }

    pub fn allocate(&mut self, request: AllocateImages) -> Result<(ImageDesc, Section)> {
        let mut bytes = [0; ImageDesc::SIZE];
        let (used, section) = ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_ALLOCATE,
            &request.to_le_bytes(),
            &mut bytes,
        )?;
        let image = ImageDesc::from_le_bytes(bytes);
        if used != bytes.len()
            || image.format != request.format
            || image.bytes_per_pixel != 4
            || image.pitch % 4 != 0
            || image.allocation_bytes(request.slots).is_none()
        {
            return Err(Error::InvalidData.into());
        }
        Ok((image, section.ok_or(Error::InvalidData)?))
    }

    pub fn clear(&mut self) -> Result<()> {
        ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_CLEAR,
            &[],
            &mut [],
        )?;
        Ok(())
    }

    pub fn capture(&mut self, cursor: bool) -> Result<Section> {
        let (_, section) = ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_CAPTURE,
            &[cursor as u8],
            &mut [],
        )?;
        Ok(section.ok_or(Error::InvalidData)?)
    }

    pub unsafe fn raw_scanout(&mut self) -> Result<(ImageDesc, Section)> {
        let mut bytes = [0; ImageDesc::SIZE];
        let (used, section) = ioctl(
            &mut self.io,
            &self.device,
            IOCTL_DISPLAY_RAW,
            &[],
            &mut bytes,
        )?;
        let image = ImageDesc::from_le_bytes(bytes);
        if used != bytes.len() || !image.valid() {
            return Err(Error::InvalidData.into());
        }
        Ok((image, section.ok_or(Error::InvalidData)?))
    }
}

pub struct Images {
    pub(crate) image: ImageDesc,
    pub(crate) slots: u32,
    view: View,
    section: Section,
}

impl Images {
    pub fn receive(data: &[u8], section: Handle) -> Result<(Self, u32)> {
        let (refresh, data) = data.split_first_chunk().ok_or(Error::InvalidData)?;
        let (slots, data) = data.split_first_chunk().ok_or(Error::InvalidData)?;
        let image = ImageDesc::from_le_bytes(data.try_into()?);
        let images = Self::map(
            image,
            u32::from_le_bytes(*slots),
            Section::from_handle(section),
        )?;
        Ok((images, u32::from_le_bytes(*refresh)))
    }

    pub fn map(image: ImageDesc, slots: u32, section: Section) -> Result<Self> {
        let size = image.allocation_bytes(slots).ok_or(Error::InvalidData)?;
        if image.bytes_per_pixel != 4
            || !matches!(image.format, FORMAT_BGR | FORMAT_ARGB)
            || image.pitch % 4 != 0
            || image.size % 4 != 0
        {
            return Err(Error::InvalidData.into());
        }
        let view = View::reserve(size)?;
        if section.map(view.handle(), Protection::ReadWrite)? < size {
            return Err(Error::InvalidData.into());
        }
        Ok(Self {
            image,
            slots,
            view,
            section,
        })
    }

    pub fn image(&self) -> ImageDesc {
        self.image
    }
    pub fn slots(&self) -> u32 {
        self.slots
    }
    pub fn section(&self) -> &Section {
        &self.section
    }

    pub fn ptr(&self, slot: u32) -> *mut u8 {
        assert!(slot < self.slots);
        unsafe {
            self.view
                .as_ptr()
                .add(slot as usize * self.image.size as usize)
        }
    }
}

pub fn present_bytes(request: Present, damage: &[DamageRect]) -> Vec<u8> {
    let damage = if damage.len() > MAX_DAMAGE {
        &[]
    } else {
        damage
    };
    let mut data = Present {
        version: DISPLAY_VERSION,
        damage_count: damage.len() as u32,
        ..request
    }
    .to_le_bytes()
    .to_vec();
    for rect in damage {
        data.extend_from_slice(&rect.to_le_bytes());
    }
    fence(Ordering::Release);
    data
}

pub struct Snapshot {
    pub(crate) image: ImageDesc,
    pub damage: Option<DamageRect>,
    pub timestamp_ns: u64,
    pub output: u64,
    pub generation: u64,
    pub(crate) view: View,
    pub(crate) _section: Section,
}

impl Snapshot {
    pub fn image(&self) -> ImageDesc {
        self.image
    }
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[u32]> {
        let image = self.image;
        let pixels = unsafe {
            slice::from_raw_parts(
                self.view.as_ptr().cast::<u32>(),
                image.pitch as usize / 4 * image.height as usize,
            )
        };
        pixels
            .chunks_exact(image.pitch as usize / 4)
            .map(move |row| &row[..image.width as usize])
    }
}

pub struct Presentation {
    queue: CompletionQueue,
    pub device: Handle,
    pub(crate) epoch: u64,
    pub sequence: u64,
    pub pending: bool,
    pub ready_value: u64,
    pub target_ns: u64,
}

impl Presentation {
    pub fn new(device: Handle, epoch: u64) -> Result<Self> {
        let queue = CompletionQueue::new(&IoDomain::new(0)?, 1, 1)?;
        Ok(Self {
            queue,
            device,
            epoch,
            sequence: 0,
            pending: false,
            ready_value: 0,
            target_ns: 0,
        })
    }

    pub fn poll(&mut self, timeout: Option<Duration>) -> core::result::Result<bool, Error> {
        if self.pending {
            let mut batch = [IoCompletion::default()];
            if self.queue.wait(&mut batch, timeout)? == 0 {
                return Ok(false);
            }
            self.pending = false;
            unsafe { Completion::from_raw(batch[0])? };
            fence(Ordering::Acquire);
        }
        Ok(true)
    }

    pub fn present(
        &mut self,
        slot: u32,
        damage: &[DamageRect],
    ) -> core::result::Result<u64, Error> {
        if self.pending {
            return Err(Error::InvalidArgument);
        }
        let next = self.sequence.checked_add(1).ok_or(Error::Overflow)?;
        let data = present_bytes(
            Present {
                epoch: self.epoch,
                sequence: next,
                slot,
                fence: if self.ready_value == 0 {
                    0
                } else {
                    PRODUCER_FENCE
                },
                value: self.ready_value,
                target_ns: self.target_ns,
                ..Present::default()
            },
            damage,
        );
        self.queue.submit(Operation::ioctl(
            &self.device,
            IOCTL_DISPLAY_PRESENT,
            &data,
            None,
        )?)?;
        self.ready_value = 0;
        self.target_ns = 0;
        self.pending = true;
        self.sequence = next;
        Ok(next)
    }
}

pub fn cursor_bytes(
    epoch: u64,
    sequence: u64,
    position: Option<(i32, i32)>,
    shape: Option<(&CursorImage, u32)>,
) -> Result<Vec<u8>> {
    let (x, y) = position.unwrap_or_default();
    let mut update = CursorUpdate {
        version: DISPLAY_VERSION,
        epoch,
        sequence,
        x,
        y,
        flags: if position.is_some() {
            CURSOR_ENABLED
        } else {
            0
        },
        ..CursorUpdate::default()
    };
    let Some((image, scale)) = shape else {
        return Ok(update.to_le_bytes().to_vec());
    };
    if !(1..=64).contains(&image.width)
        || !(1..=64).contains(&image.height)
        || image.hot_x >= image.width
        || image.hot_y >= image.height
        || scale == 0
        || image.pixels.len() != (image.width * image.height) as usize
    {
        return Err(Error::InvalidArgument.into());
    }
    let dimension = |pixels: u32| pixels.saturating_mul(scale).div_ceil(1000).clamp(1, 64);
    update.width = dimension(image.width);
    update.height = dimension(image.height);
    update.hot_x = image.hot_x * update.width / image.width;
    update.hot_y = image.hot_y * update.height / image.height;
    update.flags |= CURSOR_SHAPE;
    let mut bytes = update.to_le_bytes().to_vec();
    for row in 0..update.height {
        let source = row * image.height / update.height * image.width;
        for column in 0..update.width {
            let index = source + column * image.width / update.width;
            bytes.extend_from_slice(&image.pixels[index as usize].to_le_bytes());
        }
    }
    Ok(bytes)
}

pub struct Display {
    images: Images,
    pub refresh_millihertz: u32,
    stream: Presentation,
    cursor: Presentation,
    position: Option<(i32, i32)>,
    shape: Option<Arc<CursorImage>>,
}

impl Display {
    pub fn primary(io: &mut BlockingQueue, min_width: u32, min_height: u32) -> Result<Self> {
        for info in enumerate(io)?.1 {
            if info.record.flags & MONITOR_CONNECTED == 0 {
                continue;
            }
            let Some(mode) = info.modes.get(info.record.current as usize) else {
                continue;
            };
            if mode.width < min_width || mode.height < min_height {
                continue;
            }
            let mut adapter = Adapter::open(&info)?;
            if info.record.flags & MONITOR_ACTIVE == 0 {
                adapter.commit(info.record.current, 0, &[])?;
            }
            let (image, section) = adapter.allocate(AllocateImages {
                version: DISPLAY_VERSION,
                generation: info.record.generation,
                slots: 1,
                epoch: 1,
                format: FORMAT_BGR,
                policy: IMMEDIATE,
                ..AllocateImages::default()
            })?;
            return Ok(Self {
                images: Images::map(image, 1, section)?,
                refresh_millihertz: mode.refresh_millihertz(),
                cursor: Presentation::new(adapter.device.duplicate(ObjectRights::SUBMIT)?, 1)?,
                stream: Presentation::new(adapter.device, 1)?,
                position: None,
                shape: None,
            });
        }
        Err("No usable display.".into())
    }

    pub fn image(&self) -> ImageDesc {
        self.images.image
    }

    pub fn cursor(
        &mut self,
        image: &Arc<CursorImage>,
        position: Option<(i32, i32)>,
    ) -> Result<bool> {
        match self.cursor.poll(Some(Duration::ZERO)) {
            Ok(false) => return Ok(false),
            Err(error) => {
                self.shape = None;
                return Err(error.into());
            }
            Ok(true) => {}
        }
        let changed = self
            .shape
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, image));
        if self.position == position && (!changed || position.is_none()) {
            return Ok(true);
        }
        let sequence = self.cursor.sequence.checked_add(1).ok_or(Error::Overflow)?;
        let bytes = cursor_bytes(
            self.cursor.epoch,
            sequence,
            position,
            changed.then_some((image.as_ref(), 1000)),
        )?;
        self.cursor.queue.submit(Operation::ioctl(
            &self.cursor.device,
            IOCTL_DISPLAY_CURSOR,
            &bytes,
            None,
        )?)?;
        self.cursor.sequence = sequence;
        self.cursor.pending = true;
        self.position = position;
        self.shape = Some(image.clone());
        Ok(true)
    }

    pub fn frame_ready(&mut self) -> Result<bool> {
        Ok(self.stream.poll(Some(Duration::ZERO))?)
    }

    pub fn draw(
        &mut self,
        damage: &[DamageRect],
        draw: impl FnOnce(&mut [u32], usize),
    ) -> Result<bool> {
        if !self.frame_ready()? {
            return Ok(false);
        }
        let image = self.images.image;
        let pixels = unsafe {
            slice::from_raw_parts_mut(self.images.ptr(0).cast(), image.size as usize / 4)
        };
        draw(pixels, image.pitch as usize / 4);
        self.stream.present(0, damage)?;
        Ok(true)
    }
}
