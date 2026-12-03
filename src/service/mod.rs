//! Manage endpoint factories and the lifecycle of their I/O endpoints.

use std::collections::VecDeque;
use std::io;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use log::warn;
use smallvec::SmallVec;

use crate::service::dns::{BlockingDnsResolver, DnsQuery, DnsResolver, MAX_ADDRS_PER_QUERY};
use crate::service::endpoint::{AutoDisconnect, DisconnectReason, EndpointFactory};
use crate::service::error::IOServiceOperation;
use crate::service::registration::{ActiveState, EndpointState, Registration, Registrations};
use crate::service::select::Selector;
use crate::service::time::{SystemTimeClockSource, TimeSource};
use crate::stream::ConnectionInfoProvider;

pub mod dns;
pub mod endpoint;
pub mod error;
mod registration;
pub mod select;
pub mod time;

pub use error::IOServiceError;

const ENDPOINT_CREATION_THROTTLE_NS: u64 = Duration::from_secs(1).as_nanos() as u64;

/// Identifies a factory registration and its successive endpoints across reconnects.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Default)]
#[repr(transparent)]
pub struct Handle(u32);

/// Retains registered [`EndpointFactory`] values and manages the endpoints they create.
/// A [`Selector`] drives I/O readiness for the active endpoints.
pub struct IOService<S: Selector, F, TS, D: DnsResolver> {
    selector: S,
    pending: VecDeque<Handle>,
    registrations: Registrations<S::Target, F, D::Query>,
    next_endpoint_create_time_ns: u64,
    /// Earliest `auto_disconnect_time_ns` of any active endpoint, possibly stale after a
    /// disconnect; `u64::MAX` when no endpoint has a TTL.
    next_auto_disconnect_ns: u64,
    time_source: TS,
    dns_resolver: D,
    dns_query_timeout_ns: Option<u64>,
}

/// One unit of endpoint lifecycle work produced by [`IOService::poll`].
#[derive(Debug)]
pub enum IOServiceEvent<'a, E> {
    /// An endpoint became active.
    Connected {
        /// Connected endpoint handle.
        handle: Handle,
    },
    /// An endpoint disconnected and was scheduled for recreation.
    Disconnected {
        /// Disconnected endpoint handle.
        handle: Handle,
        /// Cause of the disconnection.
        reason: DisconnectReason,
    },
    /// An active endpoint ready for application-defined I/O.
    Active(ActiveEndpoint<'a, E>),
}

/// Guard granting access to one active endpoint.
///
/// The endpoint is intentionally only exposed through [`ActiveEndpoint::try_with`]. Any I/O error
/// returned by the action is consumed by the service and starts the endpoint's disconnect and
/// recreation lifecycle on the next call to [`IOService::poll`].
#[derive(Debug)]
pub struct ActiveEndpoint<'a, E> {
    handle: Handle,
    endpoint: &'a mut E,
    pending_disconnect: &'a mut Option<DisconnectReason>,
}

impl<'a, E> ActiveEndpoint<'a, E> {
    /// Return the handle of the active endpoint.
    #[inline]
    pub const fn handle(&self) -> Handle {
        self.handle
    }

    /// Perform application-defined I/O with the active endpoint.
    ///
    /// The returned value may borrow the endpoint for the lifetime of this guard. If `action`
    /// returns an error, `None` is returned and the error is retained as the endpoint's disconnect
    /// reason. Iterator values remain guarded through [`ActiveOutput`], which also consumes the
    /// first error yielded by an iterator of `io::Result` items and ends the iterator.
    #[inline]
    pub fn try_with<R>(self, action: impl FnOnce(&'a mut E) -> io::Result<R>) -> Option<ActiveOutput<'a, R>> {
        match action(self.endpoint) {
            Ok(value) => Some(ActiveOutput {
                value,
                pending_disconnect: self.pending_disconnect,
            }),
            Err(source) => {
                *self.pending_disconnect = Some(DisconnectReason::IO(source));
                None
            }
        }
    }
}

/// A value produced through [`ActiveEndpoint::try_with`] that remains connected to the endpoint's
/// lifecycle state.
///
/// When the value is an iterator yielding `io::Result<T>`, this type forwards successful items.
/// The first error is consumed, recorded as a disconnect reason, and ends the iterator.
#[derive(Debug)]
pub struct ActiveOutput<'a, R> {
    value: R,
    pending_disconnect: &'a mut Option<DisconnectReason>,
}

impl<R> ActiveOutput<'_, R> {
    /// Consume the guard and return its inner value.
    ///
    /// Use this for non-iterator outputs. Extracting an iterator opts out of automatic tracking of
    /// errors yielded after [`ActiveEndpoint::try_with`] returns.
    #[inline]
    pub fn into_inner(self) -> R {
        self.value
    }
}

impl<I, T> Iterator for ActiveOutput<'_, I>
where
    I: Iterator<Item = io::Result<T>>,
{
    type Item = T;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pending_disconnect.is_some() {
            return None;
        }
        match self.value.next()? {
            Ok(item) => Some(item),
            Err(source) => {
                if self.pending_disconnect.is_none() {
                    *self.pending_disconnect = Some(DisconnectReason::IO(source));
                }
                None
            }
        }
    }
}

#[derive(Debug)]
enum LifecycleEvent {
    Connected { handle: Handle },
    Disconnected { handle: Handle, reason: DisconnectReason },
}

type RegistrationIter<'a, F, D> =
    std::slice::IterMut<'a, Option<Registration<<F as EndpointFactory>::Endpoint, F, <D as DnsResolver>::Query>>>;

enum IOServiceEventsInner<'a, F: EndpointFactory, D: DnsResolver> {
    Lifecycle(Option<LifecycleEvent>),
    Active(RegistrationIter<'a, F, D>),
}

/// Iterator over the result of one service poll.
///
/// A poll that performs a lifecycle transition yields exactly one lifecycle event. Otherwise,
/// the iterator visits every active endpoint once.
///
/// `D` is the service's DNS resolver type and defaults to [`BlockingDnsResolver`].
pub struct IOServiceEvents<'a, F: EndpointFactory, D: DnsResolver = BlockingDnsResolver> {
    inner: IOServiceEventsInner<'a, F, D>,
}

impl<'a, F: EndpointFactory, D: DnsResolver> IOServiceEvents<'a, F, D> {
    #[inline]
    fn lifecycle(event: LifecycleEvent) -> Self {
        Self {
            inner: IOServiceEventsInner::Lifecycle(Some(event)),
        }
    }

    #[inline]
    fn active(nodes: RegistrationIter<'a, F, D>) -> Self {
        Self {
            inner: IOServiceEventsInner::Active(nodes),
        }
    }
}

impl<'a, F: EndpointFactory, D: DnsResolver> Iterator for IOServiceEvents<'a, F, D> {
    type Item = IOServiceEvent<'a, F::Endpoint>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            IOServiceEventsInner::Lifecycle(event) => event.take().map(|event| match event {
                LifecycleEvent::Connected { handle } => IOServiceEvent::Connected { handle },
                LifecycleEvent::Disconnected { handle, reason } => IOServiceEvent::Disconnected { handle, reason },
            }),
            IOServiceEventsInner::Active(nodes) => {
                for registration in nodes.by_ref().flatten() {
                    let EndpointState::Active(active) = &mut registration.state else {
                        continue;
                    };
                    if active.pending_disconnect.is_some() {
                        continue;
                    }
                    return Some(IOServiceEvent::Active(ActiveEndpoint {
                        handle: registration.handle,
                        endpoint: &mut active.endpoint,
                        pending_disconnect: &mut active.pending_disconnect,
                    }));
                }
                None
            }
        }
    }
}

