use core::time::Duration;
use windward_protocol::window::{ALT, CAPS_LOCK, CTRL, META, NUM_LOCK, SCROLL_LOCK, SHIFT};

const REPEAT_DELAY: Duration = Duration::from_millis(500);
const REPEAT_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Default)]
pub(crate) struct Keyboard {
    held: u8,
    locks: u16,
    repeating: Option<(u16, Duration)>,
}

impl Keyboard {
    pub(crate) fn reset(&mut self) {
        self.held = 0;
        self.cancel_repeat();
    }

    pub(crate) fn sync(&mut self, pressed: [u64; 4]) {
        self.held = (pressed[0xe0 / 64] >> (0xe0 % 64)) as u8;
        self.cancel_repeat();
    }

    pub(crate) fn modifiers(&self) -> u16 {
        let mut modifiers = self.locks;
        for (mask, flag) in [(0x11, CTRL), (0x22, SHIFT), (0x44, ALT), (0x88, META)] {
            if self.held & mask != 0 {
                modifiers |= flag;
            }
        }
        modifiers
    }

    pub(crate) fn leds(&self) -> u8 {
        u8::from(self.locks & NUM_LOCK != 0)
            | (u8::from(self.locks & CAPS_LOCK != 0) << 1)
            | (u8::from(self.locks & SCROLL_LOCK != 0) << 2)
    }

    pub(crate) fn press(&mut self, usage: u16, down: bool, now: Duration) -> Option<char> {
        if (0xe0..=0xe7).contains(&usage) {
            let mask = 1 << (usage - 0xe0);
            if down {
                self.held |= mask;
                if self.modifiers() & (CTRL | ALT | META) != 0 {
                    self.cancel_repeat();
                }
            } else {
                self.held &= !mask;
            }
            return None;
        }
        if !down {
            if self.repeating.is_some_and(|(key, _)| key == usage) {
                self.cancel_repeat();
            }
            return None;
        }
        match usage {
            0x39 => self.locks ^= CAPS_LOCK,
            0x47 => self.locks ^= SCROLL_LOCK,
            0x53 => self.locks ^= NUM_LOCK,
            _ => {
                self.cancel_repeat();
                if self.modifiers() & (CTRL | ALT | META) != 0 {
                    return None;
                }
                let text = self.text(usage);
                if text.is_some() || matches!(usage, 0x2a | 0x4a..=0x52 | 0x59..=0x63) {
                    self.repeating = Some((usage, now.saturating_add(REPEAT_DELAY)));
                }
                return text;
            }
        }
        None
    }

    pub(crate) fn deadline(&self) -> Option<Duration> {
        self.repeating.map(|(_, at)| at)
    }

    pub(crate) fn repeat(&mut self, now: Duration) -> Option<(u16, Option<char>)> {
        let (usage, at) = self.repeating?;
        if now < at {
            return None;
        }
        self.repeating = Some((usage, now.saturating_add(REPEAT_INTERVAL)));
        Some((usage, self.text(usage)))
    }

    pub(crate) fn cancel_repeat(&mut self) {
        self.repeating = None;
    }

    fn text(&self, usage: u16) -> Option<char> {
        let shift = self.modifiers() & SHIFT != 0;
        let byte = match usage {
            0x04..=0x1d => {
                let upper = shift ^ (self.locks & CAPS_LOCK != 0);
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
            0x59..=0x63 if (self.locks & NUM_LOCK != 0) ^ shift => {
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
}
