use crate::io::QUEUE;
use core::alloc::Layout;
use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Once;
use user_api::memory::Reservation;
use user_api::user_sys::{sys_memory_commit, sys_memory_decommit, sys_memory_release, sys_random};
use user_api::user_types::status::is_err;
use user_api::{Error, system, thread};
use user_std_abi::{ALREADY_INITIALIZED, INVALID_ARGUMENT, NO_MEMORY, OK};

#[repr(C)]
struct Platform {
    reserve: extern "C" fn(usize, bool) -> *mut u8,
    release: unsafe extern "C" fn(*mut u8) -> bool,
    commit: unsafe extern "C" fn(*mut u8, usize) -> bool,
    decommit: unsafe extern "C" fn(*mut u8, usize) -> bool,
    random: unsafe extern "C" fn(*mut u8, usize) -> bool,
    clock_ms: extern "C" fn() -> i64,
    yield_thread: extern "C" fn(),
}

static PLATFORM: Platform = Platform {
    reserve,
    release,
    commit,
    decommit,
    random,
    clock_ms,
    yield_thread,
};

unsafe extern "C" {
    fn windward_mi_init(platform: *const Platform, page_size: usize);
    fn mi_manage_os_memory(
        base: *mut c_void,
        size: usize,
        committed: bool,
        large: bool,
        zero: bool,
        numa_node: i32,
    ) -> bool;
    fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void;
    fn mi_realloc_aligned(ptr: *mut c_void, new_size: usize, alignment: usize) -> *mut c_void;
    fn mi_free(ptr: *mut c_void);
    fn mi_thread_done();
}

extern "C" fn reserve(bytes: usize, commit: bool) -> *mut u8 {
    Reservation::reserve(bytes, if commit { bytes } else { 0 })
        .map_or(null_mut(), |region| region.into_raw().0 as *mut u8)
}

unsafe extern "C" fn release(base: *mut u8) -> bool {
    !is_err(unsafe { sys_memory_release(base as u64) })
}

unsafe extern "C" fn commit(base: *mut u8, bytes: usize) -> bool {
    !is_err(unsafe { sys_memory_commit(base as u64, bytes as u64) })
}

unsafe extern "C" fn decommit(base: *mut u8, bytes: usize) -> bool {
    !is_err(unsafe { sys_memory_decommit(base as u64, bytes as u64) })
}

unsafe extern "C" fn random(out: *mut u8, bytes: usize) -> bool {
    unsafe { sys_random(out, bytes) == bytes as u64 }
}

extern "C" fn clock_ms() -> i64 {
    system::monotonic().map_or(0, |time| time.as_millis() as i64)
}

extern "C" fn yield_thread() {
    let _ = thread::yield_now();
}

fn ensure_initialized() -> Option<usize> {
    static PAGE_SIZE: Once<usize> = Once::new();
    PAGE_SIZE
        .try_call_once(|| {
            let info = system::info()?;
            let page = info.page_size as usize;
            unsafe { windward_mi_init(&PLATFORM, page) };
            Ok::<_, Error>(page)
        })
        .ok()
        .copied()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn heap_initialize(base: u64, reserve: u64, commit: u64) -> u64 {
    static ATTACHED: AtomicBool = AtomicBool::new(false);
    let Some(page) = ensure_initialized() else {
        return NO_MEMORY;
    };
    if (base == 0) != (reserve == 0)
        || commit > reserve
        || base.checked_add(reserve).is_none()
        || !(base | reserve | commit).is_multiple_of(page as u64)
    {
        return INVALID_ARGUMENT;
    }
    if ATTACHED.swap(true, Ordering::AcqRel) {
        return ALREADY_INITIALIZED;
    }
    if reserve != 0 {
        let region = unsafe { Reservation::from_raw(base as usize, reserve as usize) };
        if unsafe {
            mi_manage_os_memory(
                region.as_ptr().cast(),
                region.size(),
                commit == reserve,
                false,
                false,
                -1,
            )
        } {
            region.into_raw();
        }
    }
    OK
}

fn valid_layout(size: u64, align: u64) -> bool {
    size != 0 && Layout::from_size_align(size as usize, align as usize).is_ok()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn heap_alloc(size: u64, align: u64) -> *mut u8 {
    if !valid_layout(size, align) || ensure_initialized().is_none() {
        return null_mut();
    }
    unsafe { mi_malloc_aligned(size as usize, align as usize).cast() }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn heap_free(ptr: *mut u8) {
    if !ptr.is_null() {
        unsafe { mi_free(ptr.cast()) };
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn heap_realloc(ptr: *mut u8, new_size: u64, align: u64) -> *mut u8 {
    if ptr.is_null() || !valid_layout(new_size, align) {
        return null_mut();
    }
    unsafe { mi_realloc_aligned(ptr.cast(), new_size as usize, align as usize).cast() }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn thread_detach() {
    drop(QUEUE.take());
    unsafe { mi_thread_done() };
}
