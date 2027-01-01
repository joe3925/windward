#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;

mod approval;
mod control;
mod image;
mod ipc;
mod processes;
mod screen;

use alloc::collections::BTreeMap;
use control::Control;
use core::time::Duration;
use ipc::{path, respond};
use processes::{EXIT_BASE, PUBLISH, Processes, State};
use registry_format::{Key, Message};
use user_api::io::{BlockingQueue, IoDomain};
use user_api::message::{MessageQueue, QueueConfig};
use user_api::object::Principal;
use user_api::system::monotonic;
use user_api::user_types::message::MAX_MESSAGE_BYTES;
use user_api::user_types::object::QueueOwner;
use user_rt::{Dispatcher, Startup};
use user_std::ipc::Packet;
use user_std::object::{Directory, Endpoint};
use user_std::process::open_process;
use user_std::service::{Result, Service, ServiceEvent};
use windward_protocol::session::{AUTH_BIND, LOGIN_BIND, LOGIN_BOUND, MAX_DESKTOPS};

user_rt::service_entry!(run);

const SYSTEM: u64 = 1;
const INFORMATION: u64 = 2;
const CONTROL: u64 = 3;
const SCREEN: u64 = 4;
const AUTH_EXIT: u64 = 5;
const DISPLAY_EXIT: u64 = 6;
const DESKTOP_EXIT: u64 = 7;
const LOGIN_EXIT: u64 = 8;
const IMAGE_READY: u64 = 9;

struct Manager {
    controller: Control,
    processes: Processes,
}

fn run(startup: Startup<'_>, service: Service) -> Result<()> {
    let parameters = Key::decode(startup.environment)?;
    let max_processes = parameters
        .number("MaxProcesses")
        .filter(|n| (1..=2048).contains(n))
        .ok_or("invalid session process limit")? as usize;
    let working_directory = parameters
        .string("WorkingDirectory")
        .and_then(|s| path(s.as_bytes(), None))
        .ok_or("invalid session WorkingDirectory")?;
    let terminal = if parameters.values.contains_key("Terminal") {
        Some(
            parameters
                .string("Terminal")
                .and_then(|s| path(s.as_bytes(), None))
                .filter(|s| s.ends_with(".exe"))
                .ok_or("invalid session Terminal")?,
        )
    } else {
        None
    };
    let domain = IoDomain::new(0)?;
    let information = Endpoint::SessionInformation.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    let control = Endpoint::SessionControl.publish(0, Principal::Everyone, QueueConfig::new(128, 65536))?;
    let replies = MessageQueue::create(QueueConfig::new(256, MAX_MESSAGE_BYTES))?;
    let processes = Processes {
        root: Directory::Sessions.open(0, PUBLISH)?,
        sessions: BTreeMap::new(),
        membership: BTreeMap::new(),
        tickets: BTreeMap::new(),
        last_launch: 0,
        io: BlockingQueue::new(&domain)?,
        limit: max_processes,
        terminal,
        working_directory,
        desktop_pid: 0,
        desktop_process: None,
    };
    let mut dispatcher = Dispatcher::<Manager>::with_domain(
        &domain,
        max_processes + MAX_DESKTOPS + EXIT_BASE as usize,
    )?;
    dispatcher.on_service(service, |state, _, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            state.controller.shutdown = true;
        }
        Ok(())
    })?;
    dispatcher.on_queue(SYSTEM, startup.system_queue, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    let prepared = MessageQueue::create(QueueConfig::new(4, 8))?;
    dispatcher.on_queue(IMAGE_READY, prepared, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    dispatcher.on_message(INFORMATION, information, |state, dispatcher, packet| {
        state.request(dispatcher, packet, None);
        Ok(())
    })?;
    dispatcher.on_queue(CONTROL, control, |state, dispatcher, queue| {
        if dispatcher.service()?.inbox.peek()?.is_none()
            && dispatcher.queue(SCREEN)?.peek()?.is_none()
            && let Some(packet) = Packet::receive(queue)?
        {
            let now = monotonic()?;
            let controller = &mut state.controller;
            controller.refresh(&mut state.processes, dispatcher, now)?;
            let (endpoint, key, previous) = match packet.kind {
                LOGIN_BIND => (Endpoint::Login, LOGIN_EXIT, controller.login),
                AUTH_BIND => (Endpoint::Authenticate, AUTH_EXIT, controller.auth),
                _ => {
                    controller.receive(&mut state.processes, dispatcher, packet, now);
                    return Ok(());
                }
            };
            let Some(inbox) = packet.attachment else {
                return Ok(());
            };
            let sender = packet.sender;
            if controller.shutdown
                || !packet.data.is_empty()
                || endpoint.owner(0).ok() != Some(sender)
                || !matches!(inbox.query(), Ok(QueueOwner { pid }) if pid == sender)
            {
                return Ok(());
            }
            if endpoint == Endpoint::Login && !respond(&inbox, LOGIN_BOUND, []) {
                return Ok(());
            }
            if sender != previous {
                let Ok(process) = open_process(sender) else {
                    return Ok(());
                };
                dispatcher.cancel(key)?;
                dispatcher.on_process(key, &process, move |state, _, _| {
                    state.controller.set_inbox(endpoint, 0, None);
                    Ok(())
                })?;
            }
            controller.set_inbox(endpoint, sender, Some(inbox));
        }
        Ok(())
    })?;
    dispatcher.on_queue(SCREEN, replies, |state, _, queue| {
        let Manager {
            controller,
            processes,
        } = state;
        controller.screen.receive(queue, monotonic()?, |pid| {
            if pid == processes.desktop_pid {
                return controller.desktop_control.as_ref();
            }
            let id = controller.active?;
            processes
                .sessions
                .get(&id)?
                .processes
                .get(&pid)?
                .inbox
                .as_ref()
        })
    })?;
    dispatcher.before_wait(|state, dispatcher| {
        let Manager {
            controller,
            processes,
        } = state;
        let now = monotonic()?;
        if controller.shutdown {
            for session in processes.sessions.values_mut() {
                if session.state != State::Closing {
                    session.withdraw(now);
                }
            }
        }
        controller.refresh(processes, dispatcher, now)?;
        if controller.shutdown && processes.sessions.is_empty() {
            dispatcher.stop();
        }
        Ok(Some(now + Duration::from_millis(200)))
    });
    dispatcher.spawn(Manager {
        controller: Control::default(),
        processes,
    })?;
    Ok(())
}
