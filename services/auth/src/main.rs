#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

use alloc::boxed::Box;
use core::str::from_utf8;
use core::time::Duration;
use user_api::Handle;
use user_api::message::{Message, QueueConfig};
use user_api::object::Principal;
use user_api::system::monotonic;
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::abi::{
    INVALID_ARGUMENT, OK, SESSION_ACCESS_DENIED, SESSION_BUSY, SESSION_UNAVAILABLE,
};
use user_std::ipc::words;
use user_std::object::Endpoint;
use user_std::service::{Result, Service, ServiceEvent};
use user_std::session::SessionInfo;
use user_std::window::{Bounds, EXCLUSIVE_POINTER, NO_LEGACY, RAW_KEYBOARD, RAW_POINTER, Window};
use windward_protocol::session::{
    APPROVAL_CANCEL, APPROVAL_CHALLENGE, APPROVAL_DECISION, APPROVAL_PRESENT, APPROVAL_READY,
    APPROVAL_REQUEST, CONSENT, CREDENTIALS, ELEVATE_PROCESS, INSTALL_DRIVER,
};

user_rt::service_entry!(run);

const REQUESTS: u64 = 1;
const INPUT: u64 = 2;
const ESCAPE: u16 = 0x29;

pub struct Approval<'a> {
    pub token: u64,
    pub operation: Operation<'a>,
    pub requester: u64,
    pub session: u64,
    pub desktop: u64,
}

pub enum Operation<'a> {
    Elevate {
        image: &'a str,
        directory: &'a str,
        arguments: &'a [u8],
    },
    InstallDriver {
        manifest: &'a str,
        image: &'a str,
    },
}

