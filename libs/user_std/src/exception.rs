use crate::{Error, abi, imports};
use core::ffi::c_void;
use core::ptr::from_ref;
pub use user_api::exception::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum HandlerOrder {
    First = abi::HANDLER_FIRST,
    Last = abi::HANDLER_LAST,
    Unhandled = abi::HANDLER_UNHANDLED,
}

#[derive(Debug)]
#[must_use]
pub struct Registration(u64);

pub unsafe fn register<T: Sync>(
    order: HandlerOrder,
    handler: unsafe extern "C" fn(
        *const ExceptionRecord,
        *mut ExceptionContext,
        *mut c_void,
    ) -> u32,
    data: &'static T,
) -> Result<Registration, Error> {
    let mut id = 0;
    let status = unsafe {
        imports::exception_register(
            order as u32,
            Some(handler),
            from_ref(data).cast_mut().cast(),
            &raw mut id,
        )
    };
    Error::check(status, 0)?;
    if id == 0 {
        return Err(Error::InvalidData);
    }
    Ok(Registration(id))
}

impl Registration {
    pub const fn id(&self) -> u64 {
        self.0
    }

    pub fn unregister(&mut self) -> Result<bool, Error> {
        if self.0 == 0 {
            return Ok(true);
        }
        let status = unsafe { imports::exception_unregister(self.0) };
        if status == abi::PENDING {
            return Ok(false);
        }
        Error::check(status, 0)?;
        self.0 = 0;
        Ok(true)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.unregister();
    }
}
