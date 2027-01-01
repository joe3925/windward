use crate::screen::{BLACK, GRAY, Screen, WHITE};
use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::ops::Range;
use installer::{Action, BASIC, EFI, Installation, Installer, Scheme};
use user_api::user_types::device::input::{InputEvent, POINTER};
use user_std::log;

struct Row {
    drive: usize,
    action: Action,
    name: String,
    size: String,
    status: &'static str,
}

pub struct Setup {
    pub screen: Screen,
    media: Option<Installer>,
    rows: Vec<Row>,
    cursor: usize,
    pending: Option<Installation>,
    error: String,
    finished: bool,
}

impl Setup {
    pub fn scan(screen: Screen) -> Self {
        let mut setup = Self {
            screen,
            rows: Vec::new(),
            media: None,
            cursor: 0,
            pending: None,
            error: String::new(),
            finished: false,
        };
        setup.refresh();
        setup
    }
    fn refresh(&mut self) {
        let screen = &mut self.screen;
        screen.frame("Finding disks...", "");
        screen.present(false);
        let mut rows = Vec::new();
        let mut cursor = None;
        let mut error = String::new();
        let media = match Installer::scan() {
            Ok(media) => {
                for (index, drive) in media.drives().iter().enumerate() {
                    let disk = &drive.disk;
                    let layout = &drive.layout;
                    if !disk.read_only && layout.scheme == Scheme::Blank {
                        cursor.get_or_insert(rows.len());
                    }
                    let size =
                        |blocks| format!("{} MiB", blocks * u64::from(disk.block_size) / 1048576);
                    let status = if disk.system {
                        "Install media"
                    } else if disk.read_only {
                        "Read only"
                    } else if layout.partitions.iter().any(|p| p.kind == EFI) {
                        "EFI present"
                    } else {
                        match layout.scheme {
                            Scheme::Blank => "Empty disk",
                            Scheme::Gpt => "GPT",
                            Scheme::Mbr => "MBR",
                            Scheme::Unknown => "Unknown",
                        }
                    };
                    rows.push(Row {
                        drive: index,
                        action: Action::Install,
                        name: format!("Disk {index}"),
                        size: size(disk.blocks),
                        status,
                    });
                    if !disk.read_only {
                        for part in &layout.partitions {
                            if part.kind == BASIC {
                                cursor.get_or_insert(rows.len());
                            }
                            let name: String = part
                                .name
                                .chars()
                                .filter(|c| c.is_ascii_graphic() || *c == ' ')
                                .take(12)
                                .collect();
                            rows.push(Row {
                                drive: index,
                                action: Action::InstallVolume(part.number),
                                name: format!("  Part {}  {name}", part.number),
                                size: size(part.blocks),
                                status: if part.kind == EFI {
                                    "EFI system"
                                } else if part.kind == BASIC {
                                    "Basic data"
                                } else {
                                    "Other"
                                },
                            });
                        }
                    }
                }
                Some(media)
            }
            Err(e) => {
                error = e.to_string();
                log!("installer: {error}");
                None
            }
        };
        self.rows = rows;
        self.media = media;
        self.cursor = cursor.unwrap_or(0);
        self.error = error;
        self.draw();
    }

    fn visible(&self) -> Range<usize> {
        let count = ((self.screen.height - 230) / 26) as usize;
        let first = (self.cursor + 1).saturating_sub(count);
        first..(first + count).min(self.rows.len())
    }

    fn hovered(&self) -> Option<usize> {
        let (x, y) = self.screen.pointer;
        if !(12..self.screen.width - 12).contains(&x) {
            return None;
        }
        self.visible().nth((y.checked_sub(126)? / 26) as usize)
    }

    fn draw_row(&mut self, index: usize, hovered: bool) {
        let y = 126 + (index - self.visible().start) as u32 * 26;
        let row = &self.rows[index];
        let s = &mut self.screen;
        let (background, color) = match (index == self.cursor, hovered) {
            (true, true) => (WHITE, BLACK),
            (true, false) => (GRAY, BLACK),
            (false, true) => (0x444444, WHITE),
            (false, false) => (BLACK, WHITE),
        };
        s.rect(12, y, s.width - 24, 26, background);
        s.text(24, y + 3, color, &row.name);
        s.text(s.width - 310, y + 3, color, &row.size);
        s.text(s.width - 164, y + 3, color, row.status);
    }

