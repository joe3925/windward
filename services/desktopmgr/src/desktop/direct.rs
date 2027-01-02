use super::Desktop;
use core::time::Duration;
use user_api::message::Message;
use user_std::object::Endpoint;
use windward_protocol::session::FULLSCREEN;
use windward_protocol::surface::{DIRECT, VERSION};
use windward_protocol::window::{Event, WindowMode};

#[derive(PartialEq, Eq)]
pub(super) enum Phase {
    Waiting,
    Starting,
    Active,
    Returning,
}

pub(crate) struct Direct {
    pub window: u64,
    pub output: u64,
    pub owner: u64,
    pub(super) phase: Phase,
    pub(super) deadline: Duration,
}

impl Desktop {
    pub(crate) fn end_direct(&mut self) {
        let Some(direct) = self.direct.take() else {
            return;
        };
        if let Some(w) = self.window(direct.window) {
            if w.mode == WindowMode::Fullscreen {
                w.mode = WindowMode::Normal;
                w.bounds = w.normal_bounds;
            }
            let data = [w.id, direct.output, 0].map(u64::to_le_bytes);
            let _ = Message::new(DIRECT, data.as_flattened(), &[])
                .and_then(|m| m.send(w.buffers.endpoint.as_ref().unwrap_or(&w.events)));
            w.event(Event::ConfigurationChanged);
        }
        self.seat.fullscreen = 0;
        self.restack();
        self.sync_surfaces();
    }

    pub(super) fn switch_writer(&mut self, session: u64, now: Duration) -> Option<Duration> {
        let direct = self.direct.as_mut()?;
        let target = self.windows.iter().find(|w| {
            w.id == direct.window
                && w.pid == direct.owner
                && !w.minimized
                && w.mode == WindowMode::Fullscreen
        });
        let leaving = target.is_none()
            || self.notice.is_some()
            || (self.seat.active && self.seat.focus != Some(direct.window));
        let request = |writer, window| {
            let data = [session, direct.output, writer, window].map(u64::to_le_bytes);
            Endpoint::SessionControl.open(0).is_ok_and(|queue| {
                Message::new(FULLSCREEN, data.as_flattened(), &[])
                    .and_then(|m| m.send(&queue))
                    .is_ok()
            })
        };
        match direct.phase {
            Phase::Waiting if leaving || now >= direct.deadline => {
                self.end_direct();
                return Some(now);
            }
            Phase::Waiting => {
                if let Some(w) = target
                    && w.buffers.suspended()
                {
                    let data = [w.id, direct.output, VERSION].map(u64::to_le_bytes);
                    if Message::new(DIRECT, data.as_flattened(), &[])
                        .and_then(|m| m.send(w.buffers.endpoint.as_ref().unwrap_or(&w.events)))
                        .is_err()
                        || !request(direct.owner, direct.window)
                    {
                        self.end_direct();
                        return Some(now);
                    }
                    direct.phase = Phase::Starting;
                    direct.deadline = now + Duration::from_secs(7);
                }
            }
            Phase::Active if !self.seat.active => {
                direct.phase = Phase::Returning;
                direct.deadline = now + Duration::from_secs(2);
            }
            Phase::Starting | Phase::Active if leaving || now >= direct.deadline => {
                if !request(0, 0) {
                    return Some(now + Duration::from_millis(16));
                }
                direct.phase = Phase::Returning;
                direct.deadline = now + Duration::from_secs(2);
            }
            Phase::Returning if now >= direct.deadline => {
                self.end_direct();
                return Some(now);
            }
            Phase::Active => return None,
            _ => {}
        }
        Some(direct.deadline)
    }
}
