use crate::window::Bounds;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const OFFER: u32 = 0x670;
pub const MAP: u32 = 0x671;
pub const AVAILABLE: u32 = 0x672;
pub const REVOKE: u32 = 0x673;
pub const RELEASED: u32 = 0x674;
pub const FAILED: u32 = 0x675;
pub const PREPARE: u32 = 0x676;
pub const COMPLETE: u32 = 0x677;
pub const CANCEL: u32 = 0x678;
pub const INVALIDATE: u32 = 0x679;
pub const PAINT: u32 = 0x67a;
pub const DIRECT: u32 = 0x67b;
pub const VERSION: u64 = 2;
pub const MAX_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Buffering {
    Single = 1,
    #[default]
    Double = 2,
}

impl Buffering {
    pub fn decode(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::Single),
            2 => Some(Self::Double),
            _ => None,
        }
    }
}

pub const BIND: u32 = 0x67c;
pub const FEEDBACK: u32 = 0x67d;
pub const MAX_SLOTS: u8 = 8;
pub const MAX_RECTS: usize = 64;
pub const CPU_LINEAR: u8 = 1;
pub const SRGB: u8 = 2;
pub const PARTIAL_DAMAGE: u8 = 4;
pub const CPU_FEATURES: u8 = CPU_LINEAR | SRGB | PARTIAL_DAMAGE;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    #[default]
    Xrgb8888,
    Argb8888,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PresentPolicy {
    #[default]
    Fifo,
    Mailbox,
    Immediate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapchainDesc {
    pub buffers: u8,
    pub max_frames_in_flight: u8,
    pub format: PixelFormat,
    pub policy: PresentPolicy,
    pub discard: bool,
    pub required: u8,
    pub preferred: u8,
}

impl Default for SwapchainDesc {
    fn default() -> Self {
        Self {
            buffers: 2,
            max_frames_in_flight: 1,
            format: PixelFormat::Xrgb8888,
            policy: PresentPolicy::Fifo,
            discard: false,
            required: CPU_LINEAR,
            preferred: SRGB | PARTIAL_DAMAGE,
        }
    }
}

impl SwapchainDesc {
    pub fn encode(self) -> u64 {
        u64::from_le_bytes([
            VERSION as u8,
            self.buffers,
            self.max_frames_in_flight,
            self.format as u8,
            self.policy as u8,
            self.discard as u8,
            self.required,
            self.preferred,
        ])
    }

    pub fn decode(value: u64) -> Option<Self> {
        let [
            version,
            buffers,
            max_frames_in_flight,
            format,
            policy,
            discard,
            required,
            preferred,
        ] = value.to_le_bytes();
        if version != VERSION as u8
            || !(1..=MAX_SLOTS).contains(&buffers)
            || !(1..=buffers.saturating_sub(1).max(1)).contains(&max_frames_in_flight)
            || discard > 1
            || required & !CPU_FEATURES != 0
        {
            return None;
        }
        let format = match format {
            0 => PixelFormat::Xrgb8888,
            1 => PixelFormat::Argb8888,
            _ => return None,
        };
        let policy = match policy {
            0 => PresentPolicy::Fifo,
            1 => PresentPolicy::Mailbox,
            2 => PresentPolicy::Immediate,
            _ => return None,
        };
        Some(Self {
            buffers,
            max_frames_in_flight,
            format,
            policy,
            discard: discard != 0,
            required,
            preferred: preferred & CPU_FEATURES,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub extent: Bounds,
    pub bytes: usize,
    pub pitch: usize,
    pub desc: SwapchainDesc,
}

impl Layout {
    pub fn new(width: u32, height: u32, desc: SwapchainDesc) -> Option<Self> {
        let pitch = (width as usize).checked_mul(4)?.checked_add(63)? & !63;
        let bytes = pitch.checked_mul(height as usize)?;
        let extent = Bounds {
            x: 0,
            y: 0,
            width,
            height,
        };
        (extent.valid()
            && bytes <= MAX_BYTES
            && bytes.checked_mul(desc.buffers.max(2) as usize)? <= 512 * 1024 * 1024)
            .then_some(Self {
                extent,
                pitch,
                bytes,
                desc,
            })
    }

    pub fn view_bytes(self, index: usize) -> usize {
        if self.desc.buffers == 1 && index == 1 {
            size_of::<Publication>()
        } else {
            self.bytes
        }
    }
}

const WRITER: u32 = 1 << 31;

#[repr(C)]
pub struct Publication {
    pub dirty: AtomicU32,
    lock: AtomicU32,
    origin: AtomicU64,
    size: AtomicU64,
}

pub struct Access<'a> {
    state: &'a Publication,
    units: u32,
}

impl Publication {
    pub fn try_read(&self) -> Option<Access<'_>> {
        let readers = self.lock.load(Ordering::Relaxed);
        if readers >= WRITER - 1 {
            return None;
        }
        self.lock
            .compare_exchange(readers, readers + 1, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Access {
            state: self,
            units: 1,
        })
    }

    pub fn try_write(&self) -> Option<Access<'_>> {
        self.lock
            .compare_exchange(0, WRITER, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Access {
            state: self,
            units: WRITER,
        })
    }
}

impl Access<'_> {
    pub fn pending(&self) -> Bounds {
        let xy = self.state.origin.load(Ordering::Relaxed);
        let wh = self.state.size.load(Ordering::Relaxed);
        Bounds {
            x: xy as i32,
            y: (xy >> 32) as i32,
            width: wh as u32,
            height: (wh >> 32) as u32,
        }
    }

    pub fn publish(&self, rect: Bounds) {
        assert_eq!(self.units, WRITER);
        let rect = if self.state.dirty.load(Ordering::Acquire) != 0 {
            self.pending().union(rect)
        } else {
            rect
        };
        self.state.origin.store(
            u64::from(rect.x as u32) | (u64::from(rect.y as u32) << 32),
            Ordering::Relaxed,
        );
        self.state.size.store(
            u64::from(rect.width) | (u64::from(rect.height) << 32),
            Ordering::Relaxed,
        );
        self.state.dirty.store(1, Ordering::Release);
    }
}

impl Drop for Access<'_> {
    fn drop(&mut self) {
        self.state.lock.fetch_sub(self.units, Ordering::Release);
    }
}
