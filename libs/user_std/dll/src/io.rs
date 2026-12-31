use core::cell::RefCell;
use spin::Once;
use user_api::Error;
use user_api::io::{BlockingQueue, Completion, IoDomain, Operation};
use user_api::user_types::status::{CommonErr, IO_STATUS_INVALID_HANDLE, SyscallError};
use user_std_abi::{BUFFER_TOO_SMALL, INVALID_ARGUMENT, INVALID_DATA, NO_MEMORY, OVERFLOW};

static DOMAIN: Once<IoDomain> = Once::new();

#[thread_local]
pub(super) static QUEUE: RefCell<Option<BlockingQueue>> = RefCell::new(None);

pub(super) fn domain() -> Result<&'static IoDomain, Error> {
    DOMAIN.try_call_once(|| IoDomain::new(0))
}

pub(super) fn execute(operation: Operation<'_>) -> Result<Completion, Error> {
    let mut slot = QUEUE
        .try_borrow_mut()
        .map_err(|_| Error::Syscall(SyscallError::Common(CommonErr::Unavailable, 0)))?;
    let queue = match slot.as_mut() {
        Some(queue) => queue,
        None => slot.insert(BlockingQueue::new(domain()?)?),
    };
    queue.execute(operation)
}

pub(super) fn status(error: Error) -> u64 {
    match error {
        Error::Syscall(error) => error.encode(),
        Error::UnknownSyscall(raw) => raw,
        Error::Io { status, .. } => status,
        Error::InvalidArgument => INVALID_ARGUMENT,
        Error::InvalidData => INVALID_DATA,
        Error::Overflow => OVERFLOW,
        Error::Allocation => NO_MEMORY,
        Error::BufferTooSmall(_) => BUFFER_TOO_SMALL,
        Error::Closed => IO_STATUS_INVALID_HANDLE,
    }
}
