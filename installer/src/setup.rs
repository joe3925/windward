use crate::screen::{BLACK, GRAY, Screen, WHITE};
use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::ops::Range;
use installer::{Action, BASIC, EFI, Installation, Installer, Scheme};
use spin::Mutex;
use user_rt::spawn_thread;
use user_std::input::move_pointer;
use user_std::log;
use windward_accounts::{Account, Database};
use windward_protocol::window::{CAPS_LOCK, SHIFT, key_text};
use zeroize::{Zeroize, Zeroizing};

struct Row {
    drive: usize,
    action: Action,
    name: String,
    size: String,
    status: &'static str,
}

pub enum InstallUpdate {
    Progress {
        stage: &'static str,
        percent: u64,
        path: String,
    },
    Finished(Result<(), String>),
}

pub struct Setup {
    pub installing: Option<Arc<Mutex<Option<InstallUpdate>>>>,
    pub screen: Screen,
    media: Option<Installer>,
    rows: Vec<Row>,
    cursor: usize,
    pending: Option<Installation>,
    error: String,
    finished: bool,
    account: Option<Database>,
    fields: [Zeroizing<String>; 3],
    field: usize,
    caps: bool,
}

impl Setup {
    pub fn scan(screen: Screen) -> Self {
        let mut setup = Self {
            installing: None,
            screen,
            rows: Vec::new(),
            media: None,
            cursor: 0,
            pending: None,
            error: String::new(),
            finished: false,
            account: None,
            fields: Default::default(),
            field: 0,
            caps: false,
        };
        setup.account_prompt();
        setup
    }
    fn account_prompt(&mut self) {
        let s = &mut self.screen;
        s.frame("Create the administrator account", "");
        for (i, label) in ["Username", "Password", "Confirm password"]
            .iter()
            .enumerate()
        {
            let y = 124 + i as u32 * 52;
            s.text(22, y, if self.field == i { WHITE } else { GRAY }, label);
            let value = if i == 0 {
                self.fields[0].to_string()
            } else {
                "*".repeat(self.fields[i].len().min(32))
            };
            s.text(
                204,
                y,
                WHITE,
                &format!("{value}{}", if self.field == i { "_" } else { "" }),
            );
        }
        s.text(
            22,
            296,
            GRAY,
            "The password is optional. Use up to 128 characters.",
        );
        s.text(22, 332, WHITE, &self.error);
    }
    fn refresh(&mut self) {
        let screen = &mut self.screen;
        screen.frame("Finding disks...", "");
        screen.present();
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
        let x = (self.screen.pointer.0 as u32).checked_sub(self.screen.left)?;
        let y = (self.screen.pointer.1 as u32).checked_sub(self.screen.top)?;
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

    pub fn draw(&mut self) {
        if let Some(job) = &self.installing {
            let update = job.lock().take();
            match update {
                None => return,
                Some(InstallUpdate::Progress {
                    stage,
                    percent,
                    path,
                }) => {
                    self.screen.progress(stage, percent, &path);
                    return;
                }
                Some(InstallUpdate::Finished(result)) => {
                    self.installing = None;
                    match result {
                        Ok(()) => {
                            self.finished = true;
                            self.screen.frame("Installation complete", "");
                            let y = self.screen.height / 2 - 32;
                            self.screen
                                .text(40, y, WHITE, "Remove the installation media.");
                            self.screen
                                .text(40, y + 32, WHITE, "Restart the computer manually.");
                            log!("installer: completed");
                            return;
                        }
                        Err(error) => {
                            self.error =
                                format!("Installation failed. Press R to scan again. {error}");
                            log!("installer: {}", self.error);
                        }
                    }
                }
            }
        }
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

    pub fn pointer(&mut self, dx: i64, dy: i64, click: bool) {
        let previous = self.hovered();
        let screen = &mut self.screen;
        move_pointer(&mut screen.pointer, screen.pointer_max, dx, dy);
        if self.account.is_some()
            && self.installing.is_none()
            && self.pending.is_none()
            && !self.finished
        {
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
    }

    pub fn key(&mut self, key: u32, shift: bool) {
        if self.account.is_none() {
            self.error.clear();
            let code = key as u16;
            match code {
                0x39 => self.caps = !self.caps,
                0x2b => self.field = (self.field + 1) % 3,
                0x28 | 0x58 if self.field < 2 => self.field += 1,
                0x2a => {
                    self.fields[self.field].pop();
                }
                0x28 | 0x58 => {
                    if self.fields[1] != self.fields[2] {
                        self.error = "Passwords do not match.".into();
                    } else {
                        self.screen.frame("Preparing the account", "");
                        self.screen.present();
                        match Account::new(1000, &self.fields[0], true, self.fields[1].as_bytes()) {
                            Ok(account) => self.account = Some(Database::initial(account)),
                            Err(error) => self.error = error.into(),
                        }
                    }
                    self.fields[1].zeroize();
                    self.fields[2].zeroize();
                    if self.account.is_some() {
                        return self.refresh();
                    }
                    self.field = 0;
                }
                _ => {
                    if let Some(ch) = key_text(
                        code,
                        u16::from(shift) * SHIFT | u16::from(self.caps) * CAPS_LOCK,
                    ) && !ch.is_control()
                        && self.fields[self.field].len() < if self.field == 0 { 32 } else { 128 }
                    {
                        self.fields[self.field].push(ch)
                    }
                }
            }
            return self.account_prompt();
        }
        if self.finished || self.installing.is_some() {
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
                    self.screen.progress("Preparing volumes", 0, "");
                    self.screen.present();
                    let mut media = self.media.take().unwrap();
                    let account = self.account.as_ref().unwrap().clone();
                    self.rows.clear();
                    self.cursor = 0;
                    let job = Arc::new(Mutex::new(None));
                    let worker = job.clone();
                    if let Err(error) = spawn_thread(move || {
                        let result = media
                            .install(plan, &account, |stage, percent, path| {
                                let path = if path.is_empty() {
                                    String::new()
                                } else {
                                    format!("\\{}", path.replace('/', "\\"))
                                };
                                *worker.lock() = Some(InstallUpdate::Progress {
                                    stage,
                                    percent,
                                    path,
                                });
                            })
                            .map_err(|error| error.to_string());
                        *worker.lock() = Some(InstallUpdate::Finished(result));
                        Ok(())
                    }) {
                        *job.lock() = Some(InstallUpdate::Finished(Err(error.to_string())));
                    }
                    self.installing = Some(job);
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
