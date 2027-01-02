use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::fmt::{self, Write};
use core::time::Duration;
use user_api::io::{Completion, CompletionQueue, IoCompletion, IoDomain, Operation, RequestId};
use user_api::message::MessageQueue;
use user_api::system;
use user_api::{Error, Handle};

pub struct Events {
    port: CompletionQueue,
    pending: Vec<(u64, RequestId)>,
    buffered: VecDeque<IoCompletion>,
}

impl Events {
    pub fn new(domain: &IoDomain, capacity: usize) -> Result<Self, Error> {
        Ok(Self {
            port: CompletionQueue::new(domain, capacity, capacity)?,
            pending: Vec::with_capacity(capacity),
            buffered: VecDeque::new(),
        })
    }

    pub fn queue(&mut self, key: u64, queue: &MessageQueue) -> Result<(), Error> {
        self.watch(key, Operation::mq_wait(queue.handle(), queue.consumed()))
    }

    pub fn process(&mut self, key: u64, process: &Handle) -> Result<(), Error> {
        self.watch(key, Operation::process_wait(process))
    }

    fn watch(&mut self, key: u64, op: Operation<'_>) -> Result<(), Error> {
        if self.pending.iter().any(|&(token, _)| token == key) {
            return Err(Error::InvalidArgument);
        }
        let id = self.port.submit(op.with_token(key))?;
        self.pending.push((key, id));
        Ok(())
    }

    pub fn submit(&mut self, key: u64, domain: &IoDomain, op: Operation<'_>) -> Result<(), Error> {
        if self.pending.iter().any(|&(token, _)| token == key) {
            return Err(Error::InvalidArgument);
        }
        let id = domain.submit(&self.port, op.with_token(key))?;
        self.pending.push((key, id));
        Ok(())
    }

    pub fn next(&mut self, timeout: Option<Duration>) -> Result<Option<u64>, Error> {
        Ok(self.completion(timeout)?.map(|event| event.token))
    }

    pub fn completion(&mut self, timeout: Option<Duration>) -> Result<Option<Completion>, Error> {
        self.next_result(timeout)?
            .map(|(_, completion)| completion)
            .transpose()
    }

    pub fn next_result(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<(u64, Result<Completion, Error>)>, Error> {
        let raw = if let Some(event) = self.buffered.pop_front() {
            event
        } else {
            let mut slot = [IoCompletion::default()];
            if self.port.wait(&mut slot, timeout)? == 0 {
                return Ok(None);
            }
            slot[0]
        };
        let index = self
            .pending
            .iter()
            .position(|&pair| pair == (raw.token, raw.request_id))
            .ok_or(Error::InvalidData)?;
        self.pending.swap_remove(index);
        Ok(Some((raw.token, unsafe { Completion::from_raw(raw) })))
    }

    pub fn cancel(&mut self, key: u64) -> Result<(), Error> {
        let Some(index) = self.pending.iter().position(|&(token, _)| token == key) else {
            return Ok(());
        };
        let (_, id) = self.pending[index];
        if let Some(position) = self
            .buffered
            .iter()
            .position(|event| event.request_id == id && event.token == key)
        {
            self.buffered.remove(position);
        } else {
            let _ = self.port.cancel(id);
            let mut slot = [IoCompletion::default()];
            loop {
                if self.port.wait(&mut slot, None)? == 0 {
                    continue;
                }
                let [event] = slot;
                if event.request_id == id && event.token == key {
                    break;
                }
                self.buffered.push_back(event);
            }
        }
        self.pending.swap_remove(index);
        Ok(())
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        while let Some(&(key, _)) = self.pending.last() {
            if self.cancel(key).is_err() {
                break;
            }
        }
    }
}

pub struct Console;

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        system::print(text).map_err(|_| fmt::Error)
    }
}
