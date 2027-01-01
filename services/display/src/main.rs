#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod outputs;

use alloc::vec::Vec;
use core::time::Duration;
use outputs::{Activation, Displays, MAX_OUTPUTS};
use user_api::io::{BlockingQueue, IoDomain};
use user_api::memory::Protection;
use user_api::message::{Message, MessageQueue, QueueConfig};
use user_api::object::Principal;
use user_api::system::monotonic;
use user_api::user_types::device::display::DisplayMode;
use user_api::user_types::object::QueueOwner;
use user_api::user_types::status::{MsgErr, SyscallError};
use user_api::{Error, Handle};
use user_rt::{Dispatcher, Startup};
use user_std::ipc::words;
use user_std::log;
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent};
use windward_protocol::display;

user_rt::service_entry!(run);

const MANAGER_EXIT: u64 = 3;
const INFORMATION: u64 = 4;
const PRESENTATION: u64 = 5;
const CONTROL: u64 = 6;
const WRITER_BASE: u64 = 7;
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_millis(500);

struct Request<const N: usize> {
    sender: u64,
    kind: u32,
    words: [u64; N],
    attachment: Option<Handle>,
}

impl<const N: usize> Request<N> {
    fn receive(queue: &mut MessageQueue) -> Result<Option<Self>> {
        let descriptor = queue.peek()?;
        let request = if descriptor.is_some_and(|d| {
            d.flags == 0 && d.length as usize == N * size_of::<u64>() && d.count <= 1
        }) {
            match queue.receive() {
                Ok(Some(mut message)) => {
                    let request = Self {
                        sender: message.descriptor().sender,
                        kind: message.descriptor().kind,
                        words: words(message.payload()).ok_or("invalid request length")?,
                        attachment: message.attachments[0].take(),
                    };
                    message.finish(false)?;
                    Some(request)
                }
                Ok(None)
                | Err(Error::Syscall(SyscallError::Message(MsgErr::NoMessageInQueue, _))) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        if descriptor.is_some() && request.is_none() {
            queue.discard()?;
        }
        Ok(request)
    }
}

struct InputBinding {
    id: u64,
    token: [u8; 16],
    queue: Option<Handle>,
    start_at: Option<Duration>,
}

struct Display {
    io: BlockingQueue,
    displays: Displays,
    manager: u64,
    input: Option<InputBinding>,
    refresh_at: Duration,
    generation: u64,
}

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let domain = IoDomain::new(0)?;
    let mut io = BlockingQueue::new(&domain)?;
    let mut dispatcher = Dispatcher::<Display>::with_domain(&domain, MAX_OUTPUTS + 6)?;
    let information = Endpoint::DisplayInformation.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    let presentation = Endpoint::DisplayPresentation.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    let control = Endpoint::DisplayControl.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    dispatcher.on_service(service, |display, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            display.stop_input();
            display.displays.lock(dispatcher);
            dispatcher.stop();
        }
        Ok(())
    })?;
    dispatcher.on_queue(INFORMATION, information, Display::information)?;
    dispatcher.on_queue(PRESENTATION, presentation, Display::presentation)?;
    dispatcher.on_queue(CONTROL, control, Display::control)?;
    dispatcher.before_wait(Display::refresh);

    let mut displays = Displays::default();
    if let Err(error) = displays.refresh(&mut io, &mut dispatcher) {
        log!("display: monitor manager unavailable ({error})");
        displays.invalidate(&mut dispatcher);
    }
    let started = monotonic()?;
    dispatcher.spawn(Display {
        io,
        displays,
        manager: 0,
        input: None,
        refresh_at: started + REFRESH_INTERVAL,
        generation: u64::try_from(started.as_nanos())?,
    })?;
    Ok(())
}

impl Display {
    fn stop_input(&mut self) {
        if let Some(binding) = self.input.take()
            && let Some(queue) = binding.queue
        {
            let _ = Message::new(display::STOP_INPUT, &binding.token, &[])
                .and_then(|message| message.send(&queue));
        }
    }

