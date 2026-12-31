use crate::Error;
use crate::abi::OBJECT_PROGRAM;
use crate::object::open;
use user_api::Handle;
use user_api::object::ObjectRights;

pub fn open_process(pid: u64) -> Result<Handle, Error> {
    open(
        OBJECT_PROGRAM,
        pid,
        ObjectRights::OBSERVE | ObjectRights::WAIT,
    )
}
