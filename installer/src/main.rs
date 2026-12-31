#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

use user_api::process::STARTUP_INITIAL;
use user_rt::{Dispatcher, Startup};
use user_std::service::Result;

user_rt::program_entry!(run);

fn run(startup: Startup<'_>) -> Result<()> {
    if startup.flags & STARTUP_INITIAL == 0 {
        return Err("installer requires initial process privileges".into());
    }
    let mut dispatcher = Dispatcher::new(1)?;
    dispatcher.on_queue(0, startup.system_queue, |_, _, queue| {
        while queue.discard()? {}
        Ok(())
    })?;
    dispatcher.spawn(())?;
    Ok(())
}
