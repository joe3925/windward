use crate::Manager;
use crate::processes::{Command, DesktopState, Processes, Role, State, Ticket};
use alloc::format;
use alloc::string::String;
use core::str::from_utf8;
use user_api::Handle;
use user_api::message::Message;
use user_api::process::ProcessExitStatus;
use user_api::system::monotonic;
use user_rt::Dispatcher;
use user_std::abi::{
    INVALID_ARGUMENT, OK, SESSION_ACCESS_DENIED, SESSION_BUSY, SESSION_CLOSING, SESSION_INFO,
    SESSION_LAUNCH, SESSION_MEMBER, SESSION_NOT_FOUND, SESSION_UNAVAILABLE, SESSION_WAIT,
};
use user_std::ipc::{Packet, words};
use user_std::log;

pub fn path(bytes: &[u8], base: Option<&str>) -> Option<String> {
    if bytes.is_empty() || bytes.len() > 4096 || bytes.contains(&0) {
        return None;
    }
    let value = from_utf8(bytes).ok()?;
    let absolute = match bytes {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => String::from(value),
        [b'/' | b'\\', ..] => return None,
        _ => format!("{}\\{value}", base?),
    };
    let mut result = String::from(&absolute[..2]);
    for component in absolute[3..].split(['/', '\\']) {
        match component {
            "" | "." => {}
            ".." => result.truncate(result.rfind('\\')?),
            name if name.contains(':') || name.ends_with(['.', ' ']) => return None,
            name => {
                result.push('\\');
                result.push_str(name);
            }
        }
    }
    if result.len() == 2 {
        result.push('\\');
    }
    (result.len() <= 4096).then_some(result)
}

pub fn respond<const N: usize>(queue: &Handle, kind: u32, data: [u64; N]) -> bool {
    let payload = data.map(u64::to_le_bytes);
    Message::new(kind, payload.as_flattened(), &[])
        .and_then(|m| m.send(queue))
        .is_ok()
}

pub fn deliver(queue: &Handle, status: ProcessExitStatus) -> bool {
    let result = u64::from(status.code) | (u64::from(status.reason as u32) << 32);
    respond(queue, SESSION_WAIT, [OK, result])
}

impl Processes {
    pub fn request(
        &mut self,
        dispatcher: &mut Dispatcher<Manager>,
        packet: Packet,
        launch_session: Option<u64>,
    ) {
        let Packet {
            sender,
            kind,
            data,
            attachment: Some(reply),
        } = packet
        else {
            return;
        };
        let reject = |error| {
            respond(&reply, kind, [error]);
        };
        if launch_session.is_none() && kind == SESSION_MEMBER {
            if self.desktop_pid == 0 || sender != self.desktop_pid {
                return reject(SESSION_ACCESS_DENIED);
            }
            let Some([id, pid]) = words(&data) else {
                return reject(INVALID_ARGUMENT);
            };
            let member = self.membership.get(&pid) == Some(&id)
                && self
                    .sessions
                    .get(&id)
                    .is_some_and(|s| s.state != State::Closing && s.desktop.is_some());
            respond(&reply, kind, [OK, u64::from(member)]);
            return;
        }
        let Some(&id) = self.membership.get(&sender) else {
            return reject(SESSION_ACCESS_DENIED);
        };
        if launch_session.is_some_and(|scope| scope != id) {
            return reject(SESSION_ACCESS_DENIED);
        }
        let session = &self.sessions[&id];
        match (launch_session, kind) {
            (None, SESSION_INFO) if data.is_empty() => {
                let desktop = if session
                    .desktop
                    .as_ref()
                    .is_some_and(|d| d.state == DesktopState::Ready)
                {
                    self.desktop_pid
                } else {
                    0
                };
                respond(&reply, kind, [OK, id, desktop]);
            }
            (Some(_), SESSION_WAIT) => {
                let Some([launch]) = words(&data) else {
                    return reject(INVALID_ARGUMENT);
                };
                if let Some(&(_, status)) = session.processes[&sender]
                    .completed
                    .iter()
                    .find(|(id, _)| *id == launch)
                {
                    deliver(&reply, status);
                    return;
                }
                let Some(ticket) = self.tickets.get_mut(&launch) else {
                    return reject(SESSION_NOT_FOUND);
                };
                if ticket.owner != sender {
                    return reject(SESSION_ACCESS_DENIED);
                }
                if let Some(previous) = ticket.waiter.replace(reply) {
                    respond(&previous, SESSION_WAIT, [SESSION_BUSY]);
                }
            }
            (Some(_), SESSION_LAUNCH) => {
                if session.state == State::Closing {
                    return reject(SESSION_CLOSING);
                }
                if session.state != State::Active {
                    return reject(SESSION_ACCESS_DENIED);
                }
                if self.membership.len() >= self.limit {
                    return reject(SESSION_BUSY);
                }
                let Some((header, mut rest)) = data.split_first_chunk::<16>() else {
                    return reject(INVALID_ARGUMENT);
                };
                let mut fields = [&[][..]; 4];
                for (dest, size) in fields.iter_mut().zip(header.as_chunks::<4>().0) {
                    let Some((field, tail)) =
                        rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                    else {
                        return reject(INVALID_ARGUMENT);
                    };
                    *dest = field;
                    rest = tail;
                }
                let [image, directory, arguments, environment] = fields;
                let Some(directory) = path(directory, None) else {
                    return reject(INVALID_ARGUMENT);
                };
                let Some(image) = path(image, Some(&directory)) else {
                    return reject(INVALID_ARGUMENT);
                };
                let relative = image[3..].to_ascii_lowercase();
                if !rest.is_empty() || !relative.ends_with(".exe") {
                    return reject(INVALID_ARGUMENT);
                }
                if relative.starts_with("system\\services\\") || relative == "system\\init.exe" {
                    return reject(SESSION_ACCESS_DENIED);
                }
                let Some(launch) = self.last_launch.checked_add(1) else {
                    return reject(SESSION_UNAVAILABLE);
                };
                let command = Command {
                    image: &image,
                    directory: &directory,
                    arguments,
                    environment,
                };
                let pid = match self.spawn(dispatcher, id, Role::Application(launch), command) {
                    Ok(pid) => pid,
                    Err(error) => {
                        log!("sessionmgr: application launch failed ({error})");
                        return reject(SESSION_UNAVAILABLE);
                    }
                };
                self.last_launch = launch;
                self.tickets.insert(
                    launch,
                    Ticket {
                        owner: sender,
                        waiter: None,
                    },
                );
                if !respond(&reply, kind, [OK, launch, pid]) {
                    self.tickets.remove(&launch);
                    if let Some(session) = self.sessions.get_mut(&id)
                        && let Some(child) = session.processes.get_mut(&pid)
                    {
                        child.stop(monotonic().unwrap_or_default());
                    }
                }
            }
            _ => reject(INVALID_ARGUMENT),
        }
    }
}
