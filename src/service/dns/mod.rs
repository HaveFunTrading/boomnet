//! Minimal DNS resolving abstractions with both blocking and async implementations.
//!
//! ## Examples
//! Blocking resolver.
//! ```no_run
//! use std::io;
//! use boomnet::service::dns::{DnsQuery, DnsResolver, BlockingDnsResolver};
//!
//! fn main() -> io::Result<()> {
//!     let mut r = BlockingDnsResolver;
//!     let mut q = r.new_query("example.com", 80)?;
//!     let addrs = q.poll()?; // resolves on first call
//!     for addr in addrs { println!("{addr}"); }
//!     Ok(())
//! }
//! ```
//!
//! Asynchronous resolver. Will perform resolution on a background thread, keeping IPv4 addresses
//! only.
//!```no_run
//! use std::io::{self, ErrorKind};
//! use boomnet::service::dns::{DnsQuery, DnsResolver, AsyncDnsResolver};
//!
//! fn main() -> io::Result<()> {
//!     let mut r = AsyncDnsResolver::new()?;
//!     let mut q = r.new_query("example.com", 80)?;
//!     loop {
//!         match q.poll() {
//!             Ok(addrs) => { for a in addrs { println!("{a}"); } break; }
//!             Err(e) if e.kind() == ErrorKind::WouldBlock => { /* try again later */ }
//!             Err(e) => return Err(e),
//!         }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! Caller-driven asynchronous resolver. This requires the `c-ares` feature and
//! performs DNS I/O on the thread calling [`DnsQuery::poll`].
//! ```no_run
//! # #[cfg(feature = "c-ares")]
//! # {
//! use std::io::{self, ErrorKind};
//! use boomnet::service::dns::{CaresDnsResolver, DnsQuery, DnsResolver};
//!
//! fn main() -> io::Result<()> {
//!     let r = CaresDnsResolver::new();
//!     let mut q = r.new_query("example.com", 80)?;
//!     loop {
//!         match q.poll() {
//!             Ok(addrs) => { for a in addrs { println!("{a}"); } break; }
//!             Err(e) if e.kind() == ErrorKind::WouldBlock => { /* try again later */ }
//!             Err(e) => return Err(e),
//!         }
//!     }
//!     Ok(())
//! }
//! # }
//! ```

use core_affinity::CoreId;
use log::info;
use smallstr::SmallString;
use smallvec::SmallVec;
use std::fmt::{Display, Formatter};
use std::io::ErrorKind;
use std::marker::PhantomData;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::{io, thread};

#[cfg(feature = "c-ares")]
mod cares;
#[cfg(feature = "c-ares")]
pub use cares::{CaresDnsQuery, CaresDnsResolver};

pub(crate) const MAX_ADDRS_PER_QUERY: usize = 32;
const MAX_HOSTNAME_LEN_BEFORE_SPILL: usize = 64;
/// Queries an [`AsyncDnsResolver`] can have in flight before it allocates for another.
const ASYNC_QUERY_SLOTS: usize = 32;

type Addrs = SmallVec<[SocketAddr; MAX_ADDRS_PER_QUERY]>;

/// Return a completed query's outcome again. Errors are rebuilt from their kind and message.
fn replay(outcome: &io::Result<Addrs>) -> io::Result<Addrs> {
    match outcome {
        Ok(addrs) => Ok(addrs.clone()),
        Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
    }
}

fn lookup(host: &str, port: u16) -> io::Result<Addrs> {
    Ok((host, port).to_socket_addrs()?.take(MAX_ADDRS_PER_QUERY).collect())
}

/// Look `host` up keeping only its IPv4 addresses, in the order the system resolver returned them.
/// A host with addresses but none of them IPv4 fails with [`ErrorKind::NotFound`].
fn lookup_ipv4(host: &str, port: u16) -> io::Result<Addrs> {
    let addrs: Addrs = (host, port)
        .to_socket_addrs()?
        .filter(SocketAddr::is_ipv4)
        .take(MAX_ADDRS_PER_QUERY)
        .collect();
    if addrs.is_empty() {
        return Err(io::Error::new(ErrorKind::NotFound, format!("{host} has no IPv4 address")));
    }
    Ok(addrs)
}

/// A resolver capable of creating DNS queries.
///
/// Implementors return a [`DnsQuery`] that can be polled for results.
/// The `host` is a UTF-8 hostname (no port), and `port` is appended
/// to form the socket addresses.
pub trait DnsResolver {
    /// The concrete query type produced by this resolver.
    type Query: DnsQuery;

    /// Start a new DNS lookup for `host:port`.
    fn new_query(&self, host: impl AsRef<str>, port: u16) -> io::Result<Self::Query>;
}

