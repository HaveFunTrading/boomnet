#[path = "common/mod.rs"]
mod common;

#[cfg(all(feature = "c-ares", feature = "mio"))]
mod deps {
    pub use crate::common::{TradeEndpointFactory, process_active};
    pub use boomnet::service::dns::CaresDnsResolver;
    pub use boomnet::service::select::mio::MioSelector;
    pub use boomnet::service::{IOServiceEvent, IntoIOService};
    pub use std::time::Duration;
}

#[cfg(all(feature = "c-ares", feature = "mio"))]
use deps::*;

#[cfg(all(feature = "c-ares", feature = "mio"))]
fn main() -> anyhow::Result<()> {
    env_logger::init();

    let mut io_service = MioSelector::new()?
        .into_io_service()
        .with_dns_resolver(CaresDnsResolver::new());

    let ttl = Duration::from_secs(10);
    let factory_btc =
        TradeEndpointFactory::new("wss://stream1.binance.com:443/ws", None, "btcusdt").with_auto_disconnect_ttl(ttl);
    let factory_eth =
        TradeEndpointFactory::new("wss://stream2.binance.com:443/ws", None, "ethusdt").with_auto_disconnect_ttl(ttl);
    let factory_xrp =
        TradeEndpointFactory::new("wss://stream3.binance.com:443/ws", None, "xrpusdt").with_auto_disconnect_ttl(ttl);

    io_service.register(factory_btc)?;
    io_service.register(factory_eth)?;
    io_service.register(factory_xrp)?;

    loop {
        for event in io_service.poll(&mut ())? {
            if let IOServiceEvent::Active(active) = event {
                process_active(active)?;
            }
        }
    }
}

#[cfg(not(all(feature = "c-ares", feature = "mio")))]
fn main() {}
