pub use crate::abi::{LaunchedProcess, SessionInfo};
use crate::{Error, abi, imports};
use core::time::Duration;
use user_api::Handle;
pub use user_api::process::{ExitReason, ProcessExitStatus};
use user_api::user_types::status::is_err;

pub fn launch(
    image: &str,
    working_directory: &str,
    arguments: &[u8],
    environment: &[u8],
) -> Result<LaunchedProcess, Error> {
    launch_process(image, working_directory, arguments, environment, false)
}

pub fn launch_elevated(
    image: &str,
    working_directory: &str,
    arguments: &[u8],
    environment: &[u8],
) -> Result<LaunchedProcess, Error> {
    launch_process(image, working_directory, arguments, environment, true)
}

fn launch_process(
    image: &str,
    working_directory: &str,
    arguments: &[u8],
    environment: &[u8],
    elevated: bool,
) -> Result<LaunchedProcess, Error> {
    let launch = if elevated {
        imports::session_launch_elevated
    } else {
        imports::session_launch
    };
    let mut process = LaunchedProcess::default();
    let status = unsafe {
        launch(
            image.as_ptr().cast(),
            image.len(),
            working_directory.as_ptr().cast(),
            working_directory.len(),
            arguments.as_ptr(),
            arguments.len(),
            environment.as_ptr(),
            environment.len(),
            &raw mut process,
        )
    };
    Error::check(status, 0)?;
    Ok(process)
}

pub fn install_driver(manifest_path: &str, image_path: &str) -> Result<(), Error> {
    let status = unsafe {
        imports::session_install_driver(
            manifest_path.as_ptr().cast(),
            manifest_path.len(),
            image_path.as_ptr().cast(),
            image_path.len(),
        )
    };
    Error::check(status, 0)
}

pub fn wait(id: u64) -> Result<ProcessExitStatus, Error> {
    wait_for(id, abi::SESSION_WAIT_INFINITE)
}

pub fn wait_timeout(id: u64, timeout: Duration) -> Result<ProcessExitStatus, Error> {
    let ns = timeout
        .as_nanos()
        .min(u128::from(abi::SESSION_WAIT_INFINITE - 1));
    wait_for(id, ns as u64)
}

fn wait_for(id: u64, timeout_ns: u64) -> Result<ProcessExitStatus, Error> {
    let mut exit = ProcessExitStatus {
        code: 0,
        reason: ExitReason::Exited,
    };
    let status = unsafe { imports::session_wait(id, timeout_ns, &raw mut exit) };
    Error::check(status, 0)?;
    Ok(exit)
}

pub fn info() -> Result<SessionInfo, Error> {
    let mut info = SessionInfo::default();
    let status = unsafe { imports::session_info(&raw mut info) };
    Error::check(status, 0)?;
    Ok(info)
}

pub fn member(session_id: u64, pid: u64) -> Result<bool, Error> {
    let mut member = 0;
    let status = unsafe { imports::session_member(session_id, pid, &raw mut member) };
    Error::check(status, 0)?;
    Ok(member != 0)
}

pub fn window_manager() -> Result<Handle, Error> {
    let mut raw = 0;
    let status = unsafe { imports::session_window_manager(&raw mut raw) };
    Error::check(status, 0)?;
    if raw == 0 || is_err(raw) {
        return Err(Error::InvalidData);
    }
    Ok(unsafe { Handle::from_raw(raw) })
}