pub trait Authenticator: Send {
    fn authenticated_admin(&self, session: u64, user: &str) -> bool;
    fn request_consent(&mut self, request: Approval<'_>) -> Result<()>;
    fn request_admin_credentials(&mut self, request: Approval<'_>) -> Result<()>;
    fn decision(&mut self, token: u64) -> Option<bool>;
    fn cancel(&mut self, token: u64);
}

#[derive(Default)]
struct Auth {
    authenticator: Option<Box<dyn Authenticator>>,
    pending: Option<Pending>,
}

struct Pending {
    manager: Handle,
    owner: u64,
    token: u64,
    operation: u64,
    session: u64,
    requester: u64,
    method: u64,
    presented: bool,
    window: Option<Window>,
}

impl Pending {
    fn decide(&self, status: u64) -> Result<()> {
        let response = [self.token, self.operation, status].map(u64::to_le_bytes);
        Message::new(APPROVAL_DECISION, response.as_flattened(), &[])?.send(&self.manager)?;
        Ok(())
    }
}

impl Auth {
    fn finish(&mut self, dispatcher: &mut Dispatcher<Self>, status: Option<u64>) -> Result<()> {
        if let Some(pending) = self.pending.take() {
            if pending.window.is_some() {
                dispatcher.cancel(INPUT)?;
            }
            if pending.presented
                && let Some(auth) = &mut self.authenticator
            {
                auth.cancel(pending.token);
            }
            if let Some(status) = status {
                let _ = pending.decide(status);
            }
        }
        Ok(())
    }
}

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let mut dispatcher = Dispatcher::<Auth>::new(4)?;
    let requests = Endpoint::Authenticate.publish(
        0,
        Principal::Everyone,
        QueueConfig::new(16, MAX_MESSAGE_BYTES),
    )?;
    dispatcher.on_service(service, |auth, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            auth.finish(dispatcher, Some(SESSION_UNAVAILABLE))?;
            dispatcher.stop();
        }
        Ok(())
    })?;
    dispatcher.on_message(REQUESTS, requests, |auth, dispatcher, packet| {
        if packet.attachment.is_some()
            || !matches!(
                packet.kind,
                APPROVAL_REQUEST | APPROVAL_PRESENT | APPROVAL_CANCEL
            )
        {
            return Ok(());
        }
        let Ok(manager) = Endpoint::SessionControl.open(0) else {
            return Ok(());
        };
        if !matches!(manager.query(), Ok(QueueOwner { pid }) if pid == packet.sender) {
            return Ok(());
        }
        let Some((id, body)) = packet.data.split_first_chunk::<16>() else {
            return Ok(());
        };
        let Some([token, operation]) = words(id) else {
            return Ok(());
        };
        if packet.kind == APPROVAL_REQUEST {
            let Some((header, user)) = body.split_first_chunk::<16>() else {
                return Ok(());
            };
            let Some([session, requester]) = words(header) else {
                return Ok(());
            };
            let user = from_utf8(user).unwrap_or_default();
            let status = if !matches!(operation, ELEVATE_PROCESS | INSTALL_DRIVER)
                || session == 0
                || requester == 0
                || user.len() > 256
                || user.trim().is_empty()
                || user.chars().any(char::is_control)
            {
                INVALID_ARGUMENT
            } else if auth.pending.is_some() {
                SESSION_BUSY
            } else {
                let method = if auth
                    .authenticator
                    .as_ref()
                    .is_some_and(|backend| backend.authenticated_admin(session, user))
                {
                    CONSENT
                } else {
                    CREDENTIALS
                };
                let challenge = [token, operation, method].map(u64::to_le_bytes);
                if Message::new(APPROVAL_CHALLENGE, challenge.as_flattened(), &[])?
                    .send(&manager)
                    .is_ok()
                {
                    auth.pending = Some(Pending {
                        manager,
                        owner: packet.sender,
                        token,
                        operation,
                        session,
                        requester,
                        method,
                        presented: false,
                        window: None,
                    });
                }
                return Ok(());
            };
            let response = [token, operation, status].map(u64::to_le_bytes);
            let _ = Message::new(APPROVAL_DECISION, response.as_flattened(), &[])?.send(&manager);
            return Ok(());
        }
        let Some(pending) = &mut auth.pending else {
            return Ok(());
        };
        if pending.owner != packet.sender
            || pending.token != token
            || pending.operation != operation
        {
            return Ok(());
        }
        if packet.kind == APPROVAL_CANCEL {
            return auth.finish(dispatcher, None);
        }
        if pending.presented {
            return Ok(());
        }
        let details = (|| {
            let (header, rest) = body.split_first_chunk::<40>()?;
            let [method, desktop, image_len, detail_len, arguments_len] = words(header)?;
            if method != pending.method || desktop == 0 || desktop == pending.session {
                return None;
            }
            let (image, rest) = rest.split_at_checked(usize::try_from(image_len).ok()?)?;
            let (detail, arguments) = rest.split_at_checked(usize::try_from(detail_len).ok()?)?;
            if arguments.len() as u64 != arguments_len || image.is_empty() || detail.is_empty() {
                return None;
            }
            let image = from_utf8(image).ok()?;
            let detail = from_utf8(detail).ok()?;
            let operation = match operation {
                ELEVATE_PROCESS => Operation::Elevate {
                    image,
                    directory: detail,
                    arguments,
                },
                INSTALL_DRIVER if arguments.is_empty() => Operation::InstallDriver {
                    manifest: detail,
                    image,
                },
                _ => return None,
            };
            Some(Approval {
                token,
                operation,
                requester: pending.requester,
                session: pending.session,
                desktop,
            })
        })();
        let Some(request) = details else {
            return auth.finish(dispatcher, Some(INVALID_ARGUMENT));
        };
        pending.presented = true;
        let desktop = request.desktop;
        let result = (|| -> Result<()> {
            if let Some(backend) = &mut auth.authenticator {
                match pending.method {
                    CONSENT => backend.request_consent(request)?,
                    CREDENTIALS => backend.request_admin_credentials(request)?,
                    _ => return Err("invalid approval method".into()),
                }
            } else {
                let session = SessionInfo {
                    session_id: desktop,
                    desktop_pid: Endpoint::DesktopControl.owner(0)?,
                    manager_pid: pending.owner,
                };
                let bounds = Bounds {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                };
                let mut window = Window::create_in(session, bounds)?;
                let input = window
                    .subscribe_raw(RAW_KEYBOARD | RAW_POINTER | EXCLUSIVE_POINTER | NO_LEGACY)?;
                let mut dismissed = false;
                dispatcher.on_ready(INPUT, input, move |auth, dispatcher, input| {
                    if input.update().is_err() {
                        return auth.finish(dispatcher, Some(SESSION_UNAVAILABLE));
                    }
                    if !dismissed
                        && input.just_pressed(ESCAPE)
                        && let Some(pending) = &auth.pending
                    {
                        dismissed = pending.decide(SESSION_ACCESS_DENIED).is_ok();
                    }
                    Ok(())
                })?;
                pending.window = Some(window);
            }
            let ready = [token, operation, desktop].map(u64::to_le_bytes);
            Message::new(APPROVAL_READY, ready.as_flattened(), &[])?.send(&pending.manager)?;
            Ok(())
        })();
        if result.is_err() {
            auth.finish(dispatcher, Some(SESSION_UNAVAILABLE))?;
        }
        Ok(())
    })?;
    dispatcher.before_wait(|auth, dispatcher| {
        let Some(pending) = &mut auth.pending else {
            return Ok(None);
        };
        if Endpoint::SessionControl.owner(0).ok() != Some(pending.owner) {
            auth.finish(dispatcher, None)?;
        } else if pending.presented
            && let Some(allowed) = auth
                .authenticator
                .as_mut()
                .and_then(|a| a.decision(pending.token))
        {
            pending.presented = false;
            auth.finish(
                dispatcher,
                Some(if allowed { OK } else { SESSION_ACCESS_DENIED }),
            )?;
        } else {
            return Ok(Some(monotonic()? + Duration::from_millis(100)));
        }
        Ok(None)
    });
    dispatcher.spawn(Auth::default())?;
    Ok(())
}
