#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod prompt;
mod store;

use alloc::{collections::BTreeSet, format, vec::Vec};
use core::str::from_utf8;
use core::time::Duration;
use prompt::Prompt;
use user_api::Handle;
use user_api::memory::Section;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::{ObjectRights, Principal};
use user_api::system::monotonic;
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::abi::{
    INVALID_ARGUMENT, OK, SESSION_ACCESS_DENIED, SESSION_BUSY, SESSION_UNAVAILABLE,
};
use user_std::graphics::{ImageDesc, Images};
use user_std::ipc::Packet;
use user_std::ipc::words;
use user_std::object::Endpoint;
use user_std::service::{Result, Service, ServiceEvent, identity};
use user_std::session::SessionInfo;
use user_std::window::Event;
use user_std::window::{Bounds, Buffering, Window, WindowRole};
use windward_accounts::Database;
use windward_protocol::session::{
    ACCOUNT_CLOSED, ACCOUNT_LOGOUT, ACCOUNT_REQUEST, APPROVAL_CANCEL, APPROVAL_CHALLENGE,
    APPROVAL_DECISION, APPROVAL_PRESENT, APPROVAL_READY, APPROVAL_REQUEST, AUTH_BEGIN, AUTH_BIND,
    AUTH_CANCEL, AUTH_RESULT, CONSENT, CREDENTIALS, ELEVATE_PROCESS, GroupPrivileges,
    INSTALL_DRIVER, LOGIN_KEY, LOGIN_VIEW, SERVICE_IDENTITY, SWITCH_MANAGER,
};
use zeroize::Zeroizing;

user_rt::service_entry!(run);

const REQUESTS: u64 = 1;
const INPUT: u64 = 2;
const ACCOUNTS: u64 = 3;
const LOGIN_INPUT: u64 = 4;
const ESCAPE: u16 = 0x29;

#[derive(Default)]
struct Auth {
    db: Database,
    sessions_closed: BTreeSet<(u64, u64)>,
    services_closed: BTreeSet<(u64, u64)>,
    pending: Option<Pending>,
    login: Option<([u8; 16], Prompt)>,
    bound: u64,
    retry: Duration,
    next_attempt: Duration,
}

struct Pending {
    manager: Handle,
    owner: u64,
    token: u64,
    operation: u64,
    session: u64,
    approver: u64,
    method: u64,
    presented: bool,
}

impl Auth {
    fn present_login(&self, token: &[u8; 16], input: &MessageQueue) -> Result<()> {
        if let Ok(target) = Endpoint::LoginDesktop.open(0) {
            let mut view = token.to_vec();
            let mut grants = Vec::from([Grant::queue(input.handle())]);
            let images;
            if let Some((_, prompt)) = &self.login {
                let desc = ImageDesc::linear(248, 152).ok_or("invalid prompt size")?;
                images = Images::map(desc, 1, Section::new(desc.size as usize)?)?;
                let pixels = images.ptr(0).cast::<u32>();
                for (y, row) in prompt.bitmap(false).chunks_exact(248).enumerate() {
                    for (x, &gray) in row.iter().enumerate() {
                        unsafe {
                            pixels
                                .add(y * desc.pitch as usize / 4 + x)
                                .write(u32::from(gray) * 0x010101);
                        }
                    }
                }
                view.extend_from_slice(&2u32.to_le_bytes());
                view.extend_from_slice(&desc.to_le_bytes());
                grants.push(Grant::view(images.section().handle()));
            }
            let _ = Message::new(LOGIN_VIEW, &view, &grants)?.send(&target);
        }
        Ok(())
    }

