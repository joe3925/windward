use crate::io::{domain, status};
use crate::object::open;
use crate::output;
use core::ffi::c_char;
use core::slice::{from_raw_parts, from_raw_parts_mut};
use core::str::from_utf8;
use core::time::Duration;
use user_api::io::{Completion, CompletionQueue, IoCompletion, Operation};
use user_api::memory::Reservation;
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::ObjectRights;
use user_api::process::{ExitReason, ProcessExitStatus};
use user_api::system::monotonic;
use user_api::user_types::message::{MAX_MESSAGE_BYTES, MIN_QUEUE_SLOTS};
use user_api::user_types::status::{CommonErr, SyscallError};
use user_std_abi::{
    INVALID_ARGUMENT, INVALID_DATA, LaunchedProcess, NO_MEMORY, OBJECT_PROGRAM, OK,
    QUEUE_SESSION_INFORMATION, QUEUE_SESSION_LAUNCH, QUEUE_WINDOW_MANAGER, SERVICE_INSTALL,
    SESSION_ACCESS_DENIED, SESSION_INFO, SESSION_INSTALL_DRIVER, SESSION_LAUNCH,
    SESSION_LAUNCH_ELEVATED, SESSION_MEMBER, SESSION_NOT_FOUND, SESSION_TIMEOUT,
    SESSION_UNAVAILABLE, SESSION_WAIT, SESSION_WAIT_INFINITE, SessionInfo,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn service_error(code: u64) -> u64 {
    match SyscallError::decode(code) {
        Some(SyscallError::Common(CommonErr::AccessDenied, _)) => SESSION_ACCESS_DENIED,
        Some(SyscallError::Common(CommonErr::ResourceExhausted, _)) => NO_MEMORY,
        _ => SESSION_UNAVAILABLE,
    }
}

fn request<const N: usize>(
    kind: u32,
    bytes: &[u8],
    deadline: Option<Duration>,
    session: Option<SessionInfo>,
) -> Result<(u64, [u64; N]), u64> {
    let (endpoint, scope) = match (kind, session) {
        (
            SESSION_LAUNCH
            | SESSION_LAUNCH_ELEVATED
            | SESSION_INSTALL_DRIVER
            | SESSION_WAIT
            | SERVICE_INSTALL,
            Some(info),
        ) => (QUEUE_SESSION_LAUNCH, info.session_id),
        (SESSION_INFO | SESSION_MEMBER, None) => (QUEUE_SESSION_INFORMATION, 0),
        _ => return Err(INVALID_ARGUMENT),
    };
    let target = open(endpoint, scope, ObjectRights::SUBMIT).map_err(service_error)?;
    let mut reply = MessageQueue::create(QueueConfig::new(MIN_QUEUE_SLOTS, 32)).map_err(status)?;
    let queue = CompletionQueue::new(domain().map_err(status)?, 2, 2).map_err(status)?;
    let receive = queue
        .submit(Operation::mq_wait(reply.handle(), reply.consumed()))
        .map_err(status)?;
    if let Some(info) = session {
        let program =
            open(OBJECT_PROGRAM, info.manager_pid, ObjectRights::WAIT).map_err(service_error)?;
        queue
            .submit(Operation::process_wait(&program))
            .map_err(status)?;
    }
    Message::new(kind, bytes, &[Grant::queue(reply.handle())])
        .map_err(status)?
        .send(&target)
        .map_err(|error| service_error(status(error)))?;

    let mut event = [IoCompletion::default()];
    let timeout = match deadline {
        Some(end) => Some(end.saturating_sub(monotonic().map_err(status)?)),
        None => None,
    };
    let count = queue.wait(&mut event, timeout).map_err(status)?;
    let Some(message) = reply.receive().map_err(status)? else {
        if count == 0 {
            return Err(SESSION_TIMEOUT);
        }
        if event[0].request_id != receive {
            return Err(SESSION_UNAVAILABLE);
        }
        unsafe { Completion::from_raw(event[0]) }.map_err(status)?;
        return Err(INVALID_DATA);
    };
    let descriptor = message.descriptor();
    if descriptor.kind != kind
        || descriptor.count != 0
        || descriptor.flags != 0
        || descriptor.sender == 0
        || session.is_some_and(|info| info.manager_pid != descriptor.sender)
    {
        return Err(INVALID_DATA);
    }
    let (code, payload) = message
        .payload()
        .split_first_chunk::<8>()
        .ok_or(INVALID_DATA)?;
    let code = u64::from_le_bytes(*code);
    if code != OK {
        return Err(if payload.is_empty() {
            code
        } else {
            INVALID_DATA
        });
    }
    let (words, tail) = payload.as_chunks::<8>();
    if !tail.is_empty() {
        return Err(INVALID_DATA);
    }
    let words: &[[u8; 8]; N] = words.try_into().map_err(|_| INVALID_DATA)?;
    Ok((descriptor.sender, words.map(u64::from_le_bytes)))
}

fn information(deadline: Duration) -> Result<SessionInfo, u64> {
    let (manager_pid, [session_id, desktop_pid]) =
        request(SESSION_INFO, &[], Some(deadline), None)?;
    if session_id == 0 {
        return Err(INVALID_DATA);
    }
    Ok(SessionInfo {
        session_id,
        desktop_pid,
        manager_pid,
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_launch(
    image: *const c_char,
    image_len: usize,
    working_directory: *const c_char,
    working_directory_len: usize,
    arguments: *const u8,
    arguments_len: usize,
    environment: *const u8,
    environment_len: usize,
    out: *mut LaunchedProcess,
) -> u64 {
    let fields = [
        (image.cast(), image_len),
        (working_directory.cast(), working_directory_len),
        (arguments, arguments_len),
        (environment, environment_len),
    ];
    unsafe { launch_process(SESSION_LAUNCH, fields, out) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_launch_elevated(
    image: *const c_char,
    image_len: usize,
    working_directory: *const c_char,
    working_directory_len: usize,
    arguments: *const u8,
    arguments_len: usize,
    environment: *const u8,
    environment_len: usize,
    out: *mut LaunchedProcess,
) -> u64 {
    let fields = [
        (image.cast(), image_len),
        (working_directory.cast(), working_directory_len),
        (arguments, arguments_len),
        (environment, environment_len),
    ];
    unsafe { launch_process(SESSION_LAUNCH_ELEVATED, fields, out) }
}

unsafe fn launch_process(
    kind: u32,
    inputs: [(*const u8, usize); 4],
    out: *mut LaunchedProcess,
) -> u64 {
    let launch = || {
        let [id, pid] = unsafe { submit_launch_request(kind, inputs)? };
        if id == 0 || pid == 0 {
            return Err(INVALID_DATA);
        }
        Ok(LaunchedProcess { id, pid })
    };
    unsafe { output(out, launch) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_install_driver(
    manifest_path: *const c_char,
    manifest_len: usize,
    image_path: *const c_char,
    image_len: usize,
) -> u64 {
    let fields = [
        (image_path.cast(), image_len),
        (manifest_path.cast(), manifest_len),
    ];
    match unsafe { submit_launch_request(SESSION_INSTALL_DRIVER, fields) } {
        Ok([]) => OK,
        Err(code) => code,
    }
}

unsafe fn submit_launch_request<const N: usize, const M: usize>(
    kind: u32,
    inputs: [(*const u8, usize); N],
) -> Result<[u64; M], u64> {
    let header_len = N * 4;
    let mut len = header_len;
    let mut fields = [&[][..]; N];
    for (index, (field, (data, size))) in fields.iter_mut().zip(inputs).enumerate() {
        if index < 2 && !(1..=4096).contains(&size) {
            return Err(INVALID_ARGUMENT);
        }
        if size == 0 {
            continue;
        }
        if size > MAX_MESSAGE_BYTES as usize - len || data.is_null() {
            return Err(INVALID_ARGUMENT);
        }
        *field = unsafe { from_raw_parts(data, size) };
        if index < 2 {
            let path = from_utf8(field).map_err(|_| INVALID_ARGUMENT)?;
            let absolute = matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic());
            if path.contains('\0') || ((index == 1 || kind == SESSION_INSTALL_DRIVER) && !absolute)
            {
                return Err(INVALID_ARGUMENT);
            }
            if kind == SESSION_INSTALL_DRIVER
                && (path.ends_with(['/', '\\', '.', ' '])
                    || path[3..].contains([':', '*', '?', '"', '<', '>', '|'])
                    || path.chars().any(char::is_control))
            {
                return Err(INVALID_ARGUMENT);
            }
        }
        len += size;
    }

    let mut local = [0; 512];
    let reservation;
    let packet = if len <= local.len() {
        &mut local[..len]
    } else {
        reservation = Reservation::reserve(len, len).map_err(|_| NO_MEMORY)?;
        unsafe {
            reservation.as_ptr().write_bytes(0, len);
            from_raw_parts_mut(reservation.as_ptr(), len)
        }
    };
    let (header, mut payload) = packet.split_at_mut(header_len);
    let (lengths, _) = header.as_chunks_mut::<4>();
    for (size, field) in lengths.iter_mut().zip(fields) {
        *size = (field.len() as u32).to_le_bytes();
        let (dest, rest) = payload.split_at_mut(field.len());
        dest.copy_from_slice(field);
        payload = rest;
    }
    submit(kind, packet)
}

pub(super) fn submit<const N: usize>(kind: u32, packet: &[u8]) -> Result<[u64; N], u64> {
    let deadline = monotonic().map_err(status)? + TIMEOUT;
    let info = information(deadline)?;
    let deadline = (kind == SESSION_LAUNCH).then_some(deadline);
    let (_, words) = request(kind, packet, deadline, Some(info))?;
    Ok(words)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_wait(id: u64, timeout_ns: u64, out: *mut ProcessExitStatus) -> u64 {
    let wait = || {
        if id == 0 {
            return Err(INVALID_ARGUMENT);
        }
        let now = monotonic().map_err(status)?;
        let deadline =
            (timeout_ns != SESSION_WAIT_INFINITE).then(|| now + Duration::from_nanos(timeout_ns));
        let lookup_deadline = now + TIMEOUT;
        let info = information(deadline.map_or(lookup_deadline, |end| end.min(lookup_deadline)))?;
        let (_, [result]) = request(SESSION_WAIT, &id.to_le_bytes(), deadline, Some(info))?;
        let reason = match (result >> 32) as u32 {
            value if value == ExitReason::Exited as u32 => ExitReason::Exited,
            value if value == ExitReason::Terminated as u32 => ExitReason::Terminated,
            value if value == ExitReason::Fault as u32 => ExitReason::Fault,
            _ => return Err(INVALID_DATA),
        };
        Ok(ProcessExitStatus {
            code: result as u32,
            reason,
        })
    };
    unsafe { output(out, wait) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_info(out: *mut SessionInfo) -> u64 {
    unsafe { output(out, || information(monotonic().map_err(status)? + TIMEOUT)) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_member(session_id: u64, pid: u64, out: *mut u32) -> u64 {
    let member = || {
        if session_id == 0 || pid == 0 {
            return Err(INVALID_ARGUMENT);
        }
        let payload = [session_id.to_le_bytes(), pid.to_le_bytes()];
        let deadline = monotonic().map_err(status)? + TIMEOUT;
        let (_, [member]) = request(SESSION_MEMBER, payload.as_flattened(), Some(deadline), None)?;
        match member {
            0 | 1 => Ok(member as u32),
            _ => Err(INVALID_DATA),
        }
    };
    unsafe { output(out, member) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn session_window_manager(out: *mut u64) -> u64 {
    let window_manager = || {
        let info = information(monotonic().map_err(status)? + TIMEOUT)?;
        if info.desktop_pid == 0 {
            return Err(SESSION_NOT_FOUND);
        }
        let handle = open(QUEUE_WINDOW_MANAGER, info.session_id, ObjectRights::SUBMIT)
            .map_err(service_error)?;
        Ok(handle.into_raw())
    };
    unsafe { output(out, window_manager) }
}
