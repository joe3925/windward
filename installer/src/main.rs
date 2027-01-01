#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;
mod screen;
mod setup;

use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use core::time::Duration;
use registry_format::{Key, Message, SERVICES_ROOT};
use screen::Screen;
use setup::Setup;
use user_api::Error;
use user_api::input::InputStream;
use user_api::io::{BlockingQueue, IoDomain};
use user_api::process::STARTUP_INITIAL;
use user_api::system::{monotonic, registry_read_key};
use user_api::thread;
use user_api::user_types::device::input::{InputEvent, InputState, KEY, POINTER};
use user_rt::{Dispatcher, Startup};
use user_std::input::{CursorImage, open_input};
use user_std::log;
use user_std::service::Result;

user_rt::program_entry!(run);

const SYSTEM: u64 = 0;
const INPUT: u64 = 1;

struct Installer {
    setup: Option<Setup>,
    io: BlockingQueue,
    input: Option<InputStream>,
    state: InputState,
    ready: bool,
    retry: Duration,
}

fn run(startup: Startup<'_>) -> Result<()> {
    if startup.flags & STARTUP_INITIAL == 0 {
        return Err("installer requires initial process privileges".into());
    }
    let path = format!("{SERVICES_ROOT}/desktopmgr/Parameters");
    let mut bytes = vec![0; registry_read_key(&path, &mut []).unwrap_or(0)];
    let parameters = if bytes.is_empty() {
        Key::default()
    } else {
        let size = registry_read_key(&path, &mut bytes)?;
        Key::decode(bytes.get(..size).ok_or(Error::InvalidData)?)?
    };
    let cursor = Arc::new(CursorImage::load(parameters.string("Cursor"))?);
    let domain = IoDomain::new(0)?;
    let mut dispatcher = Dispatcher::<Installer>::with_domain(&domain, 2)?;
    dispatcher.on_queue(SYSTEM, startup.system_queue, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    let mut display_attempts = 0u64;
    dispatcher.before_wait(move |installer, dispatcher| {
        if installer.setup.is_none() {
            match Screen::open(&mut installer.io, &cursor) {
                Ok(screen) => installer.setup = Some(Setup::scan(screen)),
                Err(error) => {
                    display_attempts += 1;
                    if display_attempts.is_multiple_of(50) {
                        log!("installer: display unavailable after {display_attempts} attempts ({error})");
                    }
                    thread::yield_now()?;
                    return Ok(Some(Duration::ZERO));
                }
            }
        }
        if installer.input.is_none() {
            let now = monotonic()?;
            if now >= installer.retry {
                match open_input(&mut installer.io) {
                    Ok((input, notifications, initial)) => {
                        installer.state = initial;
                        dispatcher.on_queue(INPUT, notifications, |installer, _, queue| {
                            while queue.discard()? {}
                            installer.ready = true;
                            Ok(())
                        })?;
                        installer.input = Some(input);
                        installer.ready = true;
                    }
                    Err(_) => installer.retry = now + Duration::from_secs(1),
                }
            }
        }
        let setup = installer.setup.as_mut().unwrap();
        if let Some(input) = installer.input.as_mut() && installer.ready {
            let mut events = [InputEvent::default(); 32];
            match input.read(&mut events) {
                Ok(count) => {
                    for event in &events[..count] {
                        let key = event.data[0] as usize;
                        let pressed = event.kind == KEY
                            && key < 256
                            && event.data[1] != 0
                            && installer.state.pressed[key / 64] & (1 << (key % 64)) == 0;
                        let click = installer.state.buttons & 1 == 0 && event.data[4] & 1 != 0;
                        installer.state.apply(event);
                        if pressed || event.kind == POINTER {
                            setup.input(event, click);
                        }
                    }
                }
                Err(Error::Overflow) => {
                    installer.state = input.resync(&mut installer.io)?;
                }
                Err(Error::Closed) => {
                    dispatcher.cancel(INPUT)?;
                    installer.input = None;
                    installer.ready = false;
                    installer.state = InputState::default();
                    return Ok(Some(Duration::ZERO));
                }
                Err(error) => return Err(error.into()),
            }
            installer.ready = !input.arm();
        }
        setup.screen.tick(monotonic()?, true);
        let next = setup.screen.next_frame;
        Ok(Some(if installer.input.is_none() {
            installer.retry.min(next)
        } else if installer.ready {
            Duration::ZERO
        } else {
            next
        }))
    });
    dispatcher.spawn(Installer {
        setup: None,
        io: BlockingQueue::new(&domain)?,
        input: None,
        state: InputState::default(),
        ready: false,
        retry: Duration::ZERO,
    })?;
    Ok(())
}
