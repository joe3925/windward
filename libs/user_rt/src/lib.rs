#![no_std]

#[cfg(all(
    feature = "process-heap",
    any(not(target_os = "leeward"), target_env = "std")
))]
extern crate alloc;

#[cfg(all(
    feature = "process-heap",
    any(not(target_os = "leeward"), target_env = "std")
))]
mod dispatcher;
#[cfg(all(
    feature = "process-heap",
    any(not(target_os = "leeward"), target_env = "std")
))]
pub use dispatcher::{Dispatcher, spawn_thread};

#[cfg(all(feature = "exceptions", any(leeward, target_env = "std")))]
mod exception;
#[cfg(all(feature = "exceptions", any(leeward, target_env = "std")))]
pub use exception::dispatch_exception;
#[cfg(all(feature = "exceptions", any(leeward, target_env = "std")))]
pub use user_api::exception_dispatcher;
pub use user_api::process::{ProcessStartup, Startup, exit};
use user_api::thread;
#[cfg(all(feature = "process-heap", any(leeward, target_env = "std")))]
use user_std::detach_thread;
#[cfg(all(
    feature = "process-heap",
    any(not(target_os = "leeward"), target_env = "std")
))]
pub use user_std::heap::ProcessHeap;

#[cfg(all(feature = "process-heap", any(leeward, target_env = "std")))]
#[global_allocator]
static ALLOCATOR: ProcessHeap = ProcessHeap;

pub unsafe fn exit_thread() -> ! {
    unsafe { exit_thread_code(0) }
}

pub unsafe fn exit_thread_code(code: u32) -> ! {
    unsafe {
        #[cfg(all(feature = "process-heap", any(leeward, target_env = "std")))]
        detach_thread();
        thread::exit_code(code)
    }
}

#[cfg(any(not(target_os = "leeward"), target_env = "std"))]
pub unsafe fn start(record: *const ProcessStartup, main: fn(Startup<'_>) -> u32) -> ! {
    let Ok(startup) = (unsafe { Startup::from_raw(record) }) else {
        exit(1);
    };

    #[cfg(all(feature = "process-heap", any(leeward, target_env = "std")))]
    {
        let result = unsafe {
            ProcessHeap::initialize(startup.heap_base, startup.heap_reserve, startup.heap_commit)
        };
        if result.is_err() {
            exit(1);
        }
    }

    let code = main(startup);
    unsafe { exit_thread_code(code) }
}

#[cfg(not(all(feature = "exceptions", any(leeward, target_env = "std"))))]
#[macro_export]
macro_rules! exception_dispatcher {
    (|$id:ident| $body:block) => {};
}

#[cfg(any(not(target_os = "leeward"), target_env = "std"))]
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        $crate::exception_dispatcher!(|id| { unsafe { $crate::dispatch_exception(id) } });
        const _: () = {
            #[cfg(not(target_os = "leeward"))]
            #[used]
            #[unsafe(link_section = ".drectve")]
            static ENTRY: [u8; 14] = *b" /entry:start ";

            #[unsafe(no_mangle)]
            unsafe extern "C" fn start(record: *const $crate::ProcessStartup) -> ! {
                unsafe { $crate::start(record, $main) }
            }
        };
    };
}