/// Defines how an instance that implements [`Selector`] can be transformed
/// into an [`IOService`], using the factory's associated endpoint and context types.
pub trait IntoIOService<F> {
    fn into_io_service(self) -> IOService<Self, F, SystemTimeClockSource, BlockingDnsResolver>
    where
        Self: Selector,
        Self: Sized;
}

impl<S: Selector, F, TS, D: DnsResolver> IOService<S, F, TS, D> {
    /// Creates new instance of [`IOService`].
    pub fn new(selector: S, time_source: TS, dns_resolver: D) -> IOService<S, F, TS, D> {
        Self {
            selector,
            pending: VecDeque::new(),
            registrations: Registrations::default(),
            next_endpoint_create_time_ns: 0,
            next_auto_disconnect_ns: u64::MAX,
            time_source,
            dns_resolver,
            dns_query_timeout_ns: None,
        }
    }

    /// Specify DNS query timeout. This is only relevant when using asynchronous form of
    /// [`DnsResolver`]. A query that times out is treated like a failed lookup: the service
    /// logs a warning and starts a new query on a later [`Self::poll`].
    pub fn with_dns_query_timeout(self, timeout: Duration) -> IOService<S, F, TS, D> {
        Self {
            dns_query_timeout_ns: Some(timeout.as_nanos() as u64),
            ..self
        }
    }

    /// Specify custom [`TimeSource`] instead of the default system time source.
    pub fn with_time_source<T: TimeSource>(self, time_source: T) -> IOService<S, F, T, D> {
        IOService {
            time_source,
            pending: Default::default(),
            next_auto_disconnect_ns: u64::MAX,
            registrations: self.registrations.reset_with_query(),
            next_endpoint_create_time_ns: self.next_endpoint_create_time_ns,
            selector: self.selector,
            dns_resolver: self.dns_resolver,
            dns_query_timeout_ns: self.dns_query_timeout_ns,
        }
    }

    /// The resolver the service looks hosts up with as it creates endpoints. The application can
    /// start its own lookups with it.The queries it starts are its own to poll.
    pub const fn dns_resolver(&self) -> &D {
        &self.dns_resolver
    }

    /// Specify a custom [`DnsResolver`] instead of the one the service was created with.
    pub fn with_dns_resolver<DR: DnsResolver>(self, dns_resolver: DR) -> IOService<S, F, TS, DR> {
        IOService {
            time_source: self.time_source,
            pending: Default::default(),
            next_auto_disconnect_ns: u64::MAX,
            registrations: self.registrations.reset_with_query(),
            next_endpoint_create_time_ns: self.next_endpoint_create_time_ns,
            selector: self.selector,
            dns_resolver,
            dns_query_timeout_ns: self.dns_query_timeout_ns,
        }
    }

    /// Register an [`EndpointFactory`] and return its handle.
    ///
    /// The service creates the endpoint during [`Self::poll`]. The handle remains the same
    /// when the factory creates replacement endpoints after disconnects.
    pub fn register(&mut self, factory: F) -> Result<Handle, IOServiceError>
    where
        F: ConnectionInfoProvider,
        TS: TimeSource,
    {
        let handle = self
            .registrations
            .allocate_handle()
            .map_err(|source| IOServiceError::io(None, IOServiceOperation::Register, source))?;
        let query = Self::new_query(&self.dns_resolver, &factory, handle)?;
        let now = self.time_source.current_time_nanos();
        self.registrations.insert(handle, factory, query, now);
        self.pending.push_back(handle);
        Ok(handle)
    }

