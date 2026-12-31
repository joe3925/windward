use core::iter::once;
use core::str::from_utf8;
use user_api::exception::{self, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_RESUME};
use user_api::{process, system};
use user_std::abi::OK;
use user_std::imports::exception_invoke;

pub unsafe fn dispatch_exception(id: u64) -> ! {
    let mut code = u32::MAX;
    if let Ok(frame) = exception::read(id) {
        code = frame.record.code;
        let mut context = frame.context;
        let mut action = EXCEPTION_CONTINUE_SEARCH;
        let result = unsafe { exception_invoke(0, &frame.record, &mut context, &mut action) };
        if result == OK && action == EXCEPTION_RESUME && frame.record.is_continuable() {
            let _ = unsafe { exception::continue_execution(id, &context) };
        }
        context = frame.context;
        unsafe { exception_invoke(1, &frame.record, &mut context, &mut action) };

        let mut addresses = [0; 16];
        let trace = unsafe { exception::backtrace(&frame.context, frame.stack, &mut addresses) };
        let prefix = b"Unhandled exception";
        let mut message = [0; 384];
        message[..prefix.len()].copy_from_slice(prefix);
        let mut offset = prefix.len();
        for value in once(u64::from(code)).chain(addresses[..trace.count].iter().copied()) {
            message[offset..offset + 3].copy_from_slice(b" 0x");
            offset += 3;
            for shift in (0..16).rev() {
                message[offset] = b"0123456789abcdef"[((value >> (shift * 4)) & 15) as usize];
                offset += 1;
            }
        }
        if trace.status.is_err() {
            message[offset..offset + 4].copy_from_slice(b" ...");
            offset += 4;
        }
        message[offset] = b'\n';
        if let Ok(text) = from_utf8(&message[..=offset]) {
            let _ = system::print(text);
        }
    }
    let _ = unsafe { exception::unhandled(id) };
    process::exit(code)
}
