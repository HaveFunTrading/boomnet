//! Endpoint creation and lifecycle policy.

use crate::stream::ConnectionInfoProvider;
use std::fmt::{Debug, Display};
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

/// Creates I/O endpoints and defines their lifecycle policy for [`crate::service::IOService`].
///
/// Register the factory with the service. It retains the factory across reconnects and uses
/// it to create a replacement endpoint whenever recreation is allowed.
pub trait EndpointFactory: ConnectionInfoProvider {
    /// The created I/O object, such as a WebSocket over a TLS stream.
    type Endpoint;

    /// Shared state borrowed during lifecycle callbacks. Use `()` when no context is needed.
    type Context;

    /// Choose the address to connect to from every address the DNS query returned, in resolver order.
    /// The service then passes the choice to [`EndpointFactory::create_endpoint`].
    ///
    /// Return `None` to defer creation; the service re-resolves and asks again on a later attempt.
    /// The default returns the first address. A factory that wraps others, such as an enum of
    /// factories, must forward this call, or its variants get the default.
    fn select_address(&mut self, addrs: &[SocketAddr], _ctx: &mut Self::Context) -> Option<SocketAddr> {
        addrs.first().copied()
    }

    /// Create an endpoint using the resolved address, on initial connection or reconnection.
    /// Return `Ok(None)` to defer creation until a later attempt, possibly with a different address.
    fn create_endpoint(&mut self, addr: SocketAddr, ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>>;

    /// Decide whether the service should recreate a disconnected endpoint.
    /// Returning `false` makes the service return
    /// [`crate::service::IOServiceError::EndpointNotRecreatable`].
    fn can_recreate(&mut self, _reason: &DisconnectReason, _ctx: &mut Self::Context) -> bool {
        true
    }

    /// Lifetime of a newly created endpoint before [`EndpointFactory::auto_disconnect`] is consulted.
    ///
    /// The service asks once, right after [`EndpointFactory::create_endpoint`] returns the
    /// endpoint. `None`, the default, disables automatic disconnection for that endpoint. A factory
    /// that wraps others must forward this call.
    fn auto_disconnect_ttl(&mut self, _ctx: &mut Self::Context) -> Option<Duration> {
        None
    }

    /// Decide what to do with an endpoint whose TTL, or an earlier [`AutoDisconnect::Defer`],
    /// has elapsed. The endpoint is passed so the decision can depend on its state, for example
    /// on requests still in flight.
    ///
    /// [`AutoDisconnect::Now`], the default, disconnects with
    /// [`DisconnectReason::AutoDisconnect`] and then consults
    /// [`EndpointFactory::can_recreate`]. A factory that wraps others must forward this call.
    fn auto_disconnect(&mut self, _endpoint: &mut Self::Endpoint, _ctx: &mut Self::Context) -> AutoDisconnect {
        AutoDisconnect::Now
    }
}

/// Decision returned by [`EndpointFactory::auto_disconnect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoDisconnect {
    /// Disconnect the endpoint now.
    Now,
    /// Keep the endpoint for another TTL, counted from now.
    Skip,
    /// Ask again after this duration, counted from now.
    Defer(Duration),
}

/// Disconnect reason passed into `can_recreate()` service call.
#[derive(Debug)]
pub enum DisconnectReason {
    /// This is expected disconnection due to `ttl` on the connection expiring.
    AutoDisconnect(Duration),
    /// IO error has occurred such as reaching EOF or peer disconnect.
    IO(io::Error),
}

impl Display for DisconnectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DisconnectReason::AutoDisconnect(ttl) => {
                write!(f, "auto-disconnect after ")?;
                ttl.fmt(f)
            }
            DisconnectReason::IO(err) => {
                write!(f, "{err}")
            }
        }
    }
}
