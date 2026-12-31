#![cfg_attr(any(leeward, target_os = "leeward"), no_std, no_main)]

use user_rt::{Dispatcher, Startup};
use user_std::object::Endpoint;
use user_std::service::{Result, Service, ServiceEvent};

user_rt::service_entry!(run);

fn run(_: Startup<'_>, service: Service) -> Result<()> {
    let mut dispatcher = Dispatcher::new(2)?;
    Endpoint::Authenticate.publish_inbox(&service.inbox)?;
    dispatcher.on_service(service, |_, dispatcher, event| {
        if matches!(event, ServiceEvent::Shutdown) {
            dispatcher.stop();
        }
        Ok(())
    })?;
    dispatcher.spawn(())?;
    Ok(())
}
