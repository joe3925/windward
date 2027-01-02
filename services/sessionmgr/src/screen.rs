use crate::ipc::respond;
use crate::{DISPLAY_EXIT, Manager, SCREEN};
use alloc::collections::BTreeMap;
use core::time::Duration;
use user_api::Handle;
use user_api::message::{Grant, Message, MessageQueue};
use user_api::user_types::object::QueueOwner;
use user_rt::Dispatcher;
use user_std::ipc::words;
use user_std::object::Endpoint;
use user_std::process::open_process;
use user_std::service::Result;
use windward_protocol::{display, session};

const RETRY: Duration = Duration::from_millis(250);
const REFRESH: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
enum Phase {
    #[default]
    Pending,
    Cleared(u64),
    Visible,
}

#[derive(Default)]
pub struct Output {
    pub fullscreen: u64,
    pub window: u64,
    request: u64,
    phase: Phase,
    retry: Duration,
}

#[derive(Default)]
pub struct Screen {
    display: u64,
    desktop: u64,
    session: Option<u64>,
    input: Option<u64>,
    control: Option<Handle>,
    pub outputs: BTreeMap<u64, Output>,
    sequence: u64,
    inventory: u64,
    refresh: Duration,
    enumerated: bool,
}

impl Output {
    pub fn set_writer(&mut self, writer: u64) {
        if self.fullscreen != writer {
            *self = Self {
                fullscreen: writer,
                ..Self::default()
            };
        }
    }
}

impl Screen {
    fn reconnect(&mut self, pid: u64, at: Duration) {
        if self.display != pid {
            self.display = pid;
            self.outputs.clear();
            self.input = None;
        }
        self.control = None;
        self.inventory = 0;
        self.refresh = at;
        self.enumerated = false;
        for output in self.outputs.values_mut() {
            *output = Output {
                fullscreen: output.fullscreen,
                window: output.window,
                ..Output::default()
            };
        }
    }

    pub fn select(&mut self, desktop: u64, session: Option<u64>) {
        if self.desktop != desktop || self.session != session {
            self.desktop = desktop;
            self.session = session;
            self.input = None;
            for output in self.outputs.values_mut() {
                *output = Output::default();
            }
            self.inventory = 0;
            self.refresh = Duration::ZERO;
            self.enumerated = false;
        }
    }

    pub fn cleared(&self) -> bool {
        self.enumerated
            && self
                .outputs
                .values()
                .all(|output| !matches!(output.phase, Phase::Pending))
    }

    pub fn showing(&self, id: u64) -> bool {
        self.session == Some(id)
            && self.desktop != 0
            && self.visible()
            && self.input.is_some()
            && self.outputs.values().all(|output| output.fullscreen == 0)
    }

    pub fn visible(&self) -> bool {
        self.enumerated
            && !self.outputs.is_empty()
            && self
                .outputs
                .values()
                .all(|output| matches!(output.phase, Phase::Visible))
    }

    pub fn headless(&self) -> bool {
        self.enumerated && self.outputs.is_empty()
    }

