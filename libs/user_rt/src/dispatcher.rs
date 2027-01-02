use crate::exit_thread_code;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::time::Duration;
use user_api::io::{Completion, IoDomain, Operation};
use user_api::message::MessageQueue;
use user_api::system::monotonic;
use user_api::thread;
use user_api::{Error, Handle};
use user_std::io::Events;
use user_std::ipc::Packet;
use user_std::log;
use user_std::service::{Result, Service, ServiceEvent};

const SUPERVISOR: u64 = u64::MAX;
const INBOX: u64 = SUPERVISOR - 1;

type Callback<S, T> = dyn FnMut(&mut S, &mut Dispatcher<S>, T) -> Result<()> + Send;
type QueueCallback<S> =
    dyn FnMut(&mut S, &mut Dispatcher<S>, &mut MessageQueue) -> Result<()> + Send;
type Maintenance<S> = dyn FnMut(&mut S, &mut Dispatcher<S>) -> Result<Option<Duration>> + Send;

enum Registration<S> {
    Queue(MessageQueue, Box<QueueCallback<S>>),
    Source(Box<Callback<S, u64>>),
    Process(Box<Callback<S, Completion>>),
    Io(Box<Callback<S, core::result::Result<Completion, Error>>>),
}

pub struct Dispatcher<S> {
    events: Events,
    registrations: BTreeMap<u64, Registration<S>>,
    service: Option<Service>,
    notify: Option<Box<Callback<S, ServiceEvent>>>,
    maintain: Option<Box<Maintenance<S>>>,
    active_queue: Option<u64>,
    stopped: bool,
}

pub fn spawn_thread<F: FnOnce() -> Result<()> + Send + 'static>(entry: F) -> Result<Handle> {
    unsafe extern "C" fn worker<F: FnOnce() -> Result<()> + Send + 'static>(context: usize) -> ! {
        let work = unsafe { Box::from_raw(context as *mut F) };
        let code = match work() {
            Ok(()) => 0,
            Err(error) => {
                log!("worker failed: {error}");
                1
            }
        };
        unsafe { exit_thread_code(code) }
    }

    let work = Box::into_raw(Box::new(entry));
    match unsafe { thread::create(worker::<F>, work as usize, 0, 0) } {
        Ok(handle) => Ok(handle),
        Err(error) => {
            drop(unsafe { Box::from_raw(work) });
            Err(error.into())
        }
    }
}

