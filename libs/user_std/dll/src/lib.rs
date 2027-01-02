#![cfg_attr(any(leeward, target_os = "leeward"), no_std)]
#![cfg_attr(any(leeward, target_os = "leeward"), feature(thread_local))]

#[cfg(any(leeward, target_os = "leeward"))]
#[cfg(any(leeward, target_os = "leeward"))]
mod exception;
#[cfg(any(leeward, target_os = "leeward"))]
mod file;
mod filesystem;
#[cfg(any(leeward, target_os = "leeward"))]
mod heap;
#[cfg(any(leeward, target_os = "leeward"))]
mod io;
#[cfg(any(leeward, target_os = "leeward"))]
mod object;
#[cfg(any(leeward, target_os = "leeward"))]
mod service;
#[cfg(any(leeward, target_os = "leeward"))]
mod session;

#[cfg(any(leeward, target_os = "leeward"))]
use core::{hint::spin_loop, panic::PanicInfo};
#[cfg(any(leeward, target_os = "leeward"))]
use user_api::user_sys::sys_process_exit;
#[cfg(any(leeward, target_os = "leeward"))]
use user_std_abi::{INVALID_ARGUMENT, OK};

#[cfg(any(leeward, target_os = "leeward"))]
unsafe fn output<T>(out: *mut T, operation: impl FnOnce() -> Result<T, u64>) -> u64 {
    if out.is_null() || !out.is_aligned() {
        return INVALID_ARGUMENT;
    }
    match operation() {
        Ok(value) => {
            unsafe { out.write(value) };
            OK
        }
        Err(error) => error,
    }
}

#[cfg(any(leeward, target_os = "leeward"))]
#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    unsafe { sys_process_exit(u32::MAX) };
    loop {
        spin_loop();
    }
}