    fn refresh(&mut self, dispatcher: &mut Dispatcher<Self>) -> Result<Option<Duration>> {
        let now = monotonic()?;
        if now >= self.refresh_at {
            if self.displays.refresh(&mut self.io, dispatcher).is_err() {
                self.displays.invalidate(dispatcher);
            }
            self.refresh_at = now + REFRESH_INTERVAL;
        }
        let mut wake = self.refresh_at;
        self.displays.outputs.retain(|_, output| {
            if let Some((deadline, _)) = output.pending.as_ref() {
                if *deadline <= now {
                    return output.finish_switch(dispatcher).is_ok();
                }
                wake = wake.min(*deadline);
            }
            true
        });
        if let Some(binding) = &mut self.input
            && let Some(queue) = &binding.queue
        {
            let Some(output) = self.displays.outputs.get(&binding.id).filter(|output| {
                output.pending.is_none()
                    && output.active.as_ref().is_some_and(|writer| {
                        writer.activation.token == binding.token
                    })
            }) else {
                self.stop_input();
                return Ok(Some(wake));
            };
            if let Some(start_at) = binding.start_at
                && output.active.as_ref().is_some_and(|writer| writer.visible)
                && dispatcher.queue(CONTROL)?.peek()?.is_none()
                && dispatcher.service()?.inbox.peek()?.is_none()
            {
                if now >= start_at {
                    let mut data = [0; 24];
                    data[..16].copy_from_slice(&binding.token);
                    data[16..20].copy_from_slice(&output.mode.width.to_le_bytes());
                    data[20..].copy_from_slice(&output.mode.height.to_le_bytes());
                    binding.start_at = Message::new(display::START_INPUT, &data, &[])?
                        .send(queue)
                        .is_err()
                        .then_some(now + Duration::from_millis(10));
                }
                if let Some(retry) = binding.start_at {
                    wake = wake.min(retry);
                }
            }
        }
        Ok(Some(wake))
    }

    fn accept_manager(&mut self, dispatcher: &mut Dispatcher<Self>, sender: u64) -> Result<bool> {
        if sender == 0 {
            return Ok(false);
        }
        if sender == self.manager {
            return Ok(true);
        }
        if Endpoint::SessionControl.owner(0).ok() != Some(sender) {
            return Ok(false);
        }
        let Ok(process) = open_process(sender) else {
            return Ok(false);
        };
        if self.manager != 0 {
            dispatcher.cancel(MANAGER_EXIT)?;
            self.stop_input();
            self.displays.lock(dispatcher);
        }
        dispatcher.on_process(MANAGER_EXIT, &process, |display, dispatcher, _| {
            display.manager = 0;
            display.stop_input();
            display.displays.lock(dispatcher);
            Ok(())
        })?;
        self.manager = sender;
        Ok(true)
    }

    fn information(&mut self, _: &mut Dispatcher<Self>, queue: &mut MessageQueue) -> Result<()> {
        if let Some(Request {
            kind: display::OUTPUTS,
            attachment: Some(reply),
            ..
        }) = Request::<0>::receive(queue)?
        {
            let list = if self.displays.inventory.is_empty() {
                &[0; 4][..]
            } else {
                &self.displays.inventory
            };
            let _ = Message::new(display::OUTPUTS, list, &[])?.send(&reply);
        }
        Ok(())
    }

