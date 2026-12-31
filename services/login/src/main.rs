#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

use core::time::Duration;
use embedded_graphics::framebuffer::Framebuffer;
use embedded_graphics::mono_font::{MonoTextStyle, ascii::FONT_10X20};
use embedded_graphics::pixelcolor::{Gray8, GrayColor, raw::LittleEndian};
use embedded_graphics::prelude::{Drawable, Point};
use embedded_graphics::text::{Baseline, Text};
use user_api::Handle;
use user_api::message::{Grant, Message};
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent};
use windward_protocol::session::{GRAY8_BITMAP, LOGIN_BIND, LOGIN_BOUND, PROMPT, SWITCH};

user_rt::service_entry!(run);

const MANAGER_EXIT: u64 = 1;
const DESKTOP_EXIT: u64 = 2;
const RETRY: Duration = Duration::from_millis(250);
const TERMINAL: [u8; 8] = 1u64.to_le_bytes();
const LABEL: &str = "auth";
const WIDTH: usize = FONT_10X20.character_size.width as usize * LABEL.len();
const HEIGHT: usize = FONT_10X20.character_size.height as usize;

struct Login {
    bitmap: [u8; 3 + WIDTH * HEIGHT],
    manager: Option<(u64, Handle)>,
    bound: bool,
    drawn: bool,
    switch: Option<&'static [u8]>,
    retry_at: Duration,
}

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let mut frame = Framebuffer::<Gray8, _, LittleEndian, WIDTH, HEIGHT, { WIDTH * HEIGHT }>::new();
    let style = MonoTextStyle::new(&FONT_10X20, Gray8::WHITE);
    Text::with_baseline(LABEL, Point::zero(), style, Baseline::Top).draw(&mut frame)?;
    let mut bitmap = [0; 3 + WIDTH * HEIGHT];
    bitmap[..3].copy_from_slice(&[WIDTH as u8, HEIGHT as u8, 3]);
    bitmap[3..].copy_from_slice(frame.data());

    let mut dispatcher = Dispatcher::new(4)?;
    Endpoint::Login.publish_inbox(&service.inbox)?;
    dispatcher.on_service(service, Login::service_event)?;
    dispatcher.before_wait(Login::retry);
    dispatcher.spawn(Login {
        bitmap,
        manager: None,
        bound: false,
        drawn: false,
        switch: None,
        retry_at: Duration::ZERO,
    })?;
    Ok(())
}

impl Login {
    fn service_event(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        event: ServiceEvent,
    ) -> Result<()> {
        match event {
            ServiceEvent::Shutdown => {
                dispatcher.stop();
                return Ok(());
            }
            ServiceEvent::Message(packet)
                if self
                    .manager
                    .as_ref()
                    .is_some_and(|(pid, _)| packet.sender == *pid)
                    && packet.attachment.is_none() =>
            {
                match packet.kind {
                    LOGIN_BOUND if packet.data.is_empty() => self.bound = true,
                    PROMPT if self.bound && packet.data.is_empty() => self.switch = Some(&[]),
                    PROMPT if self.bound && packet.data == TERMINAL => {
                        self.switch = Some(&TERMINAL)
                    }
                    _ => return Ok(()),
                }
            }
            _ => return Ok(()),
        }
        self.retry_at = Duration::ZERO;
        Ok(())
    }

    fn retry(&mut self, dispatcher: &mut Dispatcher<Self>) -> Result<Option<Duration>> {
        let now = monotonic()?;
        if now >= self.retry_at {
            if !self.drawn
                && let Ok(windows) = Endpoint::LoginDesktop.open(0)
                && let Ok(QueueOwner { pid }) = windows.query()
                && let Ok(process) = open_process(pid)
                && Message::new(GRAY8_BITMAP, &self.bitmap, &[])?
                    .send(&windows)
                    .is_ok()
            {
                dispatcher.on_process(DESKTOP_EXIT, &process, |state, _, _| {
                    state.drawn = false;
                    state.retry_at = Duration::ZERO;
                    Ok(())
                })?;
                self.drawn = true;
            }
            if self.manager.is_none()
                && let Ok(control) = Endpoint::SessionControl.open(0)
                && let Ok(QueueOwner { pid }) = control.query()
                && let Ok(process) = open_process(pid)
            {
                dispatcher.on_process(MANAGER_EXIT, &process, |state, _, _| {
                    state.manager = None;
                    state.bound = false;
                    state.switch = None;
                    state.retry_at = Duration::ZERO;
                    Ok(())
                })?;
                self.manager = Some((pid, control));
            }
            if let Some((_, control)) = &self.manager {
                if !self.bound {
                    let grant = [Grant::queue(dispatcher.service()?.inbox.handle())];
                    let _ = Message::new(LOGIN_BIND, &[], &grant)?.send(control);
                } else if let Some(data) = self.switch
                    && Message::new(SWITCH, data, &[])?.send(control).is_ok()
                {
                    self.switch = None;
                }
            }
            self.retry_at = now + RETRY;
        }
        let pending = !self.drawn || !self.bound || self.switch.is_some();
        Ok(pending.then_some(self.retry_at))
    }
}
