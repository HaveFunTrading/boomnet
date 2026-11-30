use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use boomnet::service::endpoint::{AutoDisconnect, EndpointFactory};
use boomnet::service::select::mio::MioSelector;
use boomnet::service::{IOServiceEvent, IntoIOService};
use boomnet::stream::mio::{IntoMioStream, MioStream};
use boomnet::stream::tls::TlsStream;
use boomnet::stream::{ConnectionInfo, ConnectionInfoProvider};
use boomnet::ws::{IntoTlsWebsocket, Websocket, WebsocketFrame};
use log::info;
use url::Url;

enum MarketDataEndpointFactory {
    Trade(TradeEndpointFactory),
    Ticker(TickerEndpointFactory),
}

impl ConnectionInfoProvider for MarketDataEndpointFactory {
    fn connection_info(&self) -> &ConnectionInfo {
        match self {
            MarketDataEndpointFactory::Ticker(ticker) => ticker.connection_info(),
            MarketDataEndpointFactory::Trade(trade) => trade.connection_info(),
        }
    }
}

impl EndpointFactory for MarketDataEndpointFactory {
    type Context = ();
    type Endpoint = Websocket<TlsStream<MioStream>>;

    // forward address selection too, otherwise the variants get the default (first address)
    fn select_address(&mut self, addrs: &[SocketAddr], ctx: &mut Self::Context) -> Option<SocketAddr> {
        match self {
            MarketDataEndpointFactory::Ticker(ticker) => ticker.select_address(addrs, ctx),
            MarketDataEndpointFactory::Trade(trade) => trade.select_address(addrs, ctx),
        }
    }

    fn create_endpoint(&mut self, addr: SocketAddr, ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {
        match self {
            MarketDataEndpointFactory::Ticker(ticker) => ticker.create_endpoint(addr, ctx),
            MarketDataEndpointFactory::Trade(trade) => trade.create_endpoint(addr, ctx),
        }
    }

    // forward the automatic disconnection policy as well, otherwise the variants get the defaults
    fn auto_disconnect_ttl(&mut self, ctx: &mut Self::Context) -> Option<Duration> {
        match self {
            MarketDataEndpointFactory::Ticker(ticker) => ticker.auto_disconnect_ttl(ctx),
            MarketDataEndpointFactory::Trade(trade) => trade.auto_disconnect_ttl(ctx),
        }
    }

    fn auto_disconnect(&mut self, endpoint: &mut Self::Endpoint, ctx: &mut Self::Context) -> AutoDisconnect {
        match self {
            MarketDataEndpointFactory::Ticker(ticker) => ticker.auto_disconnect(endpoint, ctx),
            MarketDataEndpointFactory::Trade(trade) => trade.auto_disconnect(endpoint, ctx),
        }
    }
}

struct TradeEndpointFactory {
    connection_info: ConnectionInfo,
    instrument: &'static str,
}

impl TradeEndpointFactory {
    pub fn new(url: &'static str, instrument: &'static str) -> TradeEndpointFactory {
        let connection_info = Url::parse(url).try_into().unwrap();
        Self {
            connection_info,
            instrument,
        }
    }
}

impl ConnectionInfoProvider for TradeEndpointFactory {
    fn connection_info(&self) -> &ConnectionInfo {
        &self.connection_info
    }
}

impl EndpointFactory for TradeEndpointFactory {
    type Context = ();
    type Endpoint = Websocket<TlsStream<MioStream>>;

    fn create_endpoint(&mut self, addr: SocketAddr, _ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {
        let mut ws = self
            .connection_info
            .clone()
            .into_tcp_stream_with_addr(addr)?
            .into_mio_stream()
            .into_tls_websocket("/ws")?;

        ws.send_text(
            true,
            Some(format!(r#"{{"method":"SUBSCRIBE","params":["{}@trade"],"id":1}}"#, self.instrument).as_bytes()),
        )?;

        Ok(Some(ws))
    }
}

struct TickerEndpointFactory {
    connection_info: ConnectionInfo,
    instrument: &'static str,
}

impl TickerEndpointFactory {
    pub fn new(url: &'static str, instrument: &'static str) -> TickerEndpointFactory {
        let connection_info = Url::parse(url).try_into().unwrap();
        Self {
            connection_info,
            instrument,
        }
    }
}

impl ConnectionInfoProvider for TickerEndpointFactory {
    fn connection_info(&self) -> &ConnectionInfo {
        &self.connection_info
    }
}

impl EndpointFactory for TickerEndpointFactory {
    type Context = ();
    type Endpoint = Websocket<TlsStream<MioStream>>;

    fn create_endpoint(&mut self, addr: SocketAddr, _ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {
        let mut ws = self
            .connection_info
            .clone()
            .into_tcp_stream_with_addr(addr)?
            .into_mio_stream()
            .into_tls_websocket("/ws")?;

        ws.send_text(
            true,
            Some(format!(r#"{{"method":"SUBSCRIBE","params":["{}@ticker"],"id":1}}"#, self.instrument).as_bytes()),
        )?;

        Ok(Some(ws))
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::init();

    let mut io_service = MioSelector::new()?.into_io_service();

    let ticker =
        MarketDataEndpointFactory::Ticker(TickerEndpointFactory::new("wss://stream.binance.com:443/ws", "btcusdt"));
    let trade =
        MarketDataEndpointFactory::Trade(TradeEndpointFactory::new("wss://stream.binance.com:443/ws", "ethusdt"));

    let ticker_handle = io_service.register(ticker)?;
    let trade_handle = io_service.register(trade)?;

    loop {
        for event in io_service.poll(&mut ())? {
            if let IOServiceEvent::Active(active) = event {
                let label = match active.handle() {
                    handle if handle == trade_handle => "TRADE",
                    handle if handle == ticker_handle => "TICKER",
                    _ => unreachable!("unknown endpoint handle"),
                };
                let Some(batch) = active.try_with(|ws| {
                    ws.read_batch()
                        .map(|batch| batch.into_iter().map(|frame| frame.map_err(io::Error::from)))
                        .map_err(io::Error::from)
                }) else {
                    continue;
                };
                for frame in batch {
                    if let WebsocketFrame::Text(fin, data) = frame {
                        info!("[{label}] ({fin}) {}", String::from_utf8_lossy(data));
                    }
                }
            }
        }
    }
}