    /// Build and register an [`EndpointFactory`], passing its handle to `build_factory`.
    ///
    /// Use this when the factory needs to know its registration handle. Endpoint creation
    /// happens later during [`Self::poll`].
    pub fn register_with<A>(&mut self, build_factory: A) -> Result<Handle, IOServiceError>
    where
        F: ConnectionInfoProvider,
        TS: TimeSource,
        A: FnOnce(Handle) -> io::Result<F>,
    {
        let handle = self
            .registrations
            .allocate_handle()
            .map_err(|source| IOServiceError::io(None, IOServiceOperation::Register, source))?;
        let factory = build_factory(handle)
            .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::CreateFactory, source))?;
        let query = Self::new_query(&self.dns_resolver, &factory, handle)?;
        let now = self.time_source.current_time_nanos();
        self.registrations.insert(handle, factory, query, now);
        self.pending.push_back(handle);
        Ok(handle)
    }

    /// Remove a registration and its active endpoint, if any, and return the factory.
    pub fn deregister(&mut self, handle: Handle) -> Result<Option<F>, IOServiceError> {
        if let Some(active) = self.registrations.get_mut(handle).and_then(Registration::active_mut) {
            self.selector
                .unregister(active.token, &mut active.endpoint)
                .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::Unregister, source))?;
        }
        self.pending.retain(|pending| *pending != handle);
        Ok(self
            .registrations
            .remove(handle)
            .map(|registration| registration.factory))
    }

    /// Iterate over active registrations as `(handle, endpoint, factory)`.
    ///
    /// Like [`Self::dispatch`], this skips endpoints queued for disconnect, e.g. after an I/O
    /// error: they are gone as far as the application is concerned.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (Handle, &S::Target, &F)> {
        self.registrations.values().filter_map(|registration| {
            let active = registration
                .active()
                .filter(|active| active.pending_disconnect.is_none())?;
            Some((registration.handle, &active.endpoint, &registration.factory))
        })
    }

    /// Iterate mutably over active registrations as `(handle, endpoint, factory)`.
    ///
    /// Like [`Self::dispatch`], this skips endpoints queued for disconnect, e.g. after an I/O
    /// error: they are gone as far as the application is concerned.
    #[inline]
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Handle, &mut S::Target, &mut F)> {
        self.registrations.values_mut().filter_map(|registration| {
            let EndpointState::Active(active) = &mut registration.state else {
                return None;
            };
            if active.pending_disconnect.is_some() {
                return None;
            }
            Some((registration.handle, &mut active.endpoint, &mut registration.factory))
        })
    }

    /// Iterate over `(handle, factory)` pairs awaiting endpoint creation, in scheduling order.
    #[inline]
    pub fn pending(&self) -> impl Iterator<Item = (&Handle, &F)> {
        self.pending.iter().filter_map(|handle| {
            self.registrations
                .get(*handle)
                .map(|registration| (handle, &registration.factory))
        })
    }

    fn resolve_dns(
        query: &mut impl DnsQuery,
        created_time_ns: u64,
        now: u64,
        timeout: Option<u64>,
    ) -> io::Result<Option<SmallVec<[SocketAddr; MAX_ADDRS_PER_QUERY]>>> {
        if timeout.is_some_and(|timeout| now > created_time_ns.saturating_add(timeout)) {
            return Err(io::Error::new(ErrorKind::TimedOut, "dns resolution timed out"));
        }
        match query.poll() {
            Ok(addrs) => {
                let addrs: SmallVec<[SocketAddr; MAX_ADDRS_PER_QUERY]> =
                    addrs.into_iter().take(MAX_ADDRS_PER_QUERY).collect();
                if addrs.is_empty() {
                    return Err(io::Error::other("dns resolution did not return any address"));
                }
                Ok(Some(addrs))
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn new_query(resolver: &D, factory: &F, handle: Handle) -> Result<D::Query, IOServiceError>
    where
        F: ConnectionInfoProvider,
    {
        let info = factory.connection_info();
        resolver
            .new_query(info.host(), info.port())
            .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::Resolve, source))
    }

    #[cold]
    fn check_pending_factories<A>(&mut self, create_endpoint: A) -> Result<Option<Handle>, IOServiceError>
    where
        F: ConnectionInfoProvider,
        TS: TimeSource,
        A: FnOnce(&mut F, &[SocketAddr]) -> io::Result<Option<(S::Target, Option<Duration>)>>,
    {
        let now = self.time_source.current_time_nanos();
        if now <= self.next_endpoint_create_time_ns {
            return Ok(None);
        }
        let Some(&handle) = self.pending.front() else {
            return Ok(None);
        };
        let registration = self.registrations.get_mut(handle).ok_or(IOServiceError::InvalidState {
            handle: Some(handle),
            message: "pending registration is missing",
        })?;
        let EndpointState::Pending {
            query,
            query_started_ns,
        } = &mut registration.state
        else {
            return Err(IOServiceError::InvalidState {
                handle: Some(handle),
                message: "queued registration is active",
            });
        };
        let addrs = match Self::resolve_dns(query, *query_started_ns, now, self.dns_query_timeout_ns) {
            Ok(addrs) => addrs,
            Err(err) => {
                // A failed lookup is retried with a fresh query; the failed one may be terminal.
                let info = registration.factory.connection_info();
                warn!("failed to resolve {}:{} for endpoint {handle:?}, retrying: {err}", info.host(), info.port());
                registration.state = EndpointState::Pending {
                    query: Self::new_query(&self.dns_resolver, &registration.factory, handle)?,
                    query_started_ns: self.time_source.current_time_nanos(),
                };
                None
            }
        };
        if let Some(addrs) = addrs {
            match create_endpoint(&mut registration.factory, &addrs)
                .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::CreateEndpoint, source))?
            {
                Some((mut endpoint, ttl)) => {
                    let token = registration
                        .next_token()
                        .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::Register, source))?;
                    self.selector
                        .register(token, &mut endpoint)
                        .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::Register, source))?;
                    let auto_disconnect_time_ns = ttl
                        .map_or(u64::MAX, |ttl| self.time_source.current_time_nanos().saturating_add(duration_ns(ttl)));
                    self.next_auto_disconnect_ns = self.next_auto_disconnect_ns.min(auto_disconnect_time_ns);
                    registration.state = EndpointState::Active(ActiveState {
                        token,
                        endpoint,
                        ttl,
                        auto_disconnect_time_ns,
                        pending_disconnect: None,
                    });
                    self.pending.pop_front();
                    self.next_endpoint_create_time_ns = now.saturating_add(ENDPOINT_CREATION_THROTTLE_NS);
                    return Ok(Some(handle));
                }
                None => {
                    registration.state = EndpointState::Pending {
                        query: Self::new_query(&self.dns_resolver, &registration.factory, handle)?,
                        query_started_ns: self.time_source.current_time_nanos(),
                    };
                }
            }
        }
        // Preserve round-robin scheduling for DNS queries and deferred creation.
        self.pending.rotate_left(1);
        self.next_endpoint_create_time_ns = now.saturating_add(ENDPOINT_CREATION_THROTTLE_NS);
        Ok(None)
    }

    #[inline]
    fn pending_disconnect(&self) -> Option<Handle> {
        self.registrations.values().find_map(|registration| {
            registration.active()?.pending_disconnect.as_ref()?;
            Some(registration.handle)
        })
    }

    /// Return an active endpoint whose automatic disconnection time has passed. Reads the clock
    /// only while some endpoint has a TTL.
    #[inline]
    fn expired_endpoint(&mut self) -> Option<(Handle, u64)>
    where
        TS: TimeSource,
    {
        if self.next_auto_disconnect_ns == u64::MAX {
            return None;
        }
        let now = self.time_source.current_time_nanos();
        if now <= self.next_auto_disconnect_ns {
            return None;
        }
        let expired = self.registrations.values().find_map(|registration| {
            let active = registration.active()?;
            (active.pending_disconnect.is_none() && now > active.auto_disconnect_time_ns).then_some(registration.handle)
        });
        match expired {
            Some(handle) => Some((handle, now)),
            None => {
                // The earliest time belonged to an endpoint that has since disconnected.
                self.refresh_next_auto_disconnect();
                None
            }
        }
    }

    #[cold]
    fn refresh_next_auto_disconnect(&mut self) {
        self.next_auto_disconnect_ns = self
            .registrations
            .values()
            .filter_map(Registration::active)
            .filter(|active| active.pending_disconnect.is_none())
            .map(|active| active.auto_disconnect_time_ns)
            .min()
            .unwrap_or(u64::MAX);
    }

    /// Ask the factory about an endpoint whose automatic disconnection time has passed. Returns
    /// whether the endpoint now has a pending disconnect.
    #[cold]
    fn check_auto_disconnect(&mut self, handle: Handle, now: u64, ctx: &mut F::Context) -> Result<bool, IOServiceError>
    where
        F: EndpointFactory<Endpoint = S::Target>,
    {
        let registration = self.registrations.get_mut(handle).ok_or(IOServiceError::InvalidState {
            handle: Some(handle),
            message: "expired endpoint is not registered",
        })?;
        let EndpointState::Active(active) = &mut registration.state else {
            return Err(IOServiceError::InvalidState {
                handle: Some(handle),
                message: "expired endpoint is not active",
            });
        };
        let disconnect = match registration.factory.auto_disconnect(&mut active.endpoint, ctx) {
            AutoDisconnect::Now => {
                let ttl = active.ttl.unwrap_or_default();
                active.pending_disconnect = Some(DisconnectReason::AutoDisconnect(ttl));
                true
            }
            AutoDisconnect::Skip => {
                active.auto_disconnect_time_ns =
                    active.ttl.map_or(u64::MAX, |ttl| now.saturating_add(duration_ns(ttl)));
                false
            }
            AutoDisconnect::Defer(delay) => {
                active.auto_disconnect_time_ns = now.saturating_add(duration_ns(delay));
                false
            }
        };
        self.refresh_next_auto_disconnect();
        Ok(disconnect)
    }

    /// Disconnect an endpoint with a pending disconnect reason. The reason stays stored until the
    /// endpoint is unregistered, so a failure on the way leaves it available for a retry.
    fn disconnect_pending<A>(&mut self, handle: Handle, can_recreate: A) -> Result<LifecycleEvent, IOServiceError>
    where
        F: ConnectionInfoProvider,
        TS: TimeSource,
        A: FnOnce(&mut F, &DisconnectReason) -> bool,
    {
        let registration = self.registrations.get_mut(handle).ok_or(IOServiceError::InvalidState {
            handle: Some(handle),
            message: "disconnected registration is missing",
        })?;
        // Borrow the state field directly so the factory can be borrowed mutably alongside it.
        let reason = match &registration.state {
            EndpointState::Active(active) => active.pending_disconnect.as_ref(),
            EndpointState::Pending { .. } => None,
        };
        let Some(reason) = reason else {
            return Err(IOServiceError::InvalidState {
                handle: Some(handle),
                message: "disconnected endpoint has no pending disconnect",
            });
        };
        let recreate = can_recreate(&mut registration.factory, reason);
        // Prepare the next state before unregistering, so a resolver failure leaves the current
        // endpoint tracked and its disconnect reason available for a retry.
        let pending = if recreate {
            Some(EndpointState::Pending {
                query: Self::new_query(&self.dns_resolver, &registration.factory, handle)?,
                query_started_ns: self.time_source.current_time_nanos(),
            })
        } else {
            None
        };
        let active = registration.active_mut().ok_or(IOServiceError::InvalidState {
            handle: Some(handle),
            message: "disconnected endpoint is not active",
        })?;
        self.selector
            .unregister(active.token, &mut active.endpoint)
            .map_err(|source| IOServiceError::io(Some(handle), IOServiceOperation::Unregister, source))?;
        let reason = active.pending_disconnect.take().ok_or(IOServiceError::InvalidState {
            handle: Some(handle),
            message: "disconnected endpoint has no pending disconnect",
        })?;
        if let Some(pending) = pending {
            registration.state = pending;
            self.pending.push_back(handle);
            Ok(LifecycleEvent::Disconnected { handle, reason })
        } else {
            self.registrations.remove(handle);
            Err(IOServiceError::EndpointNotRecreatable { handle, reason })
        }
    }
}

fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

impl<S, F, TS, D> IOService<S, F, TS, D>
where
    S: Selector,
    F: EndpointFactory<Endpoint = S::Target>,
    TS: TimeSource,
    D: DnsResolver,
{
    /// Poll the selector once and return an iterator over endpoint lifecycle events.
    ///
    /// Pass `&mut ()` for factories whose [`EndpointFactory::Context`] is `()`.
    /// Each endpoint contributes at most one event; an empty iterator means no endpoint produced work.
    ///
    /// The returned iterator borrows the service, but does not borrow `ctx`, allowing application
    /// logic to use its context while processing active endpoints.
    pub fn poll(&mut self, ctx: &mut F::Context) -> Result<IOServiceEvents<'_, F, D>, IOServiceError> {
        let lifecycle = if let Some(handle) = self.pending_disconnect() {
            Some(self.disconnect_pending(handle, |factory, reason| factory.can_recreate(reason, ctx))?)
        } else if let Some((handle, now)) = self.expired_endpoint() {
            if self.check_auto_disconnect(handle, now, ctx)? {
                Some(self.disconnect_pending(handle, |factory, reason| factory.can_recreate(reason, ctx))?)
            } else {
                None
            }
        } else if self.pending.is_empty() {
            None
        } else {
            self.check_pending_factories(|factory, addrs| {
                let Some(addr) = factory.select_address(addrs, ctx) else {
                    return Ok(None);
                };
                let Some(endpoint) = factory.create_endpoint(addr, ctx)? else {
                    return Ok(None);
                };
                Ok(Some((endpoint, factory.auto_disconnect_ttl(ctx))))
            })?
            .map(|handle| LifecycleEvent::Connected { handle })
        };

        if let Some(lifecycle) = lifecycle {
            return Ok(IOServiceEvents::lifecycle(lifecycle));
        }

        self.selector
            .poll(&mut self.registrations)
            .map_err(|source| IOServiceError::io(None, IOServiceOperation::PollSelector, source))?;

        Ok(IOServiceEvents::active(self.registrations.slots_mut()))
    }

    /// Dispatch command to an active endpoint using `handle` and provided `action`. If the
    /// endpoint is active and has no pending disconnect, `Ok(Some(...))` will be returned and the
    /// provided `action` invoked. Otherwise this method returns `Ok(None)` without invoking `action`.
    /// The action receives the live endpoint and its factory, and can capture application context directly.
    pub fn dispatch<A, T>(&mut self, handle: Handle, mut action: A) -> io::Result<Option<T>>
    where
        A: FnMut(&mut F::Endpoint, &mut F) -> std::io::Result<T>,
    {
        let Some(registration) = self.registrations.get_mut(handle) else {
            return Ok(None);
        };
        let EndpointState::Active(active) = &mut registration.state else {
            return Ok(None);
        };
        if active.pending_disconnect.is_some() {
            return Ok(None);
        }
        action(&mut active.endpoint, &mut registration.factory).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::dns::{DnsQuery, DnsResolver};
    use crate::service::select::{ActiveEndpointLookup, Selectable, SelectorToken};
    use std::cell::Cell;
    use std::rc::Rc;

    struct TestEndpoint {
        id: u32,
        fail: bool,
    }

    impl Selectable for TestEndpoint {
        fn connected(&mut self) -> io::Result<bool> {
            Ok(true)
        }

        fn make_writable(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn make_readable(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestSelector {
        tokens: Vec<SelectorToken>,
        stale_tokens: Vec<SelectorToken>,
        fail_register: bool,
        fail_unregister: bool,
    }

    impl Selector for TestSelector {
        type Target = TestEndpoint;

        fn register(&mut self, token: SelectorToken, _endpoint: &mut Self::Target) -> io::Result<()> {
            if self.fail_register {
                return Err(io::Error::other("register failed"));
            }
            self.tokens.push(token);
            Ok(())
        }

        fn unregister(&mut self, token: SelectorToken, _endpoint: &mut Self::Target) -> io::Result<()> {
            if self.fail_unregister {
                return Err(io::Error::other("unregister failed"));
            }
            self.tokens.retain(|active| *active != token);
            self.stale_tokens.push(token);
            Ok(())
        }

        fn poll(&mut self, endpoints: &mut impl ActiveEndpointLookup<Self::Target>) -> io::Result<()> {
            for &token in &self.tokens {
                assert!(endpoints.get_active_mut(token).is_some());
            }
            for &token in &self.stale_tokens {
                assert!(endpoints.get_active_mut(token).is_none());
            }
            Ok(())
        }
    }

    struct FixedDns;
    struct FixedQuery;

    impl DnsResolver for FixedDns {
        type Query = FixedQuery;

        fn new_query(&self, _host: impl AsRef<str>, _port: u16) -> io::Result<Self::Query> {
            Ok(FixedQuery)
        }
    }

    impl DnsQuery for FixedQuery {
        fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
            Ok([SocketAddr::from(([127, 0, 0, 1], 1234))])
        }
    }

    #[derive(Clone)]
    struct ManualTime(Rc<Cell<u64>>);

    impl TimeSource for ManualTime {
        fn current_time_nanos(&self) -> u64 {
            self.0.get()
        }
    }

    struct TestEndpointFactory {
        id: u32,
        connection_info: crate::stream::ConnectionInfo,
        fail_poll: bool,
        recreate: bool,
        defer_create: bool,
        fail_create: bool,
        create_attempts: usize,
        connected_addr: Option<SocketAddr>,
    }

    impl TestEndpointFactory {
        fn new(id: u32) -> Self {
            Self {
                id,
                connection_info: crate::stream::ConnectionInfo::new("localhost", 1234),
                fail_poll: false,
                recreate: true,
                defer_create: false,
                fail_create: false,
                create_attempts: 0,
                connected_addr: None,
            }
        }

        fn terminal(id: u32) -> Self {
            Self {
                fail_poll: true,
                recreate: false,
                ..Self::new(id)
            }
        }
    }

    impl ConnectionInfoProvider for TestEndpointFactory {
        fn connection_info(&self) -> &crate::stream::ConnectionInfo {
            &self.connection_info
        }
    }

    impl EndpointFactory for TestEndpointFactory {
        type Context = ();
        type Endpoint = TestEndpoint;

        fn create_endpoint(
            &mut self,
            addr: SocketAddr,
            _ctx: &mut Self::Context,
        ) -> io::Result<Option<Self::Endpoint>> {
            self.create_attempts += 1;
            self.connected_addr = Some(addr);
            if std::mem::take(&mut self.defer_create) {
                return Ok(None);
            }
            if std::mem::take(&mut self.fail_create) {
                return Err(io::Error::other("creation failed"));
            }
            Ok(Some(TestEndpoint {
                id: self.id,
                fail: self.fail_poll,
            }))
        }

        fn can_recreate(&mut self, _reason: &DisconnectReason, _ctx: &mut Self::Context) -> bool {
            self.recreate
        }
    }

    fn service(time: ManualTime) -> IOService<TestSelector, TestEndpointFactory, ManualTime, FixedDns> {
        IOService::new(TestSelector::default(), time, FixedDns)
    }

    fn connect_next(
        service: &mut IOService<TestSelector, TestEndpointFactory, ManualTime, FixedDns>,
        now: &Rc<Cell<u64>>,
        time_ns: u64,
    ) {
        now.set(time_ns);
        let events = service.poll(&mut ()).unwrap().collect::<Vec<_>>();
        assert!(matches!(events.as_slice(), [IOServiceEvent::Connected { .. }]));
    }

    struct LifecycleContext {
        created: usize,
        ttl: Option<Duration>,
        decision: AutoDisconnect,
        auto_disconnect_checks: usize,
        checked_endpoint: Option<u32>,
        reconnect_checks: usize,
        allow_reconnect: bool,
        processed: usize,
    }

    impl Default for LifecycleContext {
        fn default() -> Self {
            Self {
                created: 0,
                ttl: Some(Duration::from_secs(2)),
                decision: AutoDisconnect::Skip,
                auto_disconnect_checks: 0,
                checked_endpoint: None,
                reconnect_checks: 0,
                allow_reconnect: true,
                processed: 0,
            }
        }
    }

    struct ContextEndpointFactory(TestEndpointFactory);

    impl ConnectionInfoProvider for ContextEndpointFactory {
        fn connection_info(&self) -> &crate::stream::ConnectionInfo {
            self.0.connection_info()
        }
    }

    impl EndpointFactory for ContextEndpointFactory {
        type Endpoint = TestEndpoint;
        type Context = LifecycleContext;

        fn create_endpoint(&mut self, addr: SocketAddr, ctx: &mut Self::Context) -> io::Result<Option<Self::Endpoint>> {
            ctx.created += 1;
            self.0.create_endpoint(addr, &mut ())
        }

        fn auto_disconnect_ttl(&mut self, ctx: &mut Self::Context) -> Option<Duration> {
            ctx.ttl
        }

        fn auto_disconnect(&mut self, endpoint: &mut Self::Endpoint, ctx: &mut Self::Context) -> AutoDisconnect {
            ctx.auto_disconnect_checks += 1;
            ctx.checked_endpoint = Some(endpoint.id);
            ctx.decision
        }

        fn can_recreate(&mut self, _reason: &DisconnectReason, ctx: &mut Self::Context) -> bool {
            ctx.reconnect_checks += 1;
            ctx.allow_reconnect
        }
    }

    #[test]
    fn context_controls_lifecycle_and_remains_available_while_processing_events() {
        let now = Rc::new(Cell::new(1));
        let mut service = IOService::new(TestSelector::default(), ManualTime(now.clone()), FixedDns);
        let handle = service
            .register(ContextEndpointFactory(TestEndpointFactory::new(7)))
            .unwrap();
        let mut ctx = LifecycleContext::default();
        assert!(matches!(
            service.poll(&mut ctx).unwrap().next(),
            Some(IOServiceEvent::Connected { handle: h }) if h == handle
        ));
        assert_eq!(ctx.created, 1);

        // Context can keep an expired endpoint for another TTL.
        now.set(2_000_000_002);
        let events: IOServiceEvents<'_, ContextEndpointFactory, FixedDns> = service.poll(&mut ctx).unwrap();
        assert_eq!(ctx.auto_disconnect_checks, 1);
        assert_eq!(ctx.checked_endpoint, Some(7));
        for event in events {
            let IOServiceEvent::Active(active) = event else {
                panic!("expected deferred endpoint to remain active");
            };
            active
                .try_with(|endpoint| {
                    assert_eq!(endpoint.id, 7);
                    ctx.processed += 1;
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(ctx.processed, 1);
        assert_eq!(ctx.reconnect_checks, 0);

        // Dispatch captures the same context without a service context argument.
        assert_eq!(
            service
                .dispatch(handle, |endpoint, _factory| {
                    ctx.processed += 1;
                    Ok(endpoint.id)
                })
                .unwrap(),
            Some(7)
        );
        assert_eq!(ctx.processed, 2);

        // Skip counts another TTL from the check.
        now.set(4_000_000_002);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 1);
        assert_eq!(ctx.auto_disconnect_checks, 1);

        ctx.decision = AutoDisconnect::Now;
        now.set(4_000_000_003);
        assert!(matches!(
            service.poll(&mut ctx).unwrap().next(),
            Some(IOServiceEvent::Disconnected {
                handle: h,
                reason: DisconnectReason::AutoDisconnect(ttl),
            }) if h == handle && ttl == Duration::from_secs(2)
        ));
        assert_eq!(ctx.auto_disconnect_checks, 2);
        assert_eq!(ctx.reconnect_checks, 1);
        assert!(matches!(
            service.poll(&mut ctx).unwrap().next(),
            Some(IOServiceEvent::Connected { handle: h }) if h == handle
        ));
        assert_eq!(ctx.created, 2);

        // A later application error also consults the same lifecycle context.
        for event in service.poll(&mut ctx).unwrap() {
            if let IOServiceEvent::Active(active) = event {
                ctx.allow_reconnect = false;
                assert!(active.try_with::<()>(|_| Err(io::Error::other("failed"))).is_none());
            }
        }
        assert!(matches!(
            service.poll(&mut ctx),
            Err(IOServiceError::EndpointNotRecreatable {
                handle: h,
                reason: DisconnectReason::IO(_),
            }) if h == handle
        ));
        assert_eq!(ctx.reconnect_checks, 2);
    }

    fn context_service(now: &Rc<Cell<u64>>) -> IOService<TestSelector, ContextEndpointFactory, ManualTime, FixedDns> {
        IOService::new(TestSelector::default(), ManualTime(now.clone()), FixedDns)
    }

    #[test]
    fn defer_asks_again_after_the_delay() {
        let now = Rc::new(Cell::new(1));
        let mut service = context_service(&now);
        let handle = service
            .register(ContextEndpointFactory(TestEndpointFactory::new(1)))
            .unwrap();
        let mut ctx = LifecycleContext {
            decision: AutoDisconnect::Defer(Duration::from_millis(100)),
            ..LifecycleContext::default()
        };
        service.poll(&mut ctx).unwrap().for_each(drop);

        now.set(2_000_000_002);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 1);
        assert_eq!(ctx.auto_disconnect_checks, 1);
        now.set(2_050_000_002);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 1);
        assert_eq!(ctx.auto_disconnect_checks, 1);

        ctx.decision = AutoDisconnect::Now;
        now.set(2_100_000_003);
        assert!(matches!(
            service.poll(&mut ctx).unwrap().next(),
            Some(IOServiceEvent::Disconnected { handle: h, reason: DisconnectReason::AutoDisconnect(_) }) if h == handle
        ));
        assert_eq!(ctx.auto_disconnect_checks, 2);
    }

    #[test]
    fn endpoint_without_ttl_is_never_checked() {
        let now = Rc::new(Cell::new(1));
        let mut service = context_service(&now);
        service
            .register(ContextEndpointFactory(TestEndpointFactory::new(1)))
            .unwrap();
        let mut ctx = LifecycleContext {
            ttl: None,
            decision: AutoDisconnect::Now,
            ..LifecycleContext::default()
        };
        service.poll(&mut ctx).unwrap().for_each(drop);
        assert_eq!(service.next_auto_disconnect_ns, u64::MAX);
        now.set(u64::MAX - 1);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 1);
        assert_eq!(ctx.auto_disconnect_checks, 0);
    }

    #[test]
    fn earliest_expiry_is_refreshed_after_its_endpoint_disconnects() {
        let now = Rc::new(Cell::new(1));
        let mut service = context_service(&now);
        let first = service
            .register(ContextEndpointFactory(TestEndpointFactory::new(1)))
            .unwrap();
        let mut ctx = LifecycleContext::default();
        service.poll(&mut ctx).unwrap().for_each(drop);
        now.set(1_000_000_002);
        ctx.ttl = Some(Duration::from_secs(5));
        service
            .register(ContextEndpointFactory(TestEndpointFactory::new(2)))
            .unwrap();
        service.poll(&mut ctx).unwrap().for_each(drop);
        assert_eq!(service.next_auto_disconnect_ns, 2_000_000_001);

        // The first endpoint fails before its TTL elapses and is not recreated.
        ctx.allow_reconnect = false;
        for event in service.poll(&mut ctx).unwrap() {
            if let IOServiceEvent::Active(active) = event
                && active.handle() == first
            {
                assert!(active.try_with::<()>(|_| Err(io::Error::other("failed"))).is_none());
            }
        }
        assert!(matches!(service.poll(&mut ctx), Err(IOServiceError::EndpointNotRecreatable { .. })));

        now.set(2_000_000_002);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 1);
        assert_eq!(ctx.auto_disconnect_checks, 0);
        assert_eq!(service.next_auto_disconnect_ns, 6_000_000_002);
    }

    #[test]
    fn io_error_is_moved_into_the_disconnect_reason() {
        #[derive(Debug)]
        struct Marker;
        impl std::fmt::Display for Marker {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("marker")
            }
        }
        impl std::error::Error for Marker {}

        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now));
        let handle = service.register(TestEndpointFactory::new(1)).unwrap();
        service.poll(&mut ()).unwrap().for_each(drop);
        for event in service.poll(&mut ()).unwrap() {
            if let IOServiceEvent::Active(active) = event {
                assert!(
                    active
                        .try_with::<()>(|_| Err(io::Error::new(ErrorKind::ConnectionReset, Marker)))
                        .is_none()
                );
            }
        }
        let Some(IOServiceEvent::Disconnected {
            handle: h,
            reason: DisconnectReason::IO(error),
        }) = service.poll(&mut ()).unwrap().next()
        else {
            panic!("expected an I/O disconnect");
        };
        assert_eq!(h, handle);
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
        assert!(error.get_ref().is_some_and(|inner| inner.is::<Marker>()));
    }

    #[test]
    fn deferred_creation_preserves_fifo_and_pending_deregistration() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let mut supplied_handle = None;
        let first = service
            .register_with(|handle| {
                supplied_handle = Some(handle);
                Ok(TestEndpointFactory {
                    defer_create: true,
                    ..TestEndpointFactory::new(1)
                })
            })
            .unwrap();
        assert_eq!(supplied_handle, Some(first));
        let second = service.register(TestEndpointFactory::new(2)).unwrap();
        assert!(
            service
                .dispatch::<_, ()>(first, |_, _| panic!("pending endpoint dispatched"))
                .unwrap()
                .is_none()
        );
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(service.pending().map(|(handle, _)| *handle).collect::<Vec<_>>(), [second, first]);
        // The throttle neither rotates the queue nor invokes a factory again.
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(service.registrations.get(first).unwrap().factory.create_attempts, 1);
        connect_next(&mut service, &now, 1_000_000_002);
        assert_eq!(service.iter().map(|(handle, _, _)| handle).collect::<Vec<_>>(), [second]);
        assert_eq!(service.registrations.values().count(), 2);
        let removed = service.deregister(first).unwrap().unwrap();
        assert_eq!(removed.create_attempts, 1);
        assert_eq!(service.pending().count(), 0);
        assert!(service.deregister(first).unwrap().is_none());
        assert_eq!(service.poll(&mut ()).unwrap().count(), 1);
    }

    #[test]
    fn creation_and_selector_failures_preserve_the_registration() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now));
        let handle = service
            .register(TestEndpointFactory {
                fail_create: true,
                ..TestEndpointFactory::new(1)
            })
            .unwrap();
        assert!(matches!(
            service.poll(&mut ()),
            Err(IOServiceError::IO {
                operation: IOServiceOperation::CreateEndpoint,
                ..
            })
        ));
        assert_eq!(service.pending().next().unwrap().0, &handle);
        service.selector.fail_register = true;
        assert!(matches!(
            service.poll(&mut ()),
            Err(IOServiceError::IO {
                operation: IOServiceOperation::Register,
                ..
            })
        ));
        assert_eq!(service.iter().count(), 0);
        assert_eq!(service.pending().count(), 1);
        service.selector.fail_register = false;
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        service.selector.fail_unregister = true;
        assert!(matches!(
            service.deregister(handle),
            Err(IOServiceError::IO {
                operation: IOServiceOperation::Unregister,
                ..
            })
        ));
        assert_eq!(service.iter().count(), 1);
        assert_eq!(service.poll(&mut ()).unwrap().count(), 1);
        service.selector.fail_unregister = false;
        assert_eq!(service.deregister(handle).unwrap().unwrap().create_attempts, 3);
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
    }

    struct ControlledDns {
        ready: Rc<Cell<bool>>,
        fail_new: Rc<Cell<bool>>,
    }

    struct ControlledQuery(Rc<Cell<bool>>);

    impl DnsResolver for ControlledDns {
        type Query = ControlledQuery;
        fn new_query(&self, _host: impl AsRef<str>, _port: u16) -> io::Result<Self::Query> {
            if self.fail_new.get() {
                return Err(io::Error::other("DNS query creation failed"));
            }
            Ok(ControlledQuery(self.ready.clone()))
        }
    }

    impl DnsQuery for ControlledQuery {
        fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
            if !self.0.get() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Ok([SocketAddr::from(([127, 0, 0, 1], 1234))])
        }
    }

    const RESOLVED: [SocketAddr; 3] = [
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1)), 443),
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)), 443),
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 3)), 443),
    ];

    struct MultiDns(Rc<Cell<usize>>);
    struct MultiQuery;

    impl DnsResolver for MultiDns {
        type Query = MultiQuery;

        fn new_query(&self, _host: impl AsRef<str>, _port: u16) -> io::Result<Self::Query> {
            self.0.set(self.0.get() + 1);
            Ok(MultiQuery)
        }
    }

    impl DnsQuery for MultiQuery {
        fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
            Ok(RESOLVED)
        }
    }

    struct EmptyDns;
    struct EmptyQuery;

    impl DnsResolver for EmptyDns {
        type Query = EmptyQuery;

        fn new_query(&self, _host: impl AsRef<str>, _port: u16) -> io::Result<Self::Query> {
            Ok(EmptyQuery)
        }
    }

    impl DnsQuery for EmptyQuery {
        fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
            Ok([])
        }
    }

    #[derive(Default)]
    struct SelectionContext {
        choice: Option<usize>,
        offered: Vec<Vec<SocketAddr>>,
    }

    struct SelectingFactory(TestEndpointFactory);

    impl ConnectionInfoProvider for SelectingFactory {
        fn connection_info(&self) -> &crate::stream::ConnectionInfo {
            self.0.connection_info()
        }
    }

    impl EndpointFactory for SelectingFactory {
        type Endpoint = TestEndpoint;
        type Context = SelectionContext;

        fn select_address(&mut self, addrs: &[SocketAddr], ctx: &mut Self::Context) -> Option<SocketAddr> {
            ctx.offered.push(addrs.to_vec());
            ctx.choice.map(|index| addrs[index])
        }

        fn create_endpoint(
            &mut self,
            addr: SocketAddr,
            _ctx: &mut Self::Context,
        ) -> io::Result<Option<Self::Endpoint>> {
            self.0.create_endpoint(addr, &mut ())
        }
    }

    #[test]
    fn default_selection_connects_to_the_first_resolved_address() {
        let now = Rc::new(Cell::new(1));
        let mut service = IOService::new(TestSelector::default(), ManualTime(now), MultiDns(Rc::default()));
        let handle = service.register(TestEndpointFactory::new(1)).unwrap();
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        let (_, _, factory) = service.iter().next().unwrap();
        assert_eq!(factory.connected_addr, Some(RESOLVED[0]));
    }

    #[test]
    fn factory_selects_from_every_resolved_address() {
        let now = Rc::new(Cell::new(1));
        let mut service = IOService::new(TestSelector::default(), ManualTime(now), MultiDns(Rc::default()));
        let handle = service.register(SelectingFactory(TestEndpointFactory::new(1))).unwrap();
        let mut ctx = SelectionContext {
            choice: Some(2),
            ..SelectionContext::default()
        };
        assert!(
            matches!(service.poll(&mut ctx).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        assert_eq!(ctx.offered, [RESOLVED.to_vec()]);
        let (_, _, factory) = service.iter().next().unwrap();
        assert_eq!(factory.0.connected_addr, Some(RESOLVED[2]));
    }

    #[test]
    fn declined_selection_defers_and_resolves_again() {
        let now = Rc::new(Cell::new(1));
        let queries = Rc::new(Cell::new(0));
        let mut service = IOService::new(TestSelector::default(), ManualTime(now.clone()), MultiDns(queries.clone()));
        let handle = service.register(SelectingFactory(TestEndpointFactory::new(1))).unwrap();
        let mut ctx = SelectionContext::default();

        assert_eq!(service.poll(&mut ctx).unwrap().count(), 0);
        assert_eq!(ctx.offered.len(), 1);
        assert_eq!(service.pending().next().unwrap().1.0.create_attempts, 0);
        assert_eq!(queries.get(), 2, "a declined selection starts a new DNS query");

        // The next attempt waits for the creation throttle, then offers the fresh result.
        ctx.choice = Some(1);
        assert_eq!(service.poll(&mut ctx).unwrap().count(), 0);
        assert_eq!(ctx.offered.len(), 1);
        now.set(1 + ENDPOINT_CREATION_THROTTLE_NS + 1);
        assert!(
            matches!(service.poll(&mut ctx).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        assert_eq!(ctx.offered.len(), 2);
        let (_, _, factory) = service.iter().next().unwrap();
        assert_eq!(factory.0.connected_addr, Some(RESOLVED[1]));
    }

    /// Fails the first `failures` queries, leaves the next ones pending while `ready` is false, then
    /// resolves to 127.0.0.1:1234.
    struct FlakyDns {
        failures: Rc<Cell<usize>>,
        ready: Rc<Cell<bool>>,
        queries: Rc<Cell<usize>>,
    }

    struct FlakyQuery {
        fail: bool,
        ready: Rc<Cell<bool>>,
    }

    impl DnsResolver for FlakyDns {
        type Query = FlakyQuery;

        fn new_query(&self, _host: impl AsRef<str>, _port: u16) -> io::Result<Self::Query> {
            self.queries.set(self.queries.get() + 1);
            let fail = self.failures.get() > 0;
            self.failures.set(self.failures.get().saturating_sub(1));
            Ok(FlakyQuery {
                fail,
                ready: self.ready.clone(),
            })
        }
    }

    impl DnsQuery for FlakyQuery {
        fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
            if self.fail {
                return Err(io::Error::new(ErrorKind::NotFound, "lookup failed"));
            }
            if !self.ready.get() {
                return Err(ErrorKind::WouldBlock.into());
            }
            Ok([SocketAddr::from(([127, 0, 0, 1], 1234))])
        }
    }

    type FlakyService = IOService<TestSelector, TestEndpointFactory, ManualTime, FlakyDns>;

    fn flaky_service(
        now: &Rc<Cell<u64>>,
        failures: usize,
        ready: bool,
    ) -> (FlakyService, Rc<Cell<usize>>, Rc<Cell<bool>>) {
        let queries = Rc::new(Cell::new(0));
        let ready = Rc::new(Cell::new(ready));
        let dns = FlakyDns {
            failures: Rc::new(Cell::new(failures)),
            ready: ready.clone(),
            queries: queries.clone(),
        };
        (IOService::new(TestSelector::default(), ManualTime(now.clone()), dns), queries, ready)
    }

    #[test]
    fn failed_resolution_is_retried_with_a_new_query() {
        let now = Rc::new(Cell::new(1));
        let (mut service, queries, _) = flaky_service(&now, 2, true);
        let handle = service.register(TestEndpointFactory::new(1)).unwrap();
        assert_eq!(queries.get(), 1);

        // Each failure replaces the query and waits for the creation throttle.
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(queries.get(), 2);
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(queries.get(), 2);
        now.set(1_000_000_002);
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(queries.get(), 3);
        assert_eq!(service.pending().next().unwrap().1.create_attempts, 0);

        now.set(2_000_000_003);
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        assert_eq!(queries.get(), 3);
    }

    #[test]
    fn timed_out_resolution_is_retried_with_a_new_query() {
        let now = Rc::new(Cell::new(1));
        let (service, queries, ready) = flaky_service(&now, 0, false);
        let mut service = service.with_dns_query_timeout(Duration::from_secs(5));
        let handle = service.register(TestEndpointFactory::new(1)).unwrap();
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(queries.get(), 1);

        now.set(5_000_000_002);
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(queries.get(), 2);

        // The new query's timeout starts when it was created.
        ready.set(true);
        now.set(6_000_000_003);
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        assert_eq!(queries.get(), 2);
    }

    #[test]
    fn empty_resolution_is_retried() {
        let now = Rc::new(Cell::new(1));
        let mut service = IOService::new(TestSelector::default(), ManualTime(now), EmptyDns);
        service.register(TestEndpointFactory::new(1)).unwrap();
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(service.pending().next().unwrap().1.create_attempts, 0);
    }

    #[test]
    fn pending_dns_and_failed_reconnect_keep_factory_and_connection_identity() {
        let now = Rc::new(Cell::new(1));
        let ready = Rc::new(Cell::new(false));
        let fail_new = Rc::new(Cell::new(false));
        let mut service = IOService::new(
            TestSelector::default(),
            ManualTime(now.clone()),
            ControlledDns {
                ready: ready.clone(),
                fail_new: fail_new.clone(),
            },
        );
        let handle = service.register(TestEndpointFactory::new(1)).unwrap();
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
        assert_eq!(service.pending().next().unwrap().1.create_attempts, 0);
        ready.set(true);
        now.set(1_000_000_002);
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        let old_token = service.selector.tokens[0];
        for event in service.poll(&mut ()).unwrap() {
            if let IOServiceEvent::Active(active) = event {
                assert!(active.try_with::<()>(|_| Err(io::Error::other("disconnect"))).is_none());
            }
        }
        fail_new.set(true);
        assert!(matches!(
            service.poll(&mut ()),
            Err(IOServiceError::IO {
                operation: IOServiceOperation::Resolve,
                ..
            })
        ));
        assert_eq!(service.selector.tokens, [old_token]);
        assert!(
            service
                .registrations
                .get(handle)
                .unwrap()
                .active()
                .unwrap()
                .pending_disconnect
                .is_some()
        );
        fail_new.set(false);
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Disconnected { handle: h, .. }) if h == handle)
        );
        assert!(service.registrations.get_active_mut(old_token).is_none());
        assert_eq!(service.pending().next().unwrap().1.create_attempts, 1);
        now.set(2_000_000_003);
        assert!(
            matches!(service.poll(&mut ()).unwrap().next(), Some(IOServiceEvent::Connected { handle: h }) if h == handle)
        );
        let new_token = service.selector.tokens[0];
        assert_ne!(old_token, new_token);
        assert!(service.registrations.get_active_mut(old_token).is_none());
        assert!(service.registrations.get_active_mut(new_token).is_some());
        assert_eq!(service.iter().next().unwrap().2.create_attempts, 2);
        // The selector test double checks old completions against the same registration table.
        assert_eq!(service.poll(&mut ()).unwrap().count(), 1);
    }

    #[test]
    fn poll_visits_every_active_endpoint_once() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        for id in 0..3 {
            service.register(TestEndpointFactory::new(id)).unwrap();
        }

        connect_next(&mut service, &now, 1);
        connect_next(&mut service, &now, 1_000_000_002);
        connect_next(&mut service, &now, 2_000_000_003);

        let events = service
            .poll(&mut ())
            .unwrap()
            .filter_map(|event| match event {
                IOServiceEvent::Active(active) => {
                    Some(active.try_with(|endpoint| Ok(endpoint.id)).unwrap().into_inner())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(events, [0, 1, 2]);
    }

    #[test]
    fn poll_skips_deregistered_slots() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let handles = (0..3)
            .map(|id| service.register(TestEndpointFactory::new(id)).unwrap())
            .collect::<Vec<_>>();

        connect_next(&mut service, &now, 1);
        connect_next(&mut service, &now, 1_000_000_002);
        connect_next(&mut service, &now, 2_000_000_003);

        service.deregister(handles[1]).unwrap();
        let events = service
            .poll(&mut ())
            .unwrap()
            .filter_map(|event| match event {
                IOServiceEvent::Active(active) => {
                    Some(active.try_with(|endpoint| Ok(endpoint.id)).unwrap().into_inner())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(events, [0, 2]);
    }

    #[test]
    fn recreatable_endpoint_error_is_consumed_and_emits_disconnected_event() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let handle = service.register(TestEndpointFactory::new(7)).unwrap();
        connect_next(&mut service, &now, 1);

        let mut events = service.poll(&mut ()).unwrap();
        let active = events
            .find_map(|event| match event {
                IOServiceEvent::Active(active) => Some(active),
                _ => None,
            })
            .expect("active endpoint");
        assert!(
            active
                .try_with::<()>(|_| Err(io::Error::new(ErrorKind::UnexpectedEof, "peer closed")))
                .is_none()
        );
        drop(events);

        let event = service.poll(&mut ()).unwrap().next().unwrap();
        match event {
            IOServiceEvent::Disconnected {
                handle: event_handle,
                reason: DisconnectReason::IO(source),
            } => {
                assert_eq!(event_handle, handle);
                assert_eq!(source.kind(), ErrorKind::UnexpectedEof);
                assert_eq!(source.to_string(), "peer closed");
            }
            _ => panic!("expected disconnected event"),
        }
        now.set(1_000_000_002);
        assert!(matches!(
            service.poll(&mut ()).unwrap().next(),
            Some(IOServiceEvent::Connected { handle: event_handle }) if event_handle == handle
        ));
    }

    #[test]
    fn returns_error_when_disconnected_endpoint_declines_recreation() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let handle = service.register(TestEndpointFactory::terminal(7)).unwrap();
        connect_next(&mut service, &now, 1);

        let mut events = service.poll(&mut ()).unwrap();
        let active = events
            .find_map(|event| match event {
                IOServiceEvent::Active(active) => Some(active),
                _ => None,
            })
            .expect("active endpoint");
        assert!(
            active
                .try_with::<()>(|endpoint| {
                    assert!(endpoint.fail);
                    Err(io::Error::new(ErrorKind::ConnectionReset, "test disconnect"))
                })
                .is_none()
        );
        drop(events);

        let error = match service.poll(&mut ()) {
            Err(error) => error,
            Ok(_) => panic!("expected terminal endpoint error"),
        };
        match error {
            IOServiceError::EndpointNotRecreatable {
                handle: error_handle,
                reason: DisconnectReason::IO(source),
            } => {
                assert_eq!(error_handle, handle);
                assert_eq!(source.kind(), ErrorKind::ConnectionReset);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(service.iter().count(), 0);
    }

    #[test]
    fn should_look_hosts_up_for_the_application_with_its_resolver() {
        let service = service(ManualTime(Rc::new(Cell::new(1))));
        let mut query = service.dns_resolver().new_query("example.com", 443).unwrap();
        let addrs: Vec<SocketAddr> = query.poll().unwrap().into_iter().collect();
        assert_eq!(addrs, [SocketAddr::from(([127, 0, 0, 1], 1234))]);
    }

    #[test]
    fn iteration_skips_an_endpoint_queued_for_disconnect() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let failing = service.register(TestEndpointFactory::new(1)).unwrap();
        let healthy = service.register(TestEndpointFactory::new(2)).unwrap();
        connect_next(&mut service, &now, 1);
        connect_next(&mut service, &now, 1_000_000_002);

        for event in service.poll(&mut ()).unwrap() {
            if let IOServiceEvent::Active(active) = event
                && active.handle() == failing
            {
                assert!(active.try_with::<()>(|_| Err(io::Error::other("failed"))).is_none());
            }
        }

        assert_eq!(service.iter().map(|(handle, _, _)| handle).collect::<Vec<_>>(), [healthy]);
        assert_eq!(service.iter_mut().map(|(handle, _, _)| handle).collect::<Vec<_>>(), [healthy]);
        assert!(matches!(
            service.poll(&mut ()).unwrap().next(),
            Some(IOServiceEvent::Disconnected { handle, .. }) if handle == failing
        ));
    }

    #[test]
    fn deregister_clears_a_queued_disconnect() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let handle = service.register(TestEndpointFactory::terminal(7)).unwrap();
        connect_next(&mut service, &now, 1);

        let mut events = service.poll(&mut ()).unwrap();
        let active = events
            .find_map(|event| match event {
                IOServiceEvent::Active(active) => Some(active),
                _ => None,
            })
            .expect("active endpoint");
        assert!(
            active
                .try_with::<()>(|_| Err(io::Error::other("test disconnect")))
                .is_none()
        );
        drop(events);
        let mut dispatched = false;
        assert!(
            service
                .dispatch(handle, |_, _| {
                    dispatched = true;
                    Ok(())
                })
                .unwrap()
                .is_none()
        );
        assert!(!dispatched);
        assert!(service.deregister(handle).unwrap().is_some());
        assert_eq!(service.poll(&mut ()).unwrap().count(), 0);
    }

    #[test]
    fn iterator_error_starts_the_reconnect_lifecycle() {
        let now = Rc::new(Cell::new(1));
        let mut service = service(ManualTime(now.clone()));
        let handle = service.register(TestEndpointFactory::new(7)).unwrap();
        connect_next(&mut service, &now, 1);

        let mut events = service.poll(&mut ()).unwrap();
        let active = events
            .find_map(|event| match event {
                IOServiceEvent::Active(active) => Some(active),
                _ => None,
            })
            .expect("active endpoint");
        let mut output = active
            .try_with(|_| {
                Ok([
                    Ok(7),
                    Err(io::Error::new(ErrorKind::ConnectionAborted, "batch failed")),
                    Ok(8),
                ]
                .into_iter())
            })
            .unwrap();
        assert_eq!(output.next(), Some(7));
        assert_eq!(output.next(), None);
        assert_eq!(output.next(), None);
        drop(output);
        drop(events);

        now.set(2_000_000_002);
        let events = service.poll(&mut ()).unwrap().collect::<Vec<_>>();
        assert_eq!(events.len(), 1);
        let disconnected = events.into_iter().find_map(|event| match event {
            IOServiceEvent::Disconnected {
                handle: event_handle,
                reason: DisconnectReason::IO(source),
            } => Some((event_handle, source.kind())),
            IOServiceEvent::Connected { .. } | IOServiceEvent::Active(_) => {
                panic!("an endpoint must produce at most one event per service poll")
            }
            IOServiceEvent::Disconnected { .. } => None,
        });
        assert_eq!(disconnected, Some((handle, ErrorKind::ConnectionAborted)));
        assert!(service.poll(&mut ()).unwrap().any(
            |event| matches!(event, IOServiceEvent::Connected { handle: event_handle } if event_handle == handle)
        ));
    }
}