/// A DNS query that yields one or more `SocketAddr`s.
///
/// Returns an iterator of resolved addresses when ready.
pub trait DnsQuery {
    /// Try to obtain resolved addresses. If `Err(WouldBlock)` is returned it means the result
    /// is not ready and the user should call `poll` again.
    ///
    /// Any other result is final: later calls return the same addresses or an error of the same
    /// kind and message. Start a new query to retry a failed lookup.
    fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>>;
}

/// Blocking DNS resolver.
pub struct BlockingDnsResolver;

impl DnsResolver for BlockingDnsResolver {
    type Query = BlockingDnsQuery;

    fn new_query(&self, host: impl AsRef<str>, port: u16) -> io::Result<Self::Query> {
        Ok(BlockingDnsQuery {
            host: host.as_ref().into(),
            port,
            outcome: None,
        })
    }
}

/// A blocking DNS query. The first [`DnsQuery::poll`] performs the lookup on the calling thread.
pub struct BlockingDnsQuery {
    host: SmallString<[u8; MAX_HOSTNAME_LEN_BEFORE_SPILL]>,
    port: u16,
    outcome: Option<io::Result<Addrs>>,
}

impl Display for BlockingDnsQuery {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl DnsQuery for BlockingDnsQuery {
    fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
        replay(self.outcome.get_or_insert_with(|| lookup(&self.host, self.port)))
    }
}

/// No CPU affinity for the async worker (type-state marker).
pub struct NoAffinity;
/// Select CPU by index from the available core set (type-state marker).
pub struct AffinityCpuIndex;
/// Select CPU by explicit `CoreId` (type-state marker).
pub struct AffinityCpuId;

/// Affinity behavior for the async worker thread.
///
/// Implemented by the provided marker types. Users typically configure
/// affinity through [`AsyncDnsResolverConfig`] helpers instead of
/// implementing this trait directly.
pub trait AffinityConfig {
    fn get_core_id<S>(cfg: &AsyncDnsResolverConfig<S>, cpu_set: Vec<CoreId>) -> Option<CoreId>;
}

/// Configuration for [`AsyncDnsResolver`] using type-state to guide CPU affinity.
#[derive(Debug)]
pub struct AsyncDnsResolverConfig<S> {
    affinity_cpu_index: Option<usize>,
    affinity_cpu_id: Option<CoreId>,
    state: PhantomData<S>,
}

impl AsyncDnsResolverConfig<NoAffinity> {
    /// Create a config with no CPU affinity.
    pub fn new() -> AsyncDnsResolverConfig<NoAffinity> {
        AsyncDnsResolverConfig {
            affinity_cpu_index: None,
            affinity_cpu_id: None,
            state: PhantomData,
        }
    }
}

impl Default for AsyncDnsResolverConfig<NoAffinity> {
    fn default() -> AsyncDnsResolverConfig<NoAffinity> {
        AsyncDnsResolverConfig::new()
    }
}

impl<S: AffinityConfig> AsyncDnsResolverConfig<S> {
    /// Resolve the worker's `CoreId` from a discovered CPU set using the selected affinity policy.
    pub fn get_core_id(&self, cpu_set: Vec<CoreId>) -> Option<CoreId> {
        S::get_core_id(self, cpu_set)
    }
}

impl AsyncDnsResolverConfig<NoAffinity> {
    /// Pin the async worker to the `cpu_index`-th core.
    pub fn with_cpu_index(self, cpu_index: usize) -> AsyncDnsResolverConfig<AffinityCpuIndex> {
        AsyncDnsResolverConfig {
            affinity_cpu_index: Some(cpu_index),
            affinity_cpu_id: None,
            state: PhantomData,
        }
    }

    /// Pin the async worker to a specific CPU by numeric id.
    pub fn with_cpu_id(self, cpu_id: usize) -> AsyncDnsResolverConfig<AffinityCpuId> {
        AsyncDnsResolverConfig {
            affinity_cpu_index: None,
            affinity_cpu_id: Some(CoreId { id: cpu_id }),
            state: PhantomData,
        }
    }
}

impl AffinityConfig for NoAffinity {
    fn get_core_id<S>(_cfg: &AsyncDnsResolverConfig<S>, _cpu_set: Vec<CoreId>) -> Option<CoreId> {
        None
    }
}

impl AffinityConfig for AffinityCpuId {
    fn get_core_id<S>(cfg: &AsyncDnsResolverConfig<S>, cpu_set: Vec<CoreId>) -> Option<CoreId> {
        assert!(cpu_set.contains(cfg.affinity_cpu_id.as_ref()?), "core id not present in the available cpu set");
        cfg.affinity_cpu_id
    }
}

impl AffinityConfig for AffinityCpuIndex {
    fn get_core_id<S>(cfg: &AsyncDnsResolverConfig<S>, cpu_set: Vec<CoreId>) -> Option<CoreId> {
        Some(cpu_set[cfg.affinity_cpu_index?])
    }
}

