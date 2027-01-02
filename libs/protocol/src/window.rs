pub const CREATE: u32 = 0x640;
pub const CREATED: u32 = 0x641;
pub const DESTROY: u32 = 0x642;
pub const CAPTURE: u32 = 0x643;
pub const RELEASE: u32 = 0x644;
pub const EVENT: u32 = 0x646;

pub const SHIFT: u16 = 1;
pub const CTRL: u16 = 1 << 1;
pub const ALT: u16 = 1 << 2;
pub const META: u16 = 1 << 3;
pub const CAPS_LOCK: u16 = 1 << 4;
pub const NUM_LOCK: u16 = 1 << 5;
pub const SCROLL_LOCK: u16 = 1 << 6;

fn encode(words: [u32; 4]) -> [u8; 16] {
    let mut bytes = [0; 16];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
    bytes
}

fn decode(bytes: [u8; 16]) -> [u32; 4] {
    let mut words = [0; 4];
    for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*chunk);
    }
    words
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Bounds {
    pub fn valid(self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= i32::MAX as u32
            && self.height <= i32::MAX as u32
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self
            .x
            .saturating_add_unsigned(self.width)
            .min(other.x.saturating_add_unsigned(other.width));
        let bottom = self
            .y
            .saturating_add_unsigned(self.height)
            .min(other.y.saturating_add_unsigned(other.height));
        (right > x && bottom > y).then(|| Self {
            x,
            y,
            width: right.abs_diff(x),
            height: bottom.abs_diff(y),
        })
    }

    pub fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self
            .x
            .saturating_add_unsigned(self.width)
            .max(other.x.saturating_add_unsigned(other.width));
        let bottom = self
            .y
            .saturating_add_unsigned(self.height)
            .max(other.y.saturating_add_unsigned(other.height));
        Self {
            x,
            y,
            width: right.abs_diff(x),
            height: bottom.abs_diff(y),
        }
    }

    pub const SIZE: usize = 16;

    pub fn to_le_bytes(self) -> [u8; Self::SIZE] {
        encode([self.x as u32, self.y as u32, self.width, self.height])
    }

    pub fn from_le_bytes(bytes: [u8; Self::SIZE]) -> Self {
        let [x, y, width, height] = decode(bytes);
        Self {
            x: x as i32,
            y: y as i32,
            width,
            height,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    FocusGained,
    FocusLost,
    KeyDown {
        usage: u16,
        modifiers: u16,
        repeat: bool,
    },
    KeyUp {
        usage: u16,
        modifiers: u16,
    },
    TextInput(char),
    PointerMoved {
        x: i32,
        y: i32,
    },
    PointerEntered,
    PointerLeft,
    ButtonDown {
        button: u32,
        x: i32,
        y: i32,
    },
    ButtonUp {
        button: u32,
        x: i32,
        y: i32,
    },
    Scroll {
        x: i32,
        y: i32,
    },
    InputReset,
    CloseRequested,
    ConfigurationChanged,
    SurfaceAvailable,
    SurfaceRevoked,
    SurfaceFailed,
    Prepare,
    Paint,
    FullscreenReady,
    FullscreenEnded,
    Presented(u64),
    Released(u64),
    PresentationFailed(u64),
    Discarded(u64),
}

impl Event {
    pub const SIZE: usize = 16;

    pub fn to_le_bytes(self) -> [u8; Self::SIZE] {
        encode(match self {
            Self::FocusGained => [1, 0, 0, 0],
            Self::FocusLost => [2, 0, 0, 0],
            Self::KeyDown {
                usage,
                modifiers,
                repeat,
            } => [3, usage.into(), modifiers.into(), repeat.into()],
            Self::KeyUp { usage, modifiers } => [4, usage.into(), modifiers.into(), 0],
            Self::TextInput(ch) => [5, ch as u32, 0, 0],
            Self::PointerMoved { x, y } => [6, x as u32, y as u32, 0],
            Self::PointerEntered => [7, 0, 0, 0],
            Self::PointerLeft => [8, 0, 0, 0],
            Self::ButtonDown { button, x, y } => [9, button, x as u32, y as u32],
            Self::ButtonUp { button, x, y } => [10, button, x as u32, y as u32],
            Self::Scroll { x, y } => [11, x as u32, y as u32, 0],
            Self::InputReset => [12, 0, 0, 0],
            Self::CloseRequested => [13, 0, 0, 0],
            Self::ConfigurationChanged => [14, 0, 0, 0],
            Self::SurfaceAvailable => [15, 0, 0, 0],
            Self::SurfaceRevoked => [16, 0, 0, 0],
            Self::SurfaceFailed => [17, 0, 0, 0],
            Self::Prepare => [18, 0, 0, 0],
            Self::Paint => [19, 0, 0, 0],
            Self::FullscreenReady => [21, 0, 0, 0],
            Self::FullscreenEnded => [22, 0, 0, 0],
            Self::Presented(id) => [26, id as u32, (id >> 32) as u32, 0],
            Self::Released(id) => [23, id as u32, (id >> 32) as u32, 0],
            Self::PresentationFailed(id) => [24, id as u32, (id >> 32) as u32, 0],
            Self::Discarded(id) => [25, id as u32, (id >> 32) as u32, 0],
        })
    }

    pub fn from_le_bytes(bytes: [u8; Self::SIZE]) -> Option<Self> {
        Some(match decode(bytes) {
            [1, 0, 0, 0] => Self::FocusGained,
            [2, 0, 0, 0] => Self::FocusLost,
            [3, usage, modifiers, repeat @ 0..=1] => Self::KeyDown {
                usage: usage.try_into().ok()?,
                modifiers: modifiers.try_into().ok()?,
                repeat: repeat != 0,
            },
            [4, usage, modifiers, 0] => Self::KeyUp {
                usage: usage.try_into().ok()?,
                modifiers: modifiers.try_into().ok()?,
            },
            [5, ch, 0, 0] => Self::TextInput(char::from_u32(ch)?),
            [6, x, y, 0] => Self::PointerMoved {
                x: x as i32,
                y: y as i32,
            },
            [7, 0, 0, 0] => Self::PointerEntered,
            [8, 0, 0, 0] => Self::PointerLeft,
            [9, button, x, y] => Self::ButtonDown {
                button,
                x: x as i32,
                y: y as i32,
            },
            [10, button, x, y] => Self::ButtonUp {
                button,
                x: x as i32,
                y: y as i32,
            },
            [11, x, y, 0] => Self::Scroll {
                x: x as i32,
                y: y as i32,
            },
            [12, 0, 0, 0] => Self::InputReset,
            [13, 0, 0, 0] => Self::CloseRequested,
            [14, 0, 0, 0] => Self::ConfigurationChanged,
            [15, 0, 0, 0] => Self::SurfaceAvailable,
            [16, 0, 0, 0] => Self::SurfaceRevoked,
            [17, 0, 0, 0] => Self::SurfaceFailed,
            [18, 0, 0, 0] => Self::Prepare,
            [19, 0, 0, 0] => Self::Paint,
            [21, 0, 0, 0] => Self::FullscreenReady,
            [22, 0, 0, 0] => Self::FullscreenEnded,
            [26, l, h, 0] => Self::Presented(u64::from(l) | (u64::from(h) << 32)),
            [23, l, h, 0] => Self::Released(u64::from(l) | (u64::from(h) << 32)),
            [24, l, h, 0] => Self::PresentationFailed(u64::from(l) | (u64::from(h) << 32)),
            [25, l, h, 0] => Self::Discarded(u64::from(l) | (u64::from(h) << 32)),
            _ => return None,
        })
    }
}

pub const WATCH: u32 = 0x647;
pub const SNAPSHOT: u32 = 0x648;
pub const REQUEST: u32 = 0x649;
pub const CONFIGURE: u32 = 0x64a;
pub const MANAGER_READY: u32 = 0x64b;
pub const ASSIGN_MANAGER: u32 = 0x64c;
pub const SET_MANAGER: u32 = 0x64d;
pub const UNWATCH: u32 = 0x64e;
pub const CREATE_SURFACE: u32 = 0x64f;
pub const QUERY: u32 = 0x650;
pub const TITLE: u32 = 0x651;
pub const BEGIN_DRAG: u32 = 0x652;
pub const OUTPUT_LAYOUT: u32 = 0x653;
pub const TITLE_BYTES: usize = 96;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum WindowRequest {
    Activate,
    Minimize,
    Maximize,
    Restore,
    Fullscreen,
    Close,
    Focus,
    Raise,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum WindowMode {
    Normal,
    Maximized,
    Fullscreen,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowRole {
    Application,
    Background,
    Panel { edge: Edge, exclusive: bool },
    Decoration { parent: u64 },
}

impl WindowRole {
    pub fn encode(self) -> u64 {
        match self {
            Self::Application => 0,
            Self::Background => 1,
            Self::Panel { edge, exclusive } => 2 + edge as u64 + 4 * exclusive as u64,
            Self::Decoration { parent } => 16u64.saturating_add(parent),
        }
    }

    pub fn decode(value: u64) -> Option<Self> {
        Some(match value {
            0 => Self::Application,
            1 => Self::Background,
            2..=9 => Self::Panel {
                edge: [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right][(value as usize - 2) % 4],
                exclusive: value >= 6,
            },
            17.. => Self::Decoration { parent: value - 16 },
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    pub id: u64,
    pub pid: u64,
    pub role: WindowRole,
    pub bounds: Bounds,
    pub normal_bounds: Bounds,
    pub mode: WindowMode,
    pub minimized: bool,
    pub focused: bool,
    pub title: [u8; TITLE_BYTES],
}

impl WindowInfo {
    pub const SIZE: usize = 64 + TITLE_BYTES;

    pub fn title(&self) -> &str {
        let length = self
            .title
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(TITLE_BYTES);
        core::str::from_utf8(&self.title[..length]).unwrap_or_default()
    }
    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.id.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.pid.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.role.encode().to_le_bytes());
        bytes[24..40].copy_from_slice(&self.bounds.to_le_bytes());
        bytes[40..56].copy_from_slice(&self.normal_bounds.to_le_bytes());
        bytes[56] = self.mode as u8;
        bytes[57] = self.minimized as u8;
        bytes[58] = self.focused as u8;
        bytes[64..].copy_from_slice(&self.title);
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        Some(Self {
            id: u64::from_le_bytes(bytes[..8].try_into().ok()?),
            pid: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            role: WindowRole::decode(u64::from_le_bytes(bytes[16..24].try_into().ok()?))?,
            bounds: Bounds::from_le_bytes(bytes[24..40].try_into().ok()?),
            normal_bounds: Bounds::from_le_bytes(bytes[40..56].try_into().ok()?),
            mode: *[
                WindowMode::Normal,
                WindowMode::Maximized,
                WindowMode::Fullscreen,
            ]
            .get(bytes[56] as usize)?,
            minimized: bytes[57] != 0,
            focused: bytes[58] != 0,
            title: bytes[64..].try_into().ok()?,
        })
    }
}

pub fn key_text(usage: u16, modifiers: u16) -> Option<char> {
    let shift = modifiers & SHIFT != 0;
    let byte = match usage {
        0x04..=0x1d => {
            let upper = shift ^ (modifiers & CAPS_LOCK != 0);
            let first = if upper { b'A' } else { b'a' };
            first + (usage - 0x04) as u8
        }
        0x1e..=0x27 => {
            let digits = if shift { b"!@#$%^&*()" } else { b"1234567890" };
            digits[usize::from(usage - 0x1e)]
        }
        0x28 | 0x58 => b'\n',
        0x2b => b'\t',
        0x2c..=0x38 => {
            let symbols = if shift {
                b" _+{}|~:\"~<>?"
            } else {
                b" -=[]\\#;'`,./"
            };
            symbols[usize::from(usage - 0x2c)]
        }
        0x54..=0x57 => b"/*-+"[usize::from(usage - 0x54)],
        0x59..=0x63 if (modifiers & NUM_LOCK != 0) ^ shift => {
            b"1234567890."[usize::from(usage - 0x59)]
        }
        0x64 => {
            if shift {
                b'|'
            } else {
                b'\\'
            }
        }
        0x67 => b'=',
        _ => return None,
    };
    Some(char::from(byte))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    pub id: u64,
    pub generation: u64,
    pub bounds: Bounds,
    pub work_area: Bounds,
    pub scale_milli: u32,
    pub transform: u32,
    pub refresh_millihertz: u32,
}

impl Output {
    pub const SIZE: usize = 64;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.id.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.generation.to_le_bytes());
        bytes[16..32].copy_from_slice(&self.bounds.to_le_bytes());
        bytes[32..48].copy_from_slice(&self.work_area.to_le_bytes());
        bytes[48..52].copy_from_slice(&self.scale_milli.to_le_bytes());
        bytes[52..56].copy_from_slice(&self.transform.to_le_bytes());
        bytes[56..60].copy_from_slice(&self.refresh_millihertz.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let bounds = Bounds::from_le_bytes(bytes[16..32].try_into().ok()?);
        let work_area = Bounds::from_le_bytes(bytes[32..48].try_into().ok()?);
        let scale_milli = u32::from_le_bytes(bytes[48..52].try_into().ok()?);
        if !bounds.valid() || scale_milli == 0 || bounds.intersection(work_area) != Some(work_area)
        {
            return None;
        }
        Some(Self {
            id: u64::from_le_bytes(bytes[..8].try_into().ok()?),
            generation: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            bounds,
            work_area,
            scale_milli,
            transform: u32::from_le_bytes(bytes[52..56].try_into().ok()?),
            refresh_millihertz: u32::from_le_bytes(bytes[56..60].try_into().ok()?),
        })
    }
}