impl<S: Send + 'static> Dispatcher<S> {
    pub fn new(capacity: usize) -> Result<Self> {
        let domain = IoDomain::new(0)?;
        Self::with_domain(&domain, capacity)
    }

    pub fn with_domain(domain: &IoDomain, capacity: usize) -> Result<Self> {
        Ok(Self {
            events: Events::new(domain, capacity)?,
            registrations: BTreeMap::new(),
            service: None,
            notify: None,
            maintain: None,
            active_queue: None,
            stopped: false,
        })
    }

    pub fn on_queue(
        &mut self,
        key: u64,
        queue: MessageQueue,
        callback: impl FnMut(&mut S, &mut Self, &mut MessageQueue) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.check_key(key)?;
        self.events.queue(key, &queue)?;
        self.registrations
            .insert(key, Registration::Queue(queue, Box::new(callback)));
        Ok(())
    }

    pub fn on_ready<T: AsRef<MessageQueue> + Send + 'static>(
        &mut self,
        key: u64,
        mut source: T,
        mut callback: impl FnMut(&mut S, &mut Self, &mut T) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.check_key(key)?;
        self.events.queue(key, source.as_ref())?;
        self.registrations.insert(
            key,
            Registration::Source(Box::new(move |state, dispatcher, key| {
                callback(state, dispatcher, &mut source)?;
                if dispatcher.active_queue == Some(key) && !dispatcher.stopped {
                    dispatcher.events.queue(key, source.as_ref())?;
                }
                Ok(())
            })),
        );
        Ok(())
    }

    pub fn on_message(
        &mut self,
        key: u64,
        queue: MessageQueue,
        mut callback: impl FnMut(&mut S, &mut Self, Packet) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.on_queue(key, queue, move |state, dispatcher, queue| {
            if let Some(packet) = Packet::receive(queue)? {
                callback(state, dispatcher, packet)?;
            }
            Ok(())
        })
    }

    pub fn on_process(
        &mut self,
        key: u64,
        process: &Handle,
        callback: impl FnMut(&mut S, &mut Self, Completion) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.check_key(key)?;
        self.events.process(key, process)?;
        self.registrations
            .insert(key, Registration::Process(Box::new(callback)));
        Ok(())
    }

    pub fn on_io(
        &mut self,
        key: u64,
        domain: &IoDomain,
        op: Operation<'_>,
        callback: impl FnMut(&mut S, &mut Self, core::result::Result<Completion, Error>) -> Result<()>
        + Send
        + 'static,
    ) -> Result<()> {
        self.check_key(key)?;
        self.events.submit(key, domain, op)?;
        self.registrations
            .insert(key, Registration::Io(Box::new(callback)));
        Ok(())
    }

    fn check_key(&self, key: u64) -> Result<()> {
        if key >= INBOX || self.active_queue == Some(key) || self.registrations.contains_key(&key) {
            return Err("duplicate or reserved dispatcher key".into());
        }
        Ok(())
    }

    pub fn on_service(
        &mut self,
        service: Service,
        callback: impl FnMut(&mut S, &mut Self, ServiceEvent) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        if self.service.is_some() {
            return Err("supervisor inbox already registered".into());
        }
        self.events.process(SUPERVISOR, &service.supervisor)?;
        if let Err(error) = self.events.queue(INBOX, &service.inbox) {
            self.events.cancel(SUPERVISOR)?;
            return Err(error.into());
        }
        self.service = Some(service);
        self.notify = Some(Box::new(callback));
        Ok(())
    }

    pub fn before_wait(
        &mut self,
        callback: impl FnMut(&mut S, &mut Self) -> Result<Option<Duration>> + Send + 'static,
    ) {
        self.maintain = Some(Box::new(callback));
    }

    pub fn service(&self) -> Result<&Service> {
        self.service
            .as_ref()
            .ok_or_else(|| "no service registered".into())
    }

    pub fn queue(&self, key: u64) -> Result<&MessageQueue> {
        match self.registrations.get(&key) {
            Some(Registration::Queue(queue, _)) => Ok(queue),
            _ => Err("queue is not registered or is in its callback".into()),
        }
    }

    pub fn cancel(&mut self, key: u64) -> Result<()> {
        if key >= INBOX {
            return Err("reserved dispatcher key".into());
        }
        if self.active_queue == Some(key) {
            self.active_queue = None;
        } else {
            self.events.cancel(key)?;
            self.registrations.remove(&key);
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stopped = true;
    }

    pub fn spawn(mut self, mut state: S) -> Result<Handle> {
        spawn_thread(move || self.run(&mut state))
    }

    fn run(&mut self, state: &mut S) -> Result<()> {
        while !self.stopped {
            let deadline = if let Some(mut maintain) = self.maintain.take() {
                let deadline = maintain(state, self)?;
                self.maintain.get_or_insert(maintain);
                deadline
            } else {
                None
            };
            if self.stopped {
                break;
            }
            let timeout = match deadline {
                Some(at) => Some(at.saturating_sub(monotonic()?)),
                None => None,
            };
            let Some((key, result)) = self.events.next_result(timeout)? else {
                continue;
            };
            if matches!(key, INBOX | SUPERVISOR) {
                result?;
                let service = self.service.as_mut().ok_or("missing service")?;
                let event = if key == SUPERVISOR {
                    Some(ServiceEvent::Shutdown)
                } else {
                    let event = service.try_event()?;
                    self.events.queue(INBOX, &service.inbox)?;
                    event
                };
                if let Some(event) = event {
                    let mut notify = self.notify.take().ok_or("missing service handler")?;
                    notify(state, self, event)?;
                    self.notify = Some(notify);
                }
                continue;
            }
            match self
                .registrations
                .remove(&key)
                .ok_or("unregistered completion")?
            {
                Registration::Io(mut callback) => callback(state, self, result)?,
                Registration::Process(mut callback) => callback(state, self, result?)?,
                Registration::Source(mut callback) => {
                    result?;
                    self.active_queue = Some(key);
                    callback(state, self, key)?;
                    if self.active_queue.take().is_some() && !self.stopped {
                        self.registrations
                            .insert(key, Registration::Source(callback));
                    }
                }
                Registration::Queue(mut queue, mut callback) => {
                    result?;
                    self.active_queue = Some(key);
                    callback(state, self, &mut queue)?;
                    if self.active_queue.take().is_some() && !self.stopped {
                        self.events.queue(key, &queue)?;
                        self.registrations
                            .insert(key, Registration::Queue(queue, callback));
                    }
                }
            }
        }
        Ok(())
    }
}

#[macro_export]
macro_rules! service_entry {
    ($run:path) => {
        $crate::program_entry!(
            |startup| user_std::service::Service::start(startup, $run),
            $crate::exit(1)
        );
    };
}

#[macro_export]
macro_rules! program_entry {
    ($run:expr) => {
        $crate::program_entry!($run, 1);
    };
    ($run:expr, $failure:expr) => {
        #[cfg(any(leeward, target_os = "leeward"))]
        $crate::entry!(main);

        #[cfg(any(leeward, target_os = "leeward"))]
        fn main(startup: $crate::Startup<'_>) -> u32 {
            match ($run)(startup) {
                Ok(()) => 0,
                Err(error) => {
                    user_std::log!("{} failed: {}", env!("CARGO_PKG_NAME"), error);
                    $failure
                }
            }
        }

        #[cfg(any(leeward, target_os = "leeward"))]
        #[panic_handler]
        fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
            user_std::log!("{} panicked: {}", env!("CARGO_PKG_NAME"), info);
            $crate::exit(1)
        }

        #[cfg(not(any(leeward, target_os = "leeward")))]
        fn main() -> std::process::ExitCode {
            let _: fn($crate::Startup<'_>) -> user_std::service::Result<()> = $run;
            eprintln!("{} requires Windward", env!("CARGO_PKG_NAME"));
            std::process::ExitCode::FAILURE
        }
    };
}
