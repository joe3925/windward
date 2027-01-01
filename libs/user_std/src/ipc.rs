use alloc::vec::Vec;
pub use user_api::message::{Grant, Message, MessageQueue, NO_OVERFLOW, QueueConfig};
pub use user_api::user_types::status::{IO_STATUS_QUEUE_FULL, MsgErr, SyscallError};
use user_api::{Error, Handle};

pub fn words<const N: usize>(bytes: &[u8]) -> Option<[u64; N]> {
    let (words, tail) = bytes.as_chunks::<8>();
    let words: &[[u8; 8]; N] = words.try_into().ok()?;
    tail.is_empty().then(|| words.map(u64::from_le_bytes))
}

pub struct Packet {
    pub kind: u32,
    pub sender: u64,
    pub data: Vec<u8>,
    pub attachment: Option<Handle>,
}

impl Packet {
    pub fn receive(queue: &mut MessageQueue) -> Result<Option<Self>, Error> {
        let Some(desc) = queue.peek()? else {
            return Ok(None);
        };
        if desc.flags != 0 || desc.count > 1 || desc.sender == 0 {
            queue.discard()?;
            return Ok(None);
        }
        match queue.receive() {
            Ok(Some(mut message)) => {
                let packet = Self {
                    kind: desc.kind,
                    sender: desc.sender,
                    data: message.payload().to_vec(),
                    attachment: message.attachments[0].take(),
                };
                message.finish(false)?;
                return Ok(Some(packet));
            }
            Ok(None) => return Ok(None),
            Err(Error::Syscall(SyscallError::Message(MsgErr::NoMessageInQueue, _))) => {}
            Err(error) => return Err(error),
        }
        queue.discard()?;
        Ok(None)
    }
}
