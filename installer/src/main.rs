#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

extern crate alloc;
mod screen;
mod setup;

use alloc::sync::Arc;
use core::time::Duration;
use screen::Screen;
use setup::Setup;
use user_api::Error;
use user_api::input::InputStream;
use user_api::io::{BlockingQueue, IoDomain};
use user_api::process::STARTUP_INITIAL;
use user_api::system::monotonic;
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
    let cursor = Arc::new(CursorImage::load("Arrow")?);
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
                        if event.kind == POINTER {
                            setup.screen.mouse_events += 1;
                            setup.pointer(event.data[0] as i32 as i64, event.data[1] as i32 as i64, click);
                        } else if pressed {
                            setup.key(event.data[0], installer.state.pressed[3] & (0x22u64 << 32) != 0);
                        }
                    }
                }
                Err(Error::Overflow) => {
                    let snapshot = input.resync(&mut installer.io)?;
                    setup.pointer(
                        snapshot.total_x.wrapping_sub(installer.state.total_x),
                        snapshot.total_y.wrapping_sub(installer.state.total_y),
                        false,
                    );
                    installer.state = snapshot;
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
        let now = monotonic()?;
        if setup.installing.is_some() && now >= setup.screen.next_frame {
            setup.draw();
        }
        let next = setup.screen.tick(now, setup.installing.is_some());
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
