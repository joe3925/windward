use crate::io::{domain, status};
use crate::object::{borrow, open};
use crate::output;
use crate::session;
use core::ffi::c_char;
use core::slice::from_raw_parts;
use core::str::from_utf8;
use user_api::io::{Completion, CompletionQueue, IoCompletion, Operation};
use user_api::message::{Grant, Message, MessageQueue, QueueConfig};
use user_api::object::ObjectRights;
use user_api::user_sys::sys_create_mq;
use user_api::user_types::message::{MIN_QUEUE_SLOTS, QueueLayout};
use user_api::user_types::object::QueueOwner;
use user_api::user_types::status::{CommonErr, SyscallError, is_err};
use user_std_abi::{
    INVALID_ARGUMENT, INVALID_DATA, OBJECT_PROGRAM, OK, QUEUE_INIT_CONTROL, QUEUE_INIT_INFORMATION,
    SERVICE_INBOX, SERVICE_INSTALL, SERVICE_INSTALL_FAILED, SERVICE_READY, SERVICE_START,
    SERVICE_START_FAILED, SERVICE_SUPERVISOR_EXIT, ServiceInfo,
};

#[unsafe(no_mangle)]
unsafe extern "C" fn service_open(
    arguments: *const u8,
    length: usize,
    bootstrap: u64,
    out: *mut ServiceInfo,
    layout: *mut QueueLayout,
) -> u64 {
    let create = || {
        if arguments.is_null()
            || length != size_of::<u64>()
            || layout.is_null()
            || !layout.is_aligned()
        {
            return Err(INVALID_ARGUMENT);
        }
        borrow(&bootstrap).map_err(status)?;
        let supervisor_pid = u64::from_le_bytes(unsafe { arguments.cast::<[u8; 8]>().read() });
        let supervisor = open(
            OBJECT_PROGRAM,
            supervisor_pid,
            ObjectRights::OBSERVE | ObjectRights::WAIT,
        )?;
        let inbox = unsafe { sys_create_mq(&QueueConfig::new(16, 4096), layout) };
        if is_err(inbox) {
            return Err(inbox);
        }
        if inbox == 0 {
            return Err(INVALID_DATA);
        }
        Ok(ServiceInfo {
            supervisor_pid,
            supervisor: supervisor.into_raw(),
            inbox,
        })
    };
    unsafe { output(out, create) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn service_ready(bootstrap: u64, inbox: u64) -> u64 {
    let send = || {
        let grants = [Grant::queue(borrow(&inbox)?)];
        Message::new(SERVICE_READY, &[], &grants)?.send(borrow(&bootstrap)?)
    };
    send().map_or_else(status, |()| OK)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn service_install(
    manifest: *const c_char,
    manifest_len: usize,
    executable: *const c_char,
    executable_len: usize,
) -> u64 {
    unsafe { service_install_for(manifest, manifest_len, executable, executable_len, 0) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn service_install_for(
    manifest: *const c_char,
    manifest_len: usize,
    executable: *const c_char,
    executable_len: usize,
    user: u64,
) -> u64 {
    let mut data = [0u8; 9 + 8193];
    let prefix = if user == 0 {
        0
    } else {
        data[1..9].copy_from_slice(&user.to_le_bytes());
        9
    };
    let paths = &mut data[prefix..];
    for (pointer, len, offset) in [
        (manifest, manifest_len, 0),
        (executable, executable_len, manifest_len.saturating_add(1)),
    ] {
        if pointer.is_null() || !(1..=4096).contains(&len) {
            return INVALID_ARGUMENT;
        }
        let input = unsafe { from_raw_parts(pointer.cast::<u8>(), len) };
        if input.contains(&0) || from_utf8(input).is_err() {
            return INVALID_ARGUMENT;
        }
        paths[offset..offset + len].copy_from_slice(input);
    }
    request(
        SERVICE_INSTALL,
        &data[..prefix + manifest_len + 1 + executable_len],
    )
    .unwrap_or_else(|error| error)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn service_start(name: *const c_char, length: usize) -> u64 {
    if name.is_null() || !(1..=64).contains(&length) {
        return INVALID_ARGUMENT;
    }
    let name = unsafe { from_raw_parts(name.cast::<u8>(), length) };
    if name.contains(&0) || from_utf8(name).is_err() {
        return INVALID_ARGUMENT;
    }
    request(SERVICE_START, name).unwrap_or_else(|error| error)
}

fn request(kind: u32, data: &[u8]) -> Result<u64, u64> {
    let endpoint = match kind {
        SERVICE_INSTALL => QUEUE_INIT_CONTROL,
        SERVICE_START => QUEUE_INIT_INFORMATION,
        _ => return Err(INVALID_ARGUMENT),
    };
    let target = match open(endpoint, 0, ObjectRights::SUBMIT) {
        Ok(target) => target,
        Err(code)
            if kind == SERVICE_INSTALL
                && data.first() != Some(&0)
                && matches!(
                    SyscallError::decode(code),
                    Some(SyscallError::Common(CommonErr::AccessDenied, _))
                ) =>
        {
            let [] = session::submit(kind, data)?;
            return Ok(OK);
        }
        Err(code) => return Err(code),
    };
    let pid = target.query::<QueueOwner>().map_err(status)?.pid;
    let supervisor = open(OBJECT_PROGRAM, pid, ObjectRights::WAIT)?;
    let mut reply = MessageQueue::create(QueueConfig::new(MIN_QUEUE_SLOTS, 64)).map_err(status)?;
    Message::new(kind, data, &[Grant::queue(reply.handle())])
        .and_then(|message| message.send(&target))
        .map_err(status)?;
    let mut event = 0;
    let result = unsafe {
        service_wait(
            supervisor.as_raw(),
            reply.handle().as_raw(),
            reply.consumed(),
            &raw mut event,
        )
    };
    if result != OK {
        return Err(result);
    }
    if event == SERVICE_SUPERVISOR_EXIT {
        return Err(if kind == SERVICE_START {
            SERVICE_START_FAILED
        } else {
            SERVICE_INSTALL_FAILED
        });
    }
    let message = reply.receive().map_err(status)?.ok_or(INVALID_DATA)?;
    let header = message.descriptor();
    if event != SERVICE_INBOX
        || header.sender != pid
        || header.kind != kind
        || header.flags != 0
        || header.count != 0
    {
        return Err(INVALID_DATA);
    }
    Ok(u64::from_le_bytes(
        message.payload().try_into().map_err(|_| INVALID_DATA)?,
    ))
}

#[unsafe(no_mangle)]
unsafe extern "C" fn service_wait(
    supervisor: u64,
    inbox: u64,
    consumed: u64,
    event: *mut u32,
) -> u64 {
    let wait = || {
        let inbox = borrow(&inbox).map_err(status)?;
        let process = borrow(&supervisor).map_err(status)?;
        let queue = CompletionQueue::new(domain().map_err(status)?, 2, 2).map_err(status)?;
        let exit = queue
            .submit(Operation::process_wait(process))
            .map_err(status)?;
        let message = queue
            .submit(Operation::mq_wait(inbox, consumed))
            .map_err(status)?;
        let mut slot = [IoCompletion::default()];
        while queue.wait(&mut slot, None).map_err(status)? == 0 {}
        let completion = unsafe { Completion::from_raw(slot[0]) }.map_err(status)?;
        match completion.request_id {
            id if id == exit => Ok(SERVICE_SUPERVISOR_EXIT),
            id if id == message => Ok(SERVICE_INBOX),
            _ => Err(INVALID_DATA),
        }
    };
    unsafe { output(event, wait) }
}