    fn control(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        control: &mut MessageQueue,
    ) -> Result<()> {
        let kind = control.peek()?.map(|d| d.kind);
        if kind == Some(display::OUTPUTS) {
            if let Some(Request {
                sender,
                words: [request],
                attachment: Some(reply),
                ..
            }) = Request::receive(control)?
                && matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender)
                && self.accept_manager(dispatcher, sender)?
            {
                let mut state = Vec::with_capacity(self.displays.connected.len() + 2);
                state.push(request.to_le_bytes());
                state.push(u64::from(!self.displays.inventory.is_empty()).to_le_bytes());
                state.extend(self.displays.connected.iter().map(|id| id.to_le_bytes()));
                let _ = Message::new(display::OUTPUTS, state.as_flattened(), &[])?.send(&reply);
            }
            return Ok(());
        }
        let Some(Request {
            kind: display::AUTHORIZE,
            sender,
            words: [id, desktop, fullscreen, request, input],
            attachment: Some(reply),
        }) = Request::receive(control)?
        else {
            return Ok(());
        };
        if input > 1
            || (desktop == 0 && (fullscreen != 0 || input != 0))
            || !matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender)
            || !self.accept_manager(dispatcher, sender)?
        {
            return Ok(());
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("activation counter exhausted")?;
        let mut token = [0; 16];
        token[..8].copy_from_slice(&id.to_le_bytes());
        token[8..].copy_from_slice(&self.generation.to_le_bytes());
        if input != 0 || self.input.as_ref().is_some_and(|binding| binding.id == id) {
            self.stop_input();
            self.input = (input != 0).then_some(InputBinding {
                id,
                token,
                queue: None,
                start_at: Some(Duration::ZERO),
            });
        }
        let next = Activation {
            desktop,
            fullscreen,
            token,
            request,
            manager: reply,
        };
        let Some(output) = self.displays.outputs.get_mut(&id) else {
            next.notify(display::LOST);
            return Ok(());
        };
        if let Some((_, pending)) = output.pending.as_mut() {
            pending.notify(display::LOST);
            *pending = next;
            return Ok(());
        }
        output.pending = Some((monotonic()? + STOP_TIMEOUT, next));
        if let Some(writer) = output.active.as_mut() {
            writer.visible = false;
            if writer.view.is_some()
                && let Some(queue) = writer.notifications.as_ref()
            {
                let _ = Message::new(display::STOP, &writer.activation.token, &[])?.send(queue);
                return Ok(());
            }
        }
        self.displays.finish_switch(id, dispatcher);
        Ok(())
    }

    fn presentation(
        &mut self,
        dispatcher: &mut Dispatcher<Self>,
        presentation: &mut MessageQueue,
    ) -> Result<()> {
        let Some(Request {
            sender,
            kind,
            words: [id, epoch],
            attachment,
        }) = Request::receive(presentation)?
        else {
            return Ok(());
        };
        let Some(output) = self.displays.outputs.get_mut(&id) else {
            return Ok(());
        };
        let Some(writer) = output.active.as_mut() else {
            return Ok(());
        };
        let activation = &writer.activation;
        if activation.token[8..] != epoch.to_le_bytes() {
            return Ok(());
        }
        if kind == display::BIND_INPUT {
            if sender == activation.desktop
                && sender != 0
                && let Some(binding) = &mut self.input
                && binding.token == activation.token
                && binding.queue.is_none()
                && output.pending.is_none()
                && let Some(queue) = attachment
                && matches!(queue.query(), Ok(QueueOwner { pid }) if pid == sender)
                && Endpoint::DesktopControl.owner(0).ok() == Some(sender)
            {
                binding.queue = Some(queue);
            }
            return Ok(());
        }
        if sender != activation.writer() {
            return Ok(());
        }
        if output.pending.is_some() {
            if kind == display::STOPPED && attachment.is_none() {
                self.displays.finish_switch(id, dispatcher);
            }
            return Ok(());
        }
        match (kind, attachment) {
            (display::CONNECT, Some(reply))
                if writer.view.is_none()
                    && matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender) =>
            {
                let mut mode = [0; 16 + DisplayMode::SIZE];
                mode[..16].copy_from_slice(&activation.token);
                mode[16..].copy_from_slice(&output.mode.to_le_bytes());
                if Message::new(display::MODE, &mode, &[])?
                    .send(&reply)
                    .is_ok()
                {
                    writer.notifications = Some(reply);
                }
            }
            (display::MAP, Some(view)) if writer.view.is_none() => {
                let Some(queue) = writer.notifications.as_ref() else {
                    return Ok(());
                };
                if output.scanout.map(&view, Protection::ReadWrite).is_ok() {
                    writer.view = Some(view);
                    if Message::new(display::MAPPED, &activation.token, &[])?
                        .send(queue)
                        .is_err()
                        && output.revoke(dispatcher).is_err()
                    {
                        self.displays.outputs.remove(&id);
                    }
                }
            }
            (display::FRAME, None) if writer.view.is_some() && !writer.visible => {
                writer.visible = activation.notify(display::VISIBLE);
            }
            _ => {}
        }
        Ok(())
    }
}
