#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

use core::time::Duration;
use user_api::Handle;
use user_api::message::{Grant, Message};
use user_api::object::{ObjectRights, Principal};
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent, identity};
use windward_protocol::session::{LOGIN_BIND, LOGIN_BOUND, PROMPT, SWITCH};

user_rt::service_entry!(run);

const MANAGER_EXIT: u64 = 1;
const RETRY: Duration = Duration::from_millis(250);
const TERMINAL: [u8; 8] = 1u64.to_le_bytes();

struct Login {
    manager: Option<(u64, Handle)>,
    bound: bool,
    switch: Option<&'static [u8]>,
    retry_at: Duration,
}

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let mut dispatcher = Dispatcher::new(3)?;
    service.inbox.handle().set_access(
        Principal::Identity(identity("desktopmgr")?),
        ObjectRights::OBSERVE,
    )?;
    Endpoint::Login.publish_inbox(
        &service.inbox,
        &[Principal::Identity(identity("sessionmgr")?)],
    )?;
    dispatcher.on_service(service, Login::service_event)?;
    dispatcher.before_wait(Login::retry);
    dispatcher.spawn(Login {
        manager: None,
        bound: false,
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
        let pending = !self.bound || self.switch.is_some();
        Ok(pending.then_some(self.retry_at))
    }
}
