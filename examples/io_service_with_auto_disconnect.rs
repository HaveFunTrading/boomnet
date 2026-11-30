use crate::common::{TradeEndpointFactory, process_active};
use boomnet::service::dns::AsyncDnsResolver;
use boomnet::service::select::mio::MioSelector;
use boomnet::service::{IOServiceEvent, IntoIOService};
use std::time::Duration;

#[path = "common/mod.rs"]
mod common;

fn main() -> anyhow::Result<()> {
    env_logger::init();

    let mut io_service = MioSelector::new()?
        .into_io_service()
        .with_dns_resolver(AsyncDnsResolver::new()?);

    // Each factory gives its endpoints a TTL; when it elapses the default `auto_disconnect`
    // disconnects and the service recreates the endpoint.
    let ttl = Duration::from_secs(10);
    let factory_btc_0 =
        TradeEndpointFactory::new("wss://stream1.binance.com:443/ws", None, "btcusdt").with_auto_disconnect_ttl(ttl);
    let factory_btc_1 =
        TradeEndpointFactory::new("wss://stream1.binance.com:443/ws", None, "btcusdt").with_auto_disconnect_ttl(ttl);
    let factory_btc_2 =
        TradeEndpointFactory::new("wss://stream1.binance.com:443/ws", None, "btcusdt").with_auto_disconnect_ttl(ttl);

    io_service.register(factory_btc_0)?;
    io_service.register(factory_btc_1)?;
    io_service.register(factory_btc_2)?;

    loop {
        for event in io_service.poll(&mut ())? {
            if let IOServiceEvent::Active(active) = event {
                process_active(active)?;
            }
        }
    }
}