    pub fn receive<'a>(
        &mut self,
        replies: &mut MessageQueue,
        now: Duration,
        inbox: impl Fn(u64) -> Option<&'a Handle>,
    ) -> Result<()> {
        if self.inventory != 0 && now >= self.refresh {
            self.reconnect(self.display, now);
        }
        while let Some(descriptor) = replies.peek()? {
            if self.display == 0
                || descriptor.sender != self.display
                || descriptor.flags != 0
                || descriptor.count != 0
            {
                replies.discard()?;
                continue;
            }
            let Some(message) = replies.receive()? else {
                break;
            };
            if descriptor.kind == display::OUTPUTS {
                let (words, tail) = message.payload().as_chunks::<8>();
                if let [request, valid, ids @ ..] = words
                    && tail.is_empty()
                    && self.inventory != 0
                    && u64::from_le_bytes(*request) == self.inventory
                {
                    self.inventory = 0;
                    if u64::from_le_bytes(*valid) == 1 {
                        self.outputs = ids
                            .iter()
                            .map(|bytes| {
                                let id = u64::from_le_bytes(*bytes);
                                (id, self.outputs.remove(&id).unwrap_or_default())
                            })
                            .collect();
                        self.enumerated = true;
                    } else {
                        message.finish(false)?;
                        self.reconnect(self.display, now + REFRESH);
                        continue;
                    }
                }
            } else if let Some([id, generation, request]) = words(message.payload())
                && let Some(output) = self.outputs.get_mut(&id)
                && request != 0
                && request == output.request
            {
                match descriptor.kind {
                    display::LOST => {
                        output.set_writer(0);
                        output.request = 0;
                        output.phase = Phase::Pending;
                        output.retry = now + RETRY;
                    }
                    display::CLEARED if matches!(output.phase, Phase::Pending) => {
                        let writer = if output.fullscreen == 0 {
                            self.desktop
                        } else {
                            output.fullscreen
                        };
                        if writer == 0 {
                            output.phase = Phase::Cleared(generation);
                            output.retry = Duration::MAX;
                            continue;
                        }
                        let target = self.session.unwrap_or_default();
                        let input_ready = self.input != Some(id)
                            || inbox(self.desktop).is_some_and(|queue| {
                                respond(
                                    queue,
                                    display::ACTIVATE_INPUT,
                                    [
                                        id,
                                        generation,
                                        self.display,
                                        target,
                                        output.fullscreen,
                                        output.window,
                                    ],
                                )
                            });
                        let sent = input_ready
                            && inbox(writer).is_some_and(|queue| {
                                if output.fullscreen == 0 {
                                    respond(
                                        queue,
                                        session::ACTIVATE,
                                        [id, generation, self.display, target],
                                    )
                                } else {
                                    respond(
                                        queue,
                                        session::ACTIVATE,
                                        [id, generation, self.display, output.window],
                                    )
                                }
                            });
                        if sent {
                            output.phase = Phase::Cleared(generation);
                            output.retry = now + FRAME_TIMEOUT;
                        } else {
                            output.request = 0;
                            output.retry = now + RETRY;
                        }
                    }
                    display::VISIBLE
                        if self.desktop != 0
                            && matches!(output.phase, Phase::Cleared(current) if generation == current) =>
                    {
                        output.phase = Phase::Visible;
                        output.retry = Duration::MAX;
                    }
                    _ => {}
                }
            }
            message.finish(false)?;
        }
        Ok(())
    }

    pub fn update(&mut self, dispatcher: &mut Dispatcher<Manager>, now: Duration) -> Result<()> {
        if self.inventory != 0 && now >= self.refresh {
            self.reconnect(self.display, now);
        }
        if self.control.is_none() {
            if now < self.refresh {
                return Ok(());
            }
            self.refresh = now + RETRY;
            let Ok(control) = Endpoint::DisplayControl.open(0) else {
                return Ok(());
            };
            let Ok(QueueOwner { pid }) = control.query() else {
                return Ok(());
            };
            if self.display == 0 {
                let Ok(process) = open_process(pid) else {
                    return Ok(());
                };
                dispatcher.on_process(DISPLAY_EXIT, &process, |state, _, _| {
                    state.controller.cancel();
                    state.controller.screen.reconnect(0, Duration::ZERO);
                    Ok(())
                })?;
                self.display = pid;
            } else if self.display != pid {
                return Ok(());
            }
            self.control = Some(control);
            self.refresh = now;
        }
        let Some(control) = self.control.as_ref() else {
            return Ok(());
        };
        let grants = [Grant::queue(dispatcher.queue(SCREEN)?.handle())];
        let mut next = || -> Result<u64> {
            self.sequence = self
                .sequence
                .checked_add(1)
                .ok_or("display request counter exhausted")?;
            Ok(self.sequence)
        };
        if now >= self.refresh {
            let request = next()?;
            if Message::new(display::OUTPUTS, &request.to_le_bytes(), &grants)?
                .send(control)
                .is_err()
            {
                self.reconnect(self.display, now + RETRY);
                return Ok(());
            }
            self.inventory = request;
            self.refresh = now + REFRESH;
        }
        let input = if self.desktop != 0 {
            self.outputs
                .iter()
                .find(|(_, output)| output.fullscreen != 0)
                .or_else(|| self.outputs.first_key_value())
                .map(|(&id, _)| id)
        } else {
            None
        };
        if input != self.input {
            for id in [self.input, input].into_iter().flatten() {
                if let Some(output) = self.outputs.get_mut(&id) {
                    *output = Output {
                        fullscreen: output.fullscreen,
                        window: output.window,
                        ..Output::default()
                    };
                }
            }
            self.input = input;
        }
        for (&id, output) in &mut self.outputs {
            if now < output.retry {
                continue;
            }
            if output.fullscreen != 0 && matches!(output.phase, Phase::Cleared(_)) {
                output.set_writer(0);
            }
            let request = next()?;
            let input = u64::from(self.input == Some(id));
            let data = [
                id,
                self.desktop,
                output.fullscreen,
                request,
                input,
                self.session.unwrap_or_default(),
            ]
            .map(u64::to_le_bytes);
            if Message::new(display::AUTHORIZE, data.as_flattened(), &grants)?
                .send(control)
                .is_err()
            {
                self.reconnect(self.display, now + RETRY);
                break;
            }
            output.request = request;
            output.phase = Phase::Pending;
            output.retry = now + REFRESH;
        }
        Ok(())
    }
}
