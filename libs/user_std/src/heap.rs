use crate::Error;
use crate::imports::{heap_alloc, heap_free, heap_initialize, heap_realloc};
use core::alloc::{GlobalAlloc, Layout};

pub struct ProcessHeap;

impl ProcessHeap {
    pub unsafe fn initialize(base: u64, reserve: u64, commit: u64) -> Result<(), Error> {
        let status = unsafe { heap_initialize(base, reserve, commit) };
        Error::check(status, 0)
    }
}

unsafe impl GlobalAlloc for ProcessHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { heap_alloc(layout.size() as u64, layout.align() as u64) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
        unsafe { heap_free(ptr) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { heap_realloc(ptr, new_size as u64, layout.align() as u64) }
    }
}