/// Async DNS resolver with an internal worker thread.
///
/// The worker optionally pins to a chosen CPU core (see [`AsyncDnsResolverConfig`]); without
/// one it inherits the CPU affinity of the thread creating the resolver. Queries are
/// non-blocking: call `poll()` until results are available. It keeps
/// IPv4 addresses only, in the order the system resolver returned them.
///
/// Starting, polling and dropping a query allocate nothing on the calling thread: requests go
/// over a bounded channel and answers come back in slots allocated with the resolver and reused.
/// Only with more than 32 queries in flight does a new one allocate its own slot.
pub struct AsyncDnsResolver {
    requests: std::sync::mpsc::SyncSender<DnsRequest>,
    /// Free while the resolver alone holds them: no query polls them and no lookup answers in them.
    slots: Box<[Arc<Slot>]>,
    _handle: JoinHandle<()>,
}

impl AsyncDnsResolver {
    /// Create an async resolver with default configuration (no CPU affinity).
    pub fn new() -> io::Result<Self> {
        Self::new_with_config(Default::default())
    }

    /// Create an async resolver using the provided configuration.
    pub fn new_with_config<S: AffinityConfig>(cfg: AsyncDnsResolverConfig<S>) -> io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(256);
        let cpu_set =
            core_affinity::get_core_ids().ok_or_else(|| io::Error::other("unable to retrieve available cpu set"))?;
        let core_id = cfg.get_core_id(cpu_set);
        let handle = DnsWorker::start_on_thread(rx, core_id)?;
        Ok(AsyncDnsResolver {
            requests: tx,
            slots: (0..ASYNC_QUERY_SLOTS).map(|_| Arc::new(Slot::default())).collect(),
            _handle: handle,
        })
    }

    /// A slot no query or lookup holds, emptied of any answer to an abandoned query.
    fn free_slot(&self) -> Arc<Slot> {
        let slot = self
            .slots
            .iter()
            .find(|slot| Arc::strong_count(slot) == 1)
            .cloned()
            .unwrap_or_else(|| Arc::new(Slot::default()));
        slot.lock().take();
        slot
    }
}

impl DnsResolver for AsyncDnsResolver {
    type Query = AsyncDnsQuery;

    fn new_query(&self, host: impl AsRef<str>, port: u16) -> io::Result<Self::Query> {
        let slot = self.free_slot();
        let request = DnsRequest {
            answer: Answer(Some(slot.clone())),
            host: host.as_ref().into(),
            port,
        };
        self.requests.try_send(request).map_err(io::Error::other)?;
        Ok(AsyncDnsQuery::new(host, port, slot))
    }
}

/// Where the worker leaves one query's outcome.
#[derive(Default)]
struct Slot(Mutex<Option<io::Result<Addrs>>>);

impl Slot {
    /// Only ever held briefly, so a poisoned lock still holds a consistent outcome.
    fn lock(&self) -> MutexGuard<'_, Option<io::Result<Addrs>>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The outcome, once the worker has left it; `None` also while the worker is leaving it.
    fn try_take(&self) -> Option<io::Result<Addrs>> {
        match self.0.try_lock() {
            Ok(mut outcome) => outcome.take(),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().take(),
        }
    }
}

/// The worker's hold on a query's slot. Dropped unanswered, when the worker stops or the request
/// was never sent, it leaves an error so the query does not wait forever.
struct Answer(Option<Arc<Slot>>);

impl Answer {
    fn send(mut self, outcome: io::Result<Addrs>) {
        if let Some(slot) = self.0.take() {
            *slot.lock() = Some(outcome);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            *slot.lock() = Some(Err(io::Error::other("dns worker stopped without a result")));
        }
    }
}

/// A non-blocking DNS query produced by [`AsyncDnsResolver`].
///
/// Use [`DnsQuery::poll`] repeatedly; it returns `Err(WouldBlock)` until results are ready.
pub struct AsyncDnsQuery {
    host: SmallString<[u8; MAX_HOSTNAME_LEN_BEFORE_SPILL]>,
    port: u16,
    slot: Arc<Slot>,
    outcome: Option<io::Result<Addrs>>,
}

impl AsyncDnsQuery {
    fn new(host: impl AsRef<str>, port: u16, slot: Arc<Slot>) -> Self {
        Self {
            host: host.as_ref().into(),
            port,
            slot,
            outcome: None,
        }
    }
}

impl Display for AsyncDnsQuery {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl DnsQuery for AsyncDnsQuery {
    fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
        if let Some(outcome) = &self.outcome {
            return replay(outcome);
        }
        let Some(outcome) = self.slot.try_take() else {
            return Err(ErrorKind::WouldBlock.into());
        };
        replay(self.outcome.insert(outcome))
    }
}

struct DnsWorker;

