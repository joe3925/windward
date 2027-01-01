use super::notify;
use crate::{Desktop, Desktops, Yield};
use alloc::sync::Arc;
use core::time::Duration;
use spin::mutex::Mutex;
use user_api::input::InputStream;
use user_api::io::BlockingQueue;
use user_api::message::MessageQueue;
use user_api::system::monotonic;
use user_api::user_types::device::input::{
    CAP_KEYBOARD, DEVICE_ADDED, DEVICE_REMOVED, InputEvent, KEY, POINTER, RESET,
};
use user_api::{Error, Handle};
use user_std::io::Events;
use user_std::object::input_path;
use user_std::service::Result;
use windward_protocol::input::{DEVICE_CHANGES, NO_LEGACY, RAW_KEYBOARD, RAW_POINTER};
use windward_protocol::window::Event;

pub(crate) struct Worker {
    pub desktops: Arc<Mutex<Desktops, Yield>>,
    pub io: BlockingQueue,
    pub events: Events,
    pub notifications: MessageQueue,
    pub repaint: Handle,
    pub stream: Option<InputStream>,
}

impl Worker {
    pub(crate) fn run(&mut self) -> Result<()> {
        let mut epoch = 0;
        let mut retry = Duration::ZERO;
        let mut resync = true;
        let mut waiting = false;
        let mut deadline: Option<Duration> = None;
        let mut events = [InputEvent::default(); 32];
        loop {
            if deadline != Some(Duration::ZERO) {
                if !waiting {
                    self.events.queue(1, &self.notifications)?;
                    waiting = true;
                }
                let timeout = match deadline {
                    Some(at) => Some(at.saturating_sub(monotonic()?)),
                    None => None,
                };
                if self.events.next(timeout)?.is_some() {
                    waiting = false;
                    while self.notifications.discard()? {}
                }
            }
            deadline = None;
            let now = monotonic()?;
            let mut desks = self.desktops.lock();
            if desks.shutdown {
                return Ok(());
            }
            let session = desks.active;
            if session.is_none() && !desks.login.seat.active {
                continue;
            }
            if epoch != desks.epoch {
                epoch = desks.epoch;
                resync = true;
                retry = Duration::ZERO;
            }
            if self.stream.as_ref().is_some_and(|stream| !stream.is_live()) {
                desks
                    .desktop_mut(session)
                    .ok_or(Error::InvalidData)?
                    .reset();
                resync = true;
                retry = Duration::ZERO;
                drop(desks);
                self.stream = None;
                deadline = Some(Duration::ZERO);
                continue;
            }
            let mut initial = None;
            if resync && now >= retry {
                drop(desks);
                if let Some(stream) = &mut self.stream {
                    match stream.resync(&mut self.io) {
                        Ok(snapshot) => initial = Some(snapshot),
                        Err(_) => retry = now + Duration::from_millis(10),
                    }
                } else if let Ok(path) = input_path()
                    && let Ok((stream, snapshot)) =
                        InputStream::acquire(&mut self.io, &path, &self.notifications)
                {
                    self.stream = Some(stream);
                    initial = Some(snapshot);
                } else {
                    retry = now + Duration::from_secs(1);
                }
                desks = self.desktops.lock();
                if desks.shutdown {
                    return Ok(());
                }
                if epoch != desks.epoch || desks.active != session {
                    deadline = Some(Duration::ZERO);
                    continue;
                }
            }
            let desktop = desks.desktop_mut(session).ok_or(Error::InvalidData)?;
            let redraw = desktop.redraw;
            let mut leds = None;
            if let Some(mut snapshot) = initial {
                if session.is_none() {
                    snapshot.pressed = [0; 4];
                    snapshot.buttons = 0;
                }
                if let Some(previous) = desktop.seat.state {
                    if !desktop.exclusive() {
                        let dx = snapshot.total_x.wrapping_sub(previous.total_x);
                        let dy = snapshot.total_y.wrapping_sub(previous.total_y);
                        desktop.seat.move_pointer(
                            dx.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                            dy.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                        );
                    }
                    desktop.reset();
                } else if session.is_some() {
                    desktop.seat.masked_keys = snapshot.pressed;
                    desktop.seat.masked_buttons = snapshot.buttons;
                    leds = Some(desktop.seat.keyboard.leds());
                }
                for (keys, masked) in snapshot
                    .pressed
                    .iter_mut()
                    .zip(&mut desktop.seat.masked_keys)
                {
                    *masked &= *keys;
                    *keys &= !*masked;
                }
                desktop.seat.masked_buttons &= snapshot.buttons;
                snapshot.buttons &= !desktop.seat.masked_buttons;
                desktop.seat.keyboard.sync(snapshot.pressed);
                desktop.seat.blocked = snapshot.pressed;
                desktop.seat.state = Some(snapshot);
                resync = false;
            }
            if !resync {
                let stream = self.stream.as_mut().ok_or(Error::InvalidData)?;
                match stream.read(&mut events) {
                    Ok(count) => {
                        if session.is_none() {
                            for event in &events[..count] {
                                if event.kind == POINTER {
                                    desktop
                                        .seat
                                        .move_pointer(event.data[0] as i32, event.data[1] as i32);
                                    if let Some(state) = &mut desktop.seat.state {
                                        state.apply(event);
                                    }
                                }
                            }
                        } else if count != 0 {
                            leds = desktop.dispatch(&events[..count], now)?.or(leds);
                        }
                    }
                    Err(error) => {
                        resync = true;
                        retry = match error {
                            Error::Overflow | Error::Closed => Duration::ZERO,
                            _ => now + Duration::from_millis(10),
                        };
                    }
                }
            }
            deadline = desktop.tick(now);
            if let Some(frame) = desktop.update_cursor(now) {
                deadline = Some(deadline.map_or(frame, |d| d.min(frame)));
            }
            let repaint = !redraw && desktop.redraw;
            drop(desks);
            if repaint {
                notify(&self.repaint)?;
            }
            if let Some(leds) = leds
                && let Some(stream) = &self.stream
            {
                let _ = stream.set_leds(&mut self.io, leds);
            }
            if resync {
                deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
            } else if let Some(stream) = &self.stream
                && !stream.arm()
            {
                deadline = Some(Duration::ZERO);
            }
        }
    }
}

