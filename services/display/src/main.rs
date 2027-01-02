#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod outputs;

use alloc::vec::Vec;
use core::time::Duration;
use outputs::{Activation, Displays, MAX_OUTPUTS};
use user_api::io::{BlockingQueue, IoDomain};
use user_api::memory::Protection;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::Principal;
use user_api::system::monotonic;
use user_api::user_types::object::QueueOwner;
use user_api::user_types::status::{MsgErr, SyscallError};
use user_api::{Error, Handle};
use user_rt::{Dispatcher, Startup};
use user_std::graphics::{
    AllocateImages, DISPLAY_VERSION, FORMAT_ARGB, FORMAT_BGR, LayerState, PixelFormat, RAW_SCANOUT,
    SOFTWARE_CLOCK, SwapchainDesc, TEST_ONLY,
};
use user_std::ipc::words;
use user_std::log;
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent, identity};
use windward_protocol::display;
use windward_protocol::window::Bounds;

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
    let information = Endpoint::DisplayInformation.publish(
        0,
        &[Principal::Everyone],
        QueueConfig::new(128, 65536),
    )?;
    let presentation = Endpoint::DisplayPresentation.publish(
        0,
        &[Principal::Everyone],
        QueueConfig::new(128, 65536),
    )?;
    let control = Endpoint::DisplayControl.publish(
        0,
        &[Principal::Identity(identity("sessionmgr")?)],
        QueueConfig::new(128, 65536),
    )?;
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
                    && output
                        .active
                        .as_ref()
                        .is_some_and(|writer| writer.activation.token == binding.token)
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
                    let mut data = [0; 25];
                    data[24] = u8::from(output.active.as_ref().is_some_and(|w| w.raw_mapped));
                    data[..16].copy_from_slice(&binding.token);
                    data[16..20].copy_from_slice(&output.mode.width.to_le_bytes());
                    data[20..24].copy_from_slice(&output.mode.height.to_le_bytes());
                    binding.start_at = Message::new(
                        display::START_INPUT,
                        &data,
                        &[Grant::presentation(&output.adapter.device)],
                    )?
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
            words: [id, desktop, fullscreen, request, input, session],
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
            session,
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
            if let Some(queue) = writer.notifications.as_ref() {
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
        let Some(mut message) = presentation.receive()? else {
            return Ok(());
        };
        let descriptor = message.descriptor();
        if descriptor.flags != 0 || descriptor.count > 1 {
            return Ok(());
        }
        let sender = descriptor.sender;
        let kind = descriptor.kind;
        let attachment = message.attachments[0].take();
        let Some((token, body)) = message.payload().split_first_chunk::<16>() else {
            return Ok(());
        };
        let Some([id, epoch]) = words(token) else {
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
        if kind == display::CAPTURE
            && output.pending.is_none()
            && activation.session != 0
            && writer.visible
        {
            let Some(queue) =
                attachment.filter(|q| matches!(q.query(),Ok(QueueOwner{pid}) if pid==sender))
            else {
                return Ok(());
            };
            let now = monotonic()?;
            if !matches!(body, [0] | [1])
                || writer
                    .capture
                    .as_ref()
                    .is_some_and(|(until, _, _, _)| now < *until)
            {
                let _ = Message::new(display::CAPTURE_RESULT, &[], &[])?.send(&queue);
                return Ok(());
            }
            let desktop = if activation.fullscreen == 0 {
                writer.notifications.as_ref()
            } else {
                self.input
                    .as_ref()
                    .filter(|b| b.token == *token)
                    .and_then(|b| b.queue.as_ref())
            };
            let mut request = token.to_vec();
            request.extend_from_slice(&sender.to_le_bytes());
            if let Some(desktop) = desktop
                && Message::new(display::CHECK_CAPTURE, &request, &[])?
                    .send(desktop)
                    .is_ok()
            {
                writer.capture = Some((now + Duration::from_secs(1), sender, body[0] != 0, queue));
            }
            return Ok(());
        }
        if kind == display::CAPTURE_RESULT
            && sender == activation.desktop
            && output.pending.is_none()
            && writer.visible
        {
            let Some([caller, allowed]) = words(body) else {
                return Ok(());
            };
            if let Some((until, _, cursor, queue)) =
                writer.capture.take_if(|(_, pid, _, _)| *pid == caller)
            {
                let now = monotonic()?;
                if allowed == 1
                    && now < until
                    && activation.session != 0
                    && let Some(image) = writer.image
                    && let Ok(section) = output.adapter.capture(cursor)
                {
                    let mut data = token.to_vec();
                    data.extend_from_slice(&u64::try_from(now.as_nanos())?.to_le_bytes());
                    data.extend_from_slice(&image.to_le_bytes());
                    let _ = Message::new(
                        display::CAPTURE_RESULT,
                        &data,
                        &[Grant::view(section.handle())],
                    )?
                    .send(&queue);
                } else {
                    let _ = Message::new(display::CAPTURE_RESULT, &[], &[])?.send(&queue);
                }
            }
            return Ok(());
        }
        if kind == display::BIND_INPUT && body.is_empty() {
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
                if writer.notifications.is_none()
                    && matches!(reply.query(), Ok(QueueOwner { pid }) if pid == sender) =>
            {
                let mut raw = 0;
                let settings = if activation.fullscreen != 0 {
                    let Some((bytes, &[request])) = body.split_first_chunk() else {
                        return Ok(());
                    };
                    raw = request;
                    let Some(settings) = SwapchainDesc::decode(u64::from_le_bytes(*bytes)) else {
                        return Ok(());
                    };
                    settings
                } else if body.is_empty() {
                    SwapchainDesc::default()
                } else {
                    return Ok(());
                };
                if raw != 0 {
                    if settings.buffers != 1 || raw > 2 {
                        return Ok(());
                    }
                    if output.adapter.caps.flags & RAW_SCANOUT != 0
                        && let Ok((image, section)) = unsafe { output.adapter.raw_scanout() }
                    {
                        let mut mode = token.to_vec();
                        mode.extend_from_slice(&image.to_le_bytes());
                        if Message::new(display::RAW_OFFER, &mode, &[])?
                            .send(&reply)
                            .is_ok()
                        {
                            writer.raw = Some(section);
                            writer.notifications = Some(reply);
                        } else {
                            self.displays.finish_switch(id, dispatcher);
                        }
                        return Ok(());
                    }
                    if raw == 2 {
                        let _ = Message::new(display::RAW_UNAVAILABLE, token, &[])?.send(&reply);
                        self.displays.finish_switch(id, dispatcher);
                        return Ok(());
                    }
                }
                let promoted = activation.fullscreen == 0
                    && activation.session != 0
                    && output.adapter.caps.flags & SOFTWARE_CLOCK != 0
                    && output.adapter.caps.layers >= 2
                    && output.adapter.caps.max_slots >= 3;
                let mut request = AllocateImages {
                    version: DISPLAY_VERSION,
                    generation: output.adapter.caps.generation,
                    epoch,
                    writer: sender,
                    desktop: activation.desktop,
                    slots: if promoted { 3 } else { settings.buffers as u32 },
                    policy: settings.policy as u32,
                    format: if settings.format == PixelFormat::Argb8888 {
                        FORMAT_ARGB
                    } else {
                        FORMAT_BGR
                    },
                };
                let allocated = output.adapter.allocate(request).or_else(|error| {
                    if !promoted {
                        return Err(error);
                    }
                    request.slots = 2;
                    output.adapter.allocate(request)
                });
                let (image, images) = match allocated {
                    Ok(pair) => pair,
                    Err(error) => {
                        log!("display: allocation for {id} failed ({error})");
                        let _ = Message::new(display::LOST, token, &[])?.send(&reply);
                        self.displays.finish_switch(id, dispatcher);
                        return Ok(());
                    }
                };
                writer.image = Some(image);
                writer.slots = request.slots;
                let mut mode = activation.token.to_vec();
                mode.extend_from_slice(&output.mode.refresh_millihertz().to_le_bytes());
                mode.extend_from_slice(&writer.slots.to_le_bytes());
                mode.extend_from_slice(&image.to_le_bytes());
                let grants = [
                    Grant::presentation(&output.adapter.device),
                    Grant::view(images.handle()),
                ];
                if Message::new(display::STREAM, &mode, &grants)?
                    .send(&reply)
                    .is_ok()
                {
                    writer.notifications = Some(reply);
                }
            }
            (display::RAW_VIEW, Some(view)) if body.is_empty() && !writer.raw_mapped => {
                if let Some(section) = &writer.raw
                    && let Some(queue) = &writer.notifications
                {
                    if section.map(&view, Protection::ReadWrite).is_ok()
                        && Message::new(display::RAW_READY, token, &[])?
                            .send(queue)
                            .is_ok()
                    {
                        writer.raw_mapped = true;
                    } else {
                        self.displays.finish_switch(id, dispatcher);
                    }
                }
            }
            (display::LAYERS, None) if activation.fullscreen == 0 && writer.slots == 3 => {
                let Some(queue) = writer.notifications.as_ref() else {
                    return Ok(());
                };
                let Ok(bytes) = body.try_into() else {
                    return Ok(());
                };
                let rect = Bounds::from_le_bytes(bytes);
                let mut layers = Vec::new();
                if rect.valid()
                    && rect.width <= output.mode.width
                    && rect.height <= output.mode.height
                    && output.mode.width <= 65535
                    && output.mode.height <= 65535
                {
                    let (width, height) = (output.mode.width, output.mode.height);
                    layers.push(LayerState {
                        enabled: 1,
                        alpha: 255,
                        width,
                        height,
                        src_width: width << 16,
                        src_height: height << 16,
                        ..LayerState::default()
                    });
                    layers.push(LayerState {
                        id: 1,
                        z: 1,
                        slot: 2,
                        enabled: 1,
                        alpha: 255,
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        src_width: rect.width << 16,
                        src_height: rect.height << 16,
                        ..LayerState::default()
                    });
                }
                let mode = output.mode_index;
                let active = !layers.is_empty()
                    && output
                        .adapter
                        .commit(mode, TEST_ONLY, &layers)
                        .and_then(|_| output.adapter.commit(mode, 0, &layers))
                        .is_ok();
                if !active && output.adapter.commit(mode, 0, &[]).is_err() {
                    self.displays.finish_switch(id, dispatcher);
                    return Ok(());
                }
                let mut data = token.to_vec();
                data.push(active as u8);
                if Message::new(display::LAYER_RESULT, &data, &[])?
                    .send(queue)
                    .is_err()
                {
                    self.displays.finish_switch(id, dispatcher);
                }
            }
            (display::FIRST_PRESENT, None)
                if body.is_empty()
                    && (writer.raw.is_none() || writer.raw_mapped)
                    && writer.notifications.is_some()
                    && !writer.visible =>
            {
                writer.visible = activation.notify(display::VISIBLE);
            }
            _ => {}
        }
        Ok(())
    }
}