impl DnsWorker {
    fn start_on_thread(
        requests: std::sync::mpsc::Receiver<DnsRequest>,
        core_id: Option<CoreId>,
    ) -> io::Result<JoinHandle<()>> {
        let builder = thread::Builder::new().name("dns-worker".to_owned());
        builder.spawn(move || {
            if let Some(core_id) = core_id {
                core_affinity::set_for_current(core_id);
                info!("successfully pinned current thread to core {}", core_id.id);
            }
            // Runs until the resolver, and with it the request sender, is dropped. The query may
            // have been dropped while the lookup ran; its slot is emptied when next used.
            for request in requests {
                let outcome = lookup_ipv4(&request.host, request.port);
                request.answer.send(outcome);
            }
        })
    }
}

struct DnsRequest {
    answer: Answer,
    host: SmallString<[u8; MAX_HOSTNAME_LEN_BEFORE_SPILL]>,
    port: u16,
}

impl Display for DnsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

#[cfg(test)]
mod tests {
    use crate::service::dns::{AsyncDnsResolver, BlockingDnsResolver, DnsQuery, DnsResolver};
    use std::io::{self, ErrorKind};
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};

    fn wait<Q: DnsQuery>(query: &mut Q) -> io::Result<Vec<SocketAddr>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match query.poll() {
                Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => return result.map(|addrs| addrs.into_iter().collect()),
            }
        }
    }

    #[test]
    fn blocking_failure_is_returned_and_repeated() {
        let mut query = BlockingDnsResolver.new_query("", 443).unwrap();
        let first = wait(&mut query).unwrap_err();
        let second = wait(&mut query).unwrap_err();
        assert_eq!((first.kind(), first.to_string()), (second.kind(), second.to_string()));
    }

    #[test]
    fn async_resolves_ipv4_only() {
        let resolver = AsyncDnsResolver::new().unwrap();
        let mut query = resolver.new_query("localhost", 443).unwrap();
        let addrs = wait(&mut query).unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|addr| addr.is_ipv4() && addr.port() == 443), "{addrs:?}");

        let mut query = resolver.new_query("::1", 443).unwrap();
        assert_eq!(wait(&mut query).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn async_worker_survives_failed_and_dropped_queries() {
        let resolver = AsyncDnsResolver::new().unwrap();
        let mut failed = resolver.new_query("", 443).unwrap();
        let first = wait(&mut failed).unwrap_err();
        assert_ne!(first.kind(), ErrorKind::WouldBlock);
        assert_eq!(wait(&mut failed).unwrap_err().to_string(), first.to_string());
        drop(resolver.new_query("127.0.0.2", 443).unwrap());
        let mut query = resolver.new_query("127.0.0.1", 443).unwrap();
        assert_eq!(wait(&mut query).unwrap(), ["127.0.0.1:443".parse().unwrap()]);
    }

    #[test]
    fn async_slots_are_reused_without_stale_answers() {
        let resolver = AsyncDnsResolver::new().unwrap();
        // abandon queries in every slot, some answered after they were dropped
        for last in 0..80u8 {
            drop(resolver.new_query(format!("127.0.1.{last}"), 443).unwrap());
        }
        for last in 0..80u8 {
            let mut query = resolver.new_query(format!("127.0.2.{last}"), 443).unwrap();
            let expected: SocketAddr = format!("127.0.2.{last}:443").parse().unwrap();
            assert_eq!(wait(&mut query).unwrap(), [expected]);
        }
    }

    #[test]
    fn async_queries_beyond_the_slots_still_resolve() {
        let resolver = AsyncDnsResolver::new().unwrap();
        let mut queries: Vec<_> = (0..(super::ASYNC_QUERY_SLOTS + 8) as u8)
            .map(|last| (last, resolver.new_query(format!("127.0.3.{last}"), 443).unwrap()))
            .collect();
        for (last, query) in &mut queries {
            let expected: SocketAddr = format!("127.0.3.{last}:443").parse().unwrap();
            assert_eq!(wait(query).unwrap(), [expected]);
        }
    }

    #[test]
    #[ignore]
    fn should_resolve_blocking() {
        let resolver = BlockingDnsResolver;
        let mut query = resolver.new_query("fstream.binance.com", 443).unwrap();
        let addrs = query.poll().unwrap().into_iter().collect::<Vec<_>>();
        println!("{:#?}", addrs);
    }

    #[test]
    #[ignore]
    fn should_resolve_async() {
        let resolver = AsyncDnsResolver::new().unwrap();
        let mut query = resolver.new_query("fstream.binance.com", 443).unwrap();
        loop {
            match query.poll() {
                Ok(addrs) => {
                    println!("{:#?}", addrs.into_iter().collect::<Vec<_>>());
                    break;
                }
                Err(err) => if err.kind() == ErrorKind::WouldBlock {},
            }
        }
    }
}
