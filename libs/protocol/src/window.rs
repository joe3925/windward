pub const CREATE: u32 = 0x640;
pub const CREATED: u32 = 0x641;
pub const DESTROY: u32 = 0x642;
pub const CAPTURE: u32 = 0x643;
pub const RELEASE: u32 = 0x644;
pub const BITMAP: u32 = 0x645;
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
            _ => return None,
        })
    }
}
