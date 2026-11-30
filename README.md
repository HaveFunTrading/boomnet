<h1 align="left"><img width="500" src="https://raw.githubusercontent.com/havefuntrading/boomnet/564a67d22e841eed48aa8a1db9cf7c7847ec281d/docs/thumbnail.png"/></h1>

[![Build Status]][actions] [![Latest Version]][crates.io] [![Docs Badge]][docs] [![License Badge]][license]

[Build Status]: https://img.shields.io/endpoint.svg?url=https%3A%2F%2Factions-badge.atrox.dev%2Fhavefuntrading%2Fboomnet%2Fbadge%3Fref%3Dmain&style=flat&label=build&logo=none
[actions]: https://actions-badge.atrox.dev/havefuntrading/boomnet/goto?ref=main
[Latest Version]: https://img.shields.io/crates/v/boomnet.svg
[crates.io]: https://crates.io/crates/boomnet
[Docs Badge]: https://docs.rs/boomnet/badge.svg
[docs]: https://docs.rs/boomnet
[License Badge]: https://img.shields.io/badge/License-MIT-blue.svg
[license]: LICENSE

## Overview
BoomNet is a high-performance framework targeting development of low-latency network applications,
particularly focusing on TCP stream-oriented clients that utilise various protocols.

## Installation
Simply declare dependency on `boomnet` in your `Cargo.toml` and select desired [features](#features).
```toml
[dependencies]
boomnet = { version = "0.0.89", features = ["rustls-webpki", "ws", "mio"]}
```

## Design Principles

The framework is structured into multiple layers, with each subsequent layer building upon its predecessor,
enhancing functionality and abstraction.

### Stream
The first layer defines `stream` as abstraction over TCP connection, adhering to the following characteristics.

* Must implement `Read` and `Write` traits for I/O operations.
* Operates in a non-blocking manner.
* Integrates with TLS using `rustls` or `openssl`.
* Supports recording and replay of network byte streams.
* Allows binding to specific network interface.
* Facilitates implementation of TCP oriented client protocols such as WebSocket, HTTP, and FIX.

Streams are designed to be fully generic, avoiding dynamic dispatch, and can be composed in flexible way.

```rust
let stream: RecordedStream<TlsStream<TcpStream>> = TcpStream::try_from((host, port))?
    .into_tls_stream()?
    .into_default_recorded_stream();
```

Different protocols can then be applied on top of a stream in order to create a client.
```rust
let ws: Websocket<RecordedStream<TlsStream<TcpStream>>> = stream.into_websocket("/ws");
```

`into_tls_stream()` uses a process-wide default TLS context. For any other configuration, build a `TlsConnector` once
and pass it to every connection. Building a context is expensive: with OpenSSL it creates an `SSL_CTX`, which costs
hundreds of allocations and tens of microseconds. Each connection then only creates its own session.

```rust
// once, for example when creating an endpoint factory
let tls = TlsConnector::new(|cfg| {
    cfg.with_no_cert_verification();
    cfg.with_retained_buffers();
})?;

// per connection
let stream = TcpStream::try_from((host, port))?.into_tls_stream_with(&tls)?;
```

### Selector
`Selector` provides abstraction over OS specific mechanisms (like `epoll`) for efficiently monitoring socket readiness events.
Though primarily utilised internally, selectors are crucial for the `IOService` functionality, currently offering both
`mio` and `direct` (no-op) implementations.

```rust
let mut io_service = MioSelector::new()?.into_io_service();
```

### Service
The last layer manages lifecycle of endpoints and provides auxiliary services (such as asynchronous DNS resolution and
auto disconnect) through the `IOService`.

`EndpointFactory` holds connection configuration and lifecycle policy. `IOService` retains each registered
factory across reconnects and exposes its live endpoint through `ActiveEndpoint` for application I/O.
Each registration occupies one table slot containing its factory and either pending DNS state or an active endpoint.
A queue of handles schedules pending work. Selectors access active endpoints through `ActiveEndpointLookup`, without
knowing about factories or DNS queries. The service assigns a fresh selector token to each connection so late
notifications from an old connection cannot affect its replacement.

## Protocols
The aim is to support a variety of protocols, including WebSocket, HTTP, and FIX.

### Websocket
The websocket client protocol complies with the [RFC 6455](https://datatracker.ietf.org/doc/html/rfc6455) specification,
offering the following features.

* Compatibility with any stream.
* TCP batch-aware frame processing.
* Not blocking on partial frame(s).
* No memory allocations (except to initialise buffers)
* Designed for zero-copy read and write.
* Optional masking of outbound frames.
* Standalone usage or in conjunction with `IOService`.

### Http
Provides http 1.1 client that is compatible with any non-blocking stream and does perform memory allocations. 

## Example Usage

The repository contains comprehensive list of [examples](https://github.com/HaveFunTrading/boomnet/tree/main/examples).

The following example illustrates how to use multiple websocket connections with `IOService` in order to consume messages from the Binance cryptocurrency
exchange. First, we define an `EndpointFactory` that creates a WebSocket over TLS.

```rust

struct TradeEndpointFactory {
    connection_info: ConnectionInfo,
    ws_endpoint: String,
    instrument: &'static str,
}

impl TradeEndpointFactory {
    pub fn new(url: &'static str, instrument: &'static str) -> TradeEndpointFactory {
        let (connection_info, ws_endpoint, _) = boomnet::ws::util::parse_url(url).unwrap();
        Self { connection_info, ws_endpoint, instrument, }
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

    // called by the IO service whenever a connection has to be established for this endpoint
    fn create_endpoint(&mut self, addr: SocketAddr, _ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {

        let mut ws = TcpStream::try_from((&self.connection_info, addr))?
            .into_mio_stream()
            .into_tls_websocket(&self.ws_endpoint)?;

        // send subscription message
        ws.send_text(
            true,
            Some(format!(r#"{{"method":"SUBSCRIBE","params":["{}@trade"],"id":1}}"#, self.instrument).as_bytes()),
        )?;

        Ok(Some(ws))
    }
}
```

After defining the factory, it is registered with the `IOService` and polled within an event loop. The service handles
connection lifecycle and exposes every active endpoint through an `ActiveEndpoint` guard. I/O performed with `try_with`
automatically starts the endpoint's reconnection lifecycle if it fails. The handle returned by `register`
identifies the registration and stays the same when the factory creates a replacement endpoint.

```rust

fn main() -> anyhow::Result<()> {
    let mut io_service = MioSelector::new()?.into_io_service();

    let factory_btc = TradeEndpointFactory::new("wss://stream1.binance.com:443/ws", "btcusdt");
    let factory_eth = TradeEndpointFactory::new("wss://stream2.binance.com:443/ws", "ethusdt");
    let factory_xrp = TradeEndpointFactory::new("wss://stream3.binance.com:443/ws", "xrpusdt");

    io_service.register(factory_btc)?;
    io_service.register(factory_eth)?;
    io_service.register(factory_xrp)?;

    loop {
        // will never block
        for event in io_service.poll(&mut ())? {
            if let IOServiceEvent::Active(active) = event {
                let handle = active.handle();
                let _ = active.try_with(|ws| {
                    for frame in ws.read_batch()? {
                        if let WebsocketFrame::Text(fin, data) = frame? {
                            println!("[{handle:?}] ({fin}) {}", String::from_utf8_lossy(data));
                        }
                    }
                    Ok(())
                });
            }
        }
    }
}
```

Each factory declares its lifecycle context with `type Context`. Use `()` when callbacks need
no shared state, as above, and pass `&mut ()` to `poll`. To use application state, set the
associated type on the same `EndpointFactory` trait:

```rust
#[derive(Default)]
struct FeedContext {
    connection_attempts: usize,
    frames_processed: usize,
}

impl EndpointFactory for TradeEndpointFactory {
    type Endpoint = Websocket<TlsStream<MioStream>>;
    type Context = FeedContext;

    fn create_endpoint(&mut self, addr: SocketAddr, ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {
        ctx.connection_attempts += 1;
        // Create and subscribe the WebSocket as above.
        // ...
    }
}
```

Service construction is the same for every factory. Context stays owned by the caller and is borrowed
only during lifecycle callbacks. The returned iterator borrows the service, so application
processing can immediately use context too:

```rust
let mut context = FeedContext::default();
let mut io_service = MioSelector::new()?.into_io_service();
io_service.register(TradeEndpointFactory::new("wss://stream.binance.com:443/ws", "btcusdt"))?;

loop {
    for event in io_service.poll(&mut context)? {
        if let IOServiceEvent::Active(active) = event {
            let _ = active.try_with(|ws| {
                for frame in ws.read_batch()? {
                    let _frame = frame?;
                    context.frames_processed += 1;
                }
                Ok(())
            });
        }
    }
}
```

`dispatch` closures can also capture application state directly; there is no separate context
argument. With the default DNS resolver, the event iterator is `IOServiceEvents<'a, TradeEndpointFactory>`.
When storing events from a custom resolver, include that resolver type as the third parameter, for example
`IOServiceEvents<'a, TradeEndpointFactory, AsyncDnsResolver>`. The iterator borrows the registration table directly
without allocating an intermediate event collection.
See [the context example](examples/io_service_with_context.rs) for a complete implementation that
shares lifecycle counters across endpoints.

### Choosing the address

The resolver returns every address for the host, and an ALB or other load-balanced name usually has several. By
default the service connects to the first. Override `select_address` to choose from all of them, for example to
avoid an address that performed badly or to spread connections across addresses. Return `None` to defer; the
service resolves again and asks on a later attempt:

```rust
fn select_address(&mut self, addrs: &[SocketAddr], ctx: &mut Self::Context) -> Option<SocketAddr> {
    addrs.iter().copied().find(|addr| !ctx.avoided.contains(&addr.ip()))
}
```

A factory that wraps others, such as an enum of factories, must forward `select_address` as well as
`create_endpoint`. See [the polymorphic example](examples/polymorphic_endpoints.rs).

A failed or timed-out lookup does not fail `poll`. The service logs a warning, starts a new query and retries after the
endpoint creation throttle. `CaresDnsResolver` (feature `c-ares`) resolves on the polling thread without blocking. It
asks for IPv4 addresses only and keeps the order the DNS server returned.

### Automatic disconnection

A factory can give each endpoint a lifetime. The service asks `auto_disconnect_ttl` once, when the endpoint is created;
`None`, the default, disables automatic disconnection for that endpoint. When the TTL elapses, the service calls
`auto_disconnect` with the endpoint, and the factory decides:

- `AutoDisconnect::Now` disconnects with `DisconnectReason::AutoDisconnect`, then `can_recreate` decides whether to
  reconnect on the same registration and handle.
- `AutoDisconnect::Skip` keeps the endpoint for another TTL.
- `AutoDisconnect::Defer(duration)` asks again after `duration`, for example while requests in flight complete.

```rust
fn auto_disconnect_ttl(&mut self, _ctx: &mut Self::Context) -> Option<Duration> {
    Some(Duration::from_secs(10))
}

fn auto_disconnect(&mut self, endpoint: &mut Self::Endpoint, ctx: &mut Self::Context) -> AutoDisconnect {
    match ctx.rotation_candidate(self.handle) {
        false => AutoDisconnect::Skip,
        true if endpoint.has_requests_in_flight() => AutoDisconnect::Defer(Duration::from_millis(100)),
        true => AutoDisconnect::Now,
    }
}
```

A factory that wraps others must forward both calls.

## Features
The framework feature set is modular, allowing for tailored functionality based on project needs.

* [mio](#mio)
* [rustls-native](#rustls-native)
* [rustls-webpki](#rustls-webpki)
* [openssl](#openssl)
* [ktls](#ktls)
* [ws](#ws)
* [http](#http)

### `mio`
Adds dependency on `mio` crate and enables `MioSelector` and `MioStream`.

### `rustls-native`
Adds dependency on `rustls` crate with `rustls-native-certs` and enables `TlsStream` as well as more flexible `TlsReadyStream`.

### `rustls-webpki`
Adds dependency on `rustls` crate with `webpki-roots` and enables `TlsStream` as well as more flexible `TlsReadyStream`.

### `openssl`
Adds dependency on `openssl` crate and enables `TlsStream` as well as more flexible `TlsReadyStream`.

### `ktls`
Activates `openssl` feature and enables `KtlsStream` that offloads TLS to the kernel (KTLS).

### `ws`
Adds support for `Websocket` protocol.

### `http`
Adds support for `Http1.1` protocol.