    fn draw(&mut self) {
        let s = &mut self.screen;
        let w = s.width;
        let h = s.height;
        s.frame(
            "Select installation target",
            "Up/Down:Move   Enter:Install   F:Erase disk   R:Rescan",
        );
        s.text(24, 92, GRAY, "Disk / Partition");
        s.text(w - 310, 92, GRAY, "Size");
        s.text(w - 164, 92, GRAY, "Type");
        s.rect(5, 118, w - 10, 1, GRAY);
        let hovered = self.hovered();
        for index in self.visible() {
            self.draw_row(index, hovered == Some(index));
        }
        let cols = (w - 48) as usize / 10;
        for (i, line) in self.error.as_bytes().chunks(cols).take(3).enumerate() {
            self.screen.text(
                24,
                h - 100 + i as u32 * 22,
                WHITE,
                &String::from_utf8_lossy(line),
            );
        }
    }

    pub fn input(&mut self, event: &InputEvent, click: bool) {
        if event.kind == POINTER {
            let previous = self.hovered();
            let s = &mut self.screen;
            let x = s
                .pointer
                .0
                .saturating_add_signed(event.data[0] as i32)
                .min(s.width - 1);
            let y = s
                .pointer
                .1
                .saturating_add_signed(event.data[1] as i32)
                .min(s.height - 1);
            s.pointer = (x, y);
            if self.pending.is_none() && !self.finished {
                let hovered = self.hovered();
                if click && let Some(index) = hovered {
                    self.cursor = index;
                    self.error.clear();
                    self.draw();
                } else if previous != hovered {
                    if let Some(index) = previous {
                        self.draw_row(index, false);
                    }
                    if let Some(index) = hovered {
                        self.draw_row(index, true);
                    }
                }
            }
        } else {
            self.key(event.data[0]);
        }
    }

    fn key(&mut self, key: u32) {
        if self.finished {
            return;
        }
        if let Some(plan) = self.pending.take() {
            match key {
                0x29 => self.draw(),
                0x43 => {
                    self.screen.frame(
                        "Installing Windward",
                        "Keep the installation media connected.",
                    );
                    self.screen.progress("Preparing volumes", 0);
                    let media = self.media.as_mut().unwrap();
                    match media.install(plan, |stage, value| self.screen.progress(stage, value)) {
                        Ok(()) => {
                            self.finished = true;
                            self.screen.frame("Installation complete", "");

                            let y = self.screen.height / 2 - 32;
                            self.screen
                                .text(40, y, WHITE, "Remove the installation media.");
                            self.screen
                                .text(40, y + 32, WHITE, "Restart the computer manually.");
                            log!("installer: completed");
                        }
                        Err(e) => {
                            self.media = None;
                            self.rows.clear();
                            self.cursor = 0;
                            self.error = format!("Installation failed. Press R to scan again. {e}");
                            log!("installer: {}", self.error);
                            self.draw();
                        }
                    }
                }
                _ => self.pending = Some(plan),
            }
            return;
        }
        self.error.clear();
        match key {
            0x15 => return self.refresh(),
            0x52 => self.cursor = self.cursor.saturating_sub(1),
            0x51 => self.cursor = (self.cursor + 1).min(self.rows.len().saturating_sub(1)),
            0x28 | 0x09 => {
                let Some(media) = &self.media else { return };
                let row = &self.rows[self.cursor];
                let disk = &media.drives()[row.drive].disk;
                let erase = key == 0x09;
                let action = if erase {
                    Action::ReformatAndInstall
                } else {
                    row.action
                };
                match media.prepare(&disk.path, action) {
                    Err(e) => self.error = e.to_string(),
                    Ok(plan) => {
                        self.pending = Some(plan);
                        let s = &mut self.screen;
                        s.frame(
                            if erase {
                                "Erase disk and install?"
                            } else {
                                "Confirm installation"
                            },
                            "Esc:Cancel    F10:Confirm and install",
                        );
                        s.text(
                            24,
                            146,
                            WHITE,
                            &format!(
                                "Disk {}    {} MiB",
                                row.drive,
                                disk.blocks * u64::from(disk.block_size) / 1048576
                            ),
                        );
                        s.text(
                            24,
                            180,
                            GRAY,
                            &format!(
                                "Device  {}",
                                disk.path.rsplit('\\').next().unwrap_or_default()
                            ),
                        );
                        if erase {
                            s.text(
                                24,
                                238,
                                WHITE,
                                "All partitions on this disk will be erased.",
                            );
                            s.text(24, 274, WHITE, "This includes any existing EFI partition.");
                        } else if row.action == Action::Install {
                            s.text(24, 238, WHITE, "Setup will initialize the entire disk.");
                            s.text(
                                24,
                                274,
                                WHITE,
                                "Setup will create EFI and Windward partitions.",
                            );
                        } else {
                            s.text(24, 218, WHITE, &format!("{}    {}", row.name, row.size));
                            s.text(24, 262, WHITE, "Setup will erase the selected partition.");
                            s.text(24, 294, GRAY, "EFI may use space from this partition.");
                        }
                        s.text(24, s.height - 100, WHITE, "You cannot undo this operation.");
                        return;
                    }
                }
            }
            _ => return,
        }
        self.draw();
    }
}