    fn finish(&mut self, dispatcher: &mut Dispatcher<Self>, status: Option<u64>) -> Result<()> {
        if let Some(pending) = self.pending.take() {
            if pending.presented {
                dispatcher.cancel(INPUT)?;
            }
            if let Some(mut status) = status {
                let approver = self.db.accounts.iter().find(|a| {
                    a.id == pending.approver
                        && a.active()
                        && (a.administrator()
                            || pending.operation == SWITCH_MANAGER
                            || (pending.operation == INSTALL_DRIVER
                                && self
                                    .db
                                    .privileges(a, false)
                                    .contains(GroupPrivileges::INSTALL_DRIVERS)))
                });
                if status == OK && approver.is_none() {
                    status = SESSION_ACCESS_DENIED;
                }
                let response = [pending.token, pending.operation, status].map(u64::to_le_bytes);
                let mut data = response.as_flattened().to_vec();
                if status == OK
                    && pending.operation == ELEVATE_PROCESS
                    && let Some(account) = approver
                {
                    self.db.identity(account, true).encode(&mut data);
                }
                if let Ok(reply) = Message::new(APPROVAL_DECISION, &data, &[]) {
                    let _ = reply.send(&pending.manager);
                }
            }
        }
        Ok(())
    }
}

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let mut dispatcher = Dispatcher::<Auth>::new(6)?;
    let requests = Endpoint::Authenticate.publish(
        0,
        &[
            Principal::Identity(identity("sessionmgr")?),
            Principal::Process(&service.supervisor),
        ],
        QueueConfig::new(16, MAX_MESSAGE_BYTES),
    )?;
    requests.handle().set_access(
        Principal::Identity(identity("desktopmgr")?),
        ObjectRights::OBSERVE,
    )?;
    let accounts =
        Endpoint::Accounts.publish(0, &[Principal::Everyone], QueueConfig::new(16, 8192))?;

    dispatcher.on_service(service, |auth, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            auth.finish(dispatcher, Some(SESSION_UNAVAILABLE))?;
            dispatcher.stop();
        }
        Ok(())
    })?;
    dispatcher.on_message(ACCOUNTS, accounts, |auth, _, packet| {
        let request = Zeroizing::new(packet.data);
        if packet.kind == ACCOUNT_REQUEST
            && let Some(reply) = packet.attachment
            && reply
                .query::<QueueOwner>()
                .is_ok_and(|q| q.pid == packet.sender)
        {
            let result = store::request(&mut auth.db, packet.sender, &request);
            let data = result.unwrap_or_else(|_| SESSION_ACCESS_DENIED.to_le_bytes().to_vec());
            let _ = Message::new(ACCOUNT_REQUEST, &data, &[])?.try_send(&reply);
        }
        Ok(())
    })?;
    let keys = MessageQueue::create(QueueConfig::new(32, 1024))?;
    dispatcher.on_queue(LOGIN_INPUT, keys, |auth, _, queue| {
        let Some(packet) = Packet::receive(queue)? else {
            return Ok(());
        };
        let data = Zeroizing::new(packet.data);
        let Some((token, body)) = data.split_first_chunk::<16>() else {
            return Ok(());
        };
        let Some((active, prompt)) = &mut auth.login else {
            return Ok(());
        };
        if packet.kind != LOGIN_KEY
            || packet.attachment.is_some()
            || token != active
            || body.len() != 6
            || Endpoint::DesktopControl.owner(0).ok() != Some(packet.sender)
        {
            return Ok(());
        }
        let usage = u16::from_le_bytes(body[..2].try_into()?);
        let text = char::from_u32(u32::from_le_bytes(body[2..].try_into()?));
        if matches!(usage, 0x28 | 0x58) && prompt.entering_password {
            let now = monotonic()?;
            if now < auth.next_attempt {
                return Ok(());
            }
            auth.next_attempt = now + Duration::from_secs(1);
        }
        if let Some(user) = prompt.input(usage, text, &auth.db, false) {
            let mut result = token.to_vec();
            auth.db.identity(user, false).encode(&mut result);
            if let Ok(control) = Endpoint::SessionControl.open(0)
                && let Ok(response) = Message::new(AUTH_RESULT, &result, &[])
                && response.send(&control).is_ok()
            {
                auth.login = None;
            }
        }
        auth.present_login(token, queue)
    })?;
    dispatcher.on_queue(REQUESTS, requests, |auth, dispatcher, queue| {
        let Some(packet) = Packet::receive(queue)? else {
            return Ok(());
        };
        if packet.kind == SERVICE_IDENTITY {
            if Endpoint::InitControl.owner(0).ok() == Some(packet.sender)
                && let Some(reply) = packet.attachment
                && reply
                    .query::<QueueOwner>()
                    .is_ok_and(|q| q.pid == packet.sender)
            {
                let mut data = Vec::new();
                let account = match packet.data.strip_prefix(&[0]) {
                    Some(bytes) => words::<1>(bytes)
                        .and_then(|[id]| auth.db.accounts.iter().find(|a| a.id == id)),
                    None => from_utf8(&packet.data).ok().and_then(|name| {
                        auth.db
                            .accounts
                            .iter()
                            .find(|a| a.name.eq_ignore_ascii_case(name))
                    }),
                };
                if let Some(account) = account
                    && account.active()
                    && !account.administrator()
                {
                    auth.db.identity(account, false).encode(&mut data);
                }
                if let Ok(response) = Message::new(SERVICE_IDENTITY, &data, &[]) {
                    let _ = response.try_send(&reply);
                }
            }
            return Ok(());
        }
        if packet.kind == ACCOUNT_CLOSED {
            if packet.attachment.is_none()
                && let Some([user, generation]) = words(&packet.data)
                && generation != 0
                && let Some(index) = auth
                    .db
                    .accounts
                    .iter()
                    .position(|a| a.id == user && a.pending_logout == generation)
            {
                let key = (user, generation);
                if packet.sender == auth.bound && auth.bound != 0 {
                    auth.sessions_closed.insert(key);
                } else if Endpoint::InitControl.owner(0).ok() == Some(packet.sender) {
                    auth.services_closed.insert(key);
                } else {
                    return Ok(());
                }
                if !auth.sessions_closed.contains(&key) || !auth.services_closed.contains(&key) {
                    return Ok(());
                }
                auth.sessions_closed.remove(&key);
                auth.services_closed.remove(&key);
                let mut next = auth.db.clone();
                if next.accounts[index].pending_delete {
                    next.accounts.remove(index);
                } else {
                    next.accounts[index].pending_logout = 0;
                }
                if let Err(error) = store::persist(&mut auth.db, next) {
                    user_std::log!("auth: cannot complete sign-out: {error}");
                }
            }
            return Ok(());
        }
        if matches!(packet.kind, AUTH_BEGIN | AUTH_CANCEL) {
            let Ok(token) = <&[u8; 16]>::try_from(packet.data.as_slice()) else {
                return Ok(());
            };
            if packet.sender != auth.bound || packet.attachment.is_some() {
                return Ok(());
            }
            if packet.kind == AUTH_BEGIN {
                auth.login = Some((*token, Prompt::default()));
            } else if auth.login.as_ref().is_some_and(|(id, _)| id == token) {
                auth.login = None;
            } else {
                return Ok(());
            }
            return auth.present_login(token, dispatcher.queue(LOGIN_INPUT)?);
        }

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
            let Some([user]) = words(user) else {
                return Ok(());
            };
            let status = if !matches!(operation, ELEVATE_PROCESS | INSTALL_DRIVER | SWITCH_MANAGER)
                || session == 0
                || requester == 0
                || user == 0
            {
                INVALID_ARGUMENT
            } else if auth.pending.is_some() {
                SESSION_BUSY
            } else if let Some(account) =
                auth.db.accounts.iter().find(|a| a.id == user && a.active())
            {
                let method = if operation == SWITCH_MANAGER
                    || account.administrator()
                    || (operation == INSTALL_DRIVER
                        && auth
                            .db
                            .privileges(account, false)
                            .contains(GroupPrivileges::INSTALL_DRIVERS))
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
                        approver: user,
                        method,
                        presented: false,
                    });
                }
                return Ok(());
            } else {
                SESSION_ACCESS_DENIED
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
            if arguments.len() as u64 != arguments_len
                || image.is_empty()
                || (operation != SWITCH_MANAGER && detail.is_empty())
            {
                return None;
            }
            let image = from_utf8(image).ok()?;
            let detail = from_utf8(detail).ok()?;
            let arguments = from_utf8(arguments).ok()?.replace('\0', " ");
            let detail = match operation {
                SWITCH_MANAGER => format!("Use this window manager? {image}"),
                ELEVATE_PROCESS => format!("Run elevated: {image} {arguments} in {detail}"),
                INSTALL_DRIVER if arguments.is_empty() => {
                    format!("Install driver: {image} {detail}")
                }
                _ => return None,
            };
            if detail.len() > 190 || !detail.is_ascii() || detail.chars().any(char::is_control) {
                return None;
            }
            Some((desktop, detail))
        })();
        let Some((desktop, detail)) = details else {
            return auth.finish(dispatcher, Some(INVALID_ARGUMENT));
        };
        let result = (|| -> Result<()> {
            let session = SessionInfo {
                session_id: desktop,
                desktop_pid: Endpoint::DesktopControl.owner(0)?,
                manager_pid: pending.owner,
            };
            let window = Window::create_buffered(
                session,
                Bounds {
                    x: 16,
                    y: 16,
                    width: 496,
                    height: 304,
                },
                WindowRole::Application,
                Buffering::Single,
            )?;
            let consent = pending.method == CONSENT;
            let mut prompt = Prompt {
                detail,
                ..Default::default()
            };
            let mut ready = Some([token, operation, desktop].map(u64::to_le_bytes));
            let mut mapped = false;
            dispatcher.on_ready(INPUT, window, move |auth, dispatcher, window| {
                while let Some(event) = window.poll_event()? {
                    let mut status = None;
                    match event {
                        Event::KeyDown { usage: ESCAPE, .. } | Event::CloseRequested => {
                            status = Some(SESSION_ACCESS_DENIED)
                        }
                        Event::KeyDown {
                            usage: 0x1c,
                            repeat: false,
                            ..
                        } if consent => status = Some(OK),
                        Event::KeyDown {
                            usage,
                            repeat: false,
                            ..
                        } if !consent => {
                            let now = monotonic()?;
                            if matches!(usage, 0x28 | 0x58) && prompt.entering_password {
                                if now < auth.next_attempt {
                                    continue;
                                }
                                auth.next_attempt = now + Duration::from_secs(1);
                            }
                            if let Some(approver) = prompt.input(usage, None, &auth.db, true)
                                && let Some(pending) = &mut auth.pending
                            {
                                pending.approver = approver.id;
                                status = Some(OK)
                            }
                        }
                        Event::TextInput(ch) if !consent => {
                            prompt.input(0, Some(ch), &auth.db, true);
                        }
                        Event::SurfaceAvailable => mapped = true,
                        Event::SurfaceRevoked => {
                            mapped = false;
                            continue;
                        }
                        Event::Paint => {}
                        Event::SurfaceFailed => {
                            return auth.finish(dispatcher, Some(SESSION_UNAVAILABLE));
                        }
                        _ => continue,
                    }
                    if status.is_some() {
                        return auth.finish(dispatcher, status);
                    }
                    if mapped {
                        prompt.paint(window, consent)?;
                        if let Some(data) = ready.take()
                            && let Some(pending) = &auth.pending
                        {
                            Message::new(APPROVAL_READY, data.as_flattened(), &[])?
                                .send(&pending.manager)?;
                        }
                    }
                }
                Ok(())
            })?;
            pending.presented = true;
            Ok(())
        })();
        if result.is_err() {
            auth.finish(dispatcher, Some(SESSION_UNAVAILABLE))?;
        }
        Ok(())
    })?;
    dispatcher.before_wait(|auth, dispatcher| {
        let now = monotonic()?;
        if now >= auth.retry {
            auth.retry = now + Duration::from_millis(500);
            let current = Endpoint::SessionControl.owner(0).unwrap_or(0);
            if current != auth.bound {
                auth.finish(dispatcher, None)?;
                auth.login = None;
                auth.bound = 0;
                if current != 0
                    && let Ok(manager) = Endpoint::SessionControl.open(0)
                    && Message::new(
                        AUTH_BIND,
                        &[],
                        &[Grant::queue(dispatcher.queue(REQUESTS)?.handle())],
                    )?
                    .try_send(&manager)
                    .is_ok()
                {
                    auth.bound = current;
                }
            }
            if auth.bound != 0
                && auth.db.accounts.iter().any(|a| a.pending_logout != 0)
                && let Ok(manager) = Endpoint::SessionControl.open(0)
                && let Ok(init) = Endpoint::InitControl.open(0)
            {
                for account in auth.db.accounts.iter().filter(|a| a.pending_logout != 0) {
                    let key = (account.id, account.pending_logout);
                    let data = [account.id, account.pending_logout].map(u64::to_le_bytes);
                    if !auth.sessions_closed.contains(&key) {
                        let _ = Message::new(ACCOUNT_LOGOUT, data.as_flattened(), &[])?
                            .try_send(&manager);
                    }
                    if !auth.services_closed.contains(&key) {
                        let _ =
                            Message::new(ACCOUNT_LOGOUT, data.as_flattened(), &[])?.try_send(&init);
                    }
                }
            }
        }
        Ok(Some(auth.retry))
    });
    dispatcher.spawn(Auth {
        db: store::load()?,
        ..Default::default()
    })?;
    Ok(())
}
