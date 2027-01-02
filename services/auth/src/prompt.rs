use alloc::{format, string::String, vec, vec::Vec};
use core::convert::Infallible;
use embedded_graphics::{
    mono_font::{MonoTextStyle, ascii::FONT_6X10},
    pixelcolor::BinaryColor,
    prelude::*,
    text::{Baseline, Text},
};
use user_std::service;
use user_std::window::Window;
use windward_accounts::{Account, Database};
use zeroize::{Zeroize, Zeroizing};

#[derive(Default)]
pub struct Prompt {
    pub user: String,
    pub password: Zeroizing<String>,
    pub entering_password: bool,
    pub failed: bool,
    pub detail: String,
}

struct Canvas(Vec<u8>);

impl OriginDimensions for Canvas {
    fn size(&self) -> Size {
        Size::new(248, 152)
    }
}

impl DrawTarget for Canvas {
    type Color = BinaryColor;
    type Error = Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<BinaryColor>>>(
        &mut self,
        iter: I,
    ) -> Result<(), Infallible> {
        for Pixel(point, _) in iter {
            if (0..248).contains(&point.x) && (0..152).contains(&point.y) {
                self.0[point.y as usize * 248 + point.x as usize] = 244;
            }
        }
        Ok(())
    }
}

impl Prompt {
    pub fn paint(&self, window: &mut Window, consent: bool) -> service::Result<()> {
        let pixels = self.bitmap(consent);
        let mut frame = window.begin_paint()?;
        for (y, row) in frame.rows_mut().enumerate() {
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = if y < 304 && x < 496 {
                    u32::from(pixels[(y / 2) * 248 + x / 2]) * 0x010101
                } else {
                    0
                };
            }
        }
        frame.present()?;
        Ok(())
    }

    pub fn bitmap(&self, consent: bool) -> Vec<u8> {
        let mut canvas = Canvas(vec![30; 248 * 152]);
        let style = MonoTextStyle::new(&FONT_6X10, BinaryColor::On);
        let title = if self.detail.is_empty() {
            "Windward   /   Sign in"
        } else if consent {
            "Administrator approval"
        } else {
            "Administrator credentials"
        };
        let mut lines = vec![title.into()];
        if !self.detail.is_empty() {
            lines.extend(
                self.detail
                    .as_bytes()
                    .chunks(38)
                    .take(5)
                    .map(|line| String::from_utf8_lossy(line).into_owned()),
            );
        }
        if consent {
            lines.push("Y  Allow     Esc  Deny".into());
        } else {
            lines.push(format!(
                "User  {}{}",
                self.user,
                if self.entering_password { "" } else { "_" }
            ));
            lines.push(format!(
                "Pass  {}{}",
                "*".repeat(self.password.len().min(28)),
                if self.entering_password { "_" } else { "" }
            ));
            lines.push(
                if self.failed {
                    "Sign-in failed. Try again."
                } else {
                    "Tab  Next field    Enter  Continue"
                }
                .into(),
            );
        }
        for (i, line) in lines.iter().enumerate() {
            let _ =
                Text::with_baseline(line, Point::new(9, 8 + 15 * i as i32), style, Baseline::Top)
                    .draw(&mut canvas);
        }
        canvas.0
    }

    pub fn input<'a>(
        &mut self,
        usage: u16,
        text: Option<char>,
        db: &'a Database,
        admin: bool,
    ) -> Option<&'a Account> {
        match usage {
            0x2b => self.entering_password = !self.entering_password,
            0x28 | 0x58 if !self.entering_password => self.entering_password = true,
            0x28 | 0x58 => {
                let result = db.accounts.iter().find(|a| {
                    a.name.eq_ignore_ascii_case(&self.user)
                        && (!admin || a.administrator())
                        && a.verify(self.password.as_bytes())
                });
                self.password.zeroize();
                self.failed = result.is_none();
                return result;
            }
            0x2a => {
                if self.entering_password {
                    self.password.pop();
                } else {
                    self.user.pop();
                }
            }
            _ => {
                if let Some(ch) = text.filter(|c| c.is_ascii() && !c.is_control()) {
                    if self.entering_password && self.password.len() < 128 {
                        self.password.push(ch)
                    } else if !self.entering_password && self.user.len() < 32 {
                        self.user.push(ch)
                    }
                }
            }
        }
        None
    }
}