impl Desktop {
    fn dispatch(&mut self, events: &[InputEvent], now: Duration) -> Result<Option<u8>> {
        let mut state = self.seat.state.ok_or(Error::InvalidData)?;
        let leds = self.seat.keyboard.leds();
        let mut update_leds = false;
        for mut event in events.iter().copied() {
            let mut data = event.data;
            match event.kind {
                KEY if data[0] < 256 => {
                    let held = &mut self.seat.masked_keys[data[0] as usize / 64];
                    let mask = 1u64 << (data[0] % 64);
                    if *held & mask != 0 {
                        if data[1] == 0 {
                            *held &= !mask;
                        }
                        continue;
                    }
                }
                POINTER => {
                    let buttons = data[4];
                    let hidden = data[5] & self.seat.masked_buttons != 0;
                    data[4] &= !self.seat.masked_buttons;
                    data[5] &= !self.seat.masked_buttons;
                    self.seat.masked_buttons &= buttons;
                    if hidden && data[..4] == [0; 4] && data[5] == 0 {
                        continue;
                    }
                    event.data = data;
                }
                RESET | DEVICE_REMOVED => {
                    self.seat.masked_keys = [0; 4];
                    self.seat.masked_buttons = 0;
                }
                DEVICE_ADDED if data[0] & CAP_KEYBOARD != 0 => update_leds = true,
                _ => {}
            }
            state.apply(&event);
            self.seat.state = Some(state);
            if event.kind != POINTER || data[2] != 0 || data[3] != 0 || data[5] != 0 {
                self.flush_motion();
            }
            let mut changed = 0;
            let mut moved = false;
            let raw_flag = match event.kind {
                KEY if data[0] < 256 => {
                    let blocked = &mut self.seat.blocked[data[0] as usize / 64];
                    let mask = 1u64 << (data[0] % 64);
                    if *blocked & mask != 0 {
                        if data[1] == 0 {
                            *blocked &= !mask;
                            self.seat.keyboard.press(data[0] as u16, false, now);
                        }
                        continue;
                    }
                    RAW_KEYBOARD
                }
                POINTER => {
                    if !self.exclusive() {
                        moved = self.seat.move_pointer(data[0] as i32, data[1] as i32);
                        self.hover();
                        changed = data[5];
                        if changed & data[4] != 0
                            && let Some(id) = self.seat.hover
                        {
                            self.focus(Some(id));
                            self.seat.drag = true;
                        }
                    }
                    RAW_POINTER
                }
                DEVICE_ADDED | DEVICE_REMOVED => DEVICE_CHANGES,
                RESET => {
                    self.reset();
                    self.seat.state = Some(state);
                    continue;
                }
                _ => continue,
            };
            let focus = self.seat.focus;
            let mut suppress = false;
            if let Some(id) = focus
                && let Some(window) = self.window(id)
                && let Some(raw) = &mut window.raw
                && raw.flags & raw_flag != 0
            {
                raw.report(event);
                suppress = raw.flags & NO_LEGACY != 0;
            }
            match event.kind {
                KEY => {
                    let usage = data[0] as u16;
                    let pressed = data[1] != 0;
                    let text = self.seat.keyboard.press(usage, pressed, now);
                    let modifiers = self.seat.keyboard.modifiers();
                    if suppress || focus.is_none() {
                        self.seat.keyboard.cancel_repeat();
                    } else if let Some(id) = focus
                        && let Some(window) = self.window(id)
                    {
                        if pressed {
                            window.key(usage, modifiers, false, text);
                        } else {
                            window.event(Event::KeyUp { usage, modifiers });
                        }
                    }
                }
                POINTER if !self.exclusive() => {
                    let position = self.seat.pointer;
                    if let Some(id) = self.seat.hover
                        && !(suppress && focus == Some(id))
                        && let Some(window) = self.window(id)
                    {
                        let x = position.0.saturating_sub(window.bounds.x);
                        let y = position.1.saturating_sub(window.bounds.y);
                        if moved && changed == 0 && data[2] == 0 && data[3] == 0 {
                            self.seat.motion = Some((id, x, y));
                            continue;
                        }
                        if moved {
                            window.event(Event::PointerMoved { x, y });
                        }
                        while changed != 0 {
                            let button = 1 << changed.trailing_zeros();
                            changed &= changed - 1;
                            window.event(if data[4] & button != 0 {
                                Event::ButtonDown { button, x, y }
                            } else {
                                Event::ButtonUp { button, x, y }
                            });
                        }
                        if data[2] != 0 || data[3] != 0 {
                            window.event(Event::Scroll {
                                x: data[2] as i32,
                                y: data[3] as i32,
                            });
                        }
                    }
                    if data[4] == 0 && self.seat.drag {
                        self.seat.drag = false;
                        self.hover();
                    }
                }
                DEVICE_REMOVED => {
                    self.reset();
                    self.seat.state = Some(state);
                }
                _ => {}
            }
        }
        let current = self.seat.keyboard.leds();
        Ok((update_leds || current != leds).then_some(current))
    }
}
