use crate::io::status;
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU64, Ordering};
use user_api::exception::Image;
use user_api::user_types::exception::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_RESUME, ExceptionContext, ExceptionRecord,
};
use user_std_abi::{
    HANDLER_FIRST, HANDLER_LAST, HANDLER_UNHANDLED, INVALID_ARGUMENT, INVALID_DATA, NO_MEMORY, OK,
    OVERFLOW, PENDING,
};

const SLOT_BITS: u32 = 5;
const SLOTS: usize = 1 << SLOT_BITS;
const REFERENCES: u64 = u16::MAX as u64;
const ACTIVE: u64 = 1 << 16;
const BUSY: u64 = 1 << 17;
const ORDER_SHIFT: u32 = 18;
const GENERATION_SHIFT: u32 = 20;

struct Handler {
    invoke: unsafe extern "C" fn(*const ExceptionRecord, *mut ExceptionContext, *mut c_void) -> u32,
    data: *mut c_void,
    _image: Image,
}

struct Slot {
    state: AtomicU64,
    handler: UnsafeCell<MaybeUninit<Handler>>,
}

unsafe impl Sync for Slot {}

impl Slot {
    unsafe fn release(&self, generation: u64) {
        unsafe { (*self.handler.get()).assume_init_drop() };
        self.state
            .store(generation << GENERATION_SHIFT, Ordering::Release);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static HANDLERS: [Slot; SLOTS] = [const {
    Slot {
        state: AtomicU64::new(0),
        handler: UnsafeCell::new(MaybeUninit::uninit()),
    }
}; SLOTS];

#[unsafe(no_mangle)]
unsafe extern "C" fn exception_register(
    order: u32,
    handler: Option<
        unsafe extern "C" fn(*const ExceptionRecord, *mut ExceptionContext, *mut c_void) -> u32,
    >,
    data: *mut c_void,
    registration: *mut u64,
) -> u64 {
    let Some(invoke) = handler else {
        return INVALID_ARGUMENT;
    };
    if registration.is_null()
        || !registration.is_aligned()
        || !matches!(order, HANDLER_LAST | HANDLER_FIRST | HANDLER_UNHANDLED)
    {
        return INVALID_ARGUMENT;
    }
    let image = match Image::acquire(invoke as usize as u64) {
        Ok(image) => image,
        Err(error) => return status(error),
    };
    for (index, slot) in HANDLERS.iter().enumerate() {
        let empty = slot.state.load(Ordering::Acquire);
        if empty & (ACTIVE | BUSY) != 0
            || slot
                .state
                .compare_exchange(empty, empty | BUSY, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            continue;
        }
        let Ok(generation) = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n <= u64::MAX >> GENERATION_SHIFT).then_some(n + 1)
        }) else {
            slot.state.store(empty, Ordering::Release);
            return OVERFLOW;
        };
        unsafe {
            (*slot.handler.get()).write(Handler {
                invoke,
                data,
                _image: image,
            });
            registration.write((generation << SLOT_BITS) | index as u64);
        }
        slot.state.store(
            (generation << GENERATION_SHIFT) | (u64::from(order) << ORDER_SHIFT) | ACTIVE,
            Ordering::Release,
        );
        return OK;
    }
    NO_MEMORY
}

#[unsafe(no_mangle)]
unsafe extern "C" fn exception_unregister(registration: u64) -> u64 {
    let generation = registration >> SLOT_BITS;
    let slot = &HANDLERS[registration as usize & (SLOTS - 1)];
    let mut state = slot.state.load(Ordering::Acquire);
    loop {
        let current = state >> GENERATION_SHIFT;
        if generation == 0 || generation > current {
            return INVALID_ARGUMENT;
        }
        if generation < current || state & ACTIVE == 0 {
            return OK;
        }
        if state & BUSY != 0 {
            return PENDING;
        }
        match slot.state.compare_exchange_weak(
            state,
            state | BUSY,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) if state & REFERENCES != 0 => return PENDING,
            Ok(_) => {
                unsafe { slot.release(generation) };
                return OK;
            }
            Err(actual) => state = actual,
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn exception_invoke(
    unhandled: u32,
    record: *const ExceptionRecord,
    context: *mut ExceptionContext,
    disposition: *mut u32,
) -> u64 {
    if unhandled > 1
        || record.is_null()
        || !record.is_aligned()
        || context.is_null()
        || !context.is_aligned()
        || disposition.is_null()
        || !disposition.is_aligned()
    {
        return INVALID_ARGUMENT;
    }
    unsafe { disposition.write(EXCEPTION_CONTINUE_SEARCH) };
    let mut snapshot = [(false, 0u64); SLOTS];
    let mut count = 0;
    for (index, slot) in HANDLERS.iter().enumerate() {
        let state = slot.state.load(Ordering::Acquire);
        let order = (state >> ORDER_SHIFT) as u32 & 3;
        if state & (ACTIVE | BUSY) != ACTIVE || (order == HANDLER_UNHANDLED) != (unhandled == 1) {
            continue;
        }
        let registration = ((state >> GENERATION_SHIFT) << SLOT_BITS) | index as u64;
        snapshot[count] = (order == HANDLER_FIRST, registration);
        count += 1;
    }
    snapshot[..count].sort_unstable_by_key(|&(first, id)| (!first, if first { !id } else { id }));
    for &(_, registration) in &snapshot[..count] {
        let slot = &HANDLERS[registration as usize & (SLOTS - 1)];
        let generation = registration >> SLOT_BITS;
        let acquired = slot
            .state
            .try_update(Ordering::Acquire, Ordering::Relaxed, |state| {
                (state >> GENERATION_SHIFT == generation
                    && state & (ACTIVE | BUSY) == ACTIVE
                    && state & REFERENCES != REFERENCES)
                    .then(|| state + 1)
            });
        if acquired.is_err() {
            continue;
        }
        let handler = unsafe { (*slot.handler.get()).assume_init_ref() };
        let action = unsafe { (handler.invoke)(record, context, handler.data) };
        let before = slot.state.fetch_sub(1, Ordering::AcqRel);
        if before & (BUSY | REFERENCES) == BUSY | 1 {
            unsafe { slot.release(generation) };
        }
        match action {
            EXCEPTION_CONTINUE_SEARCH => {}
            EXCEPTION_RESUME if unhandled == 0 => {
                unsafe { disposition.write(action) };
                return OK;
            }
            _ => return INVALID_DATA,
        }
    }
    OK
}
