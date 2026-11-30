use super::{Addrs, DnsQuery, DnsResolver, MAX_ADDRS_PER_QUERY, MAX_HOSTNAME_LEN_BEFORE_SPILL, replay};
use c_ares::{AddrInfoFlags, AddrInfoHints, AddressFamily, FdEventFlags, FdEvents, ProcessFlags};
use smallstr::SmallString;
use smallvec::SmallVec;
use std::fmt::{Display, Formatter};
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, TryRecvError};

/// Most sockets `c-ares` reports through [`c_ares::Channel::sockets`].
const MAX_SOCKETS: usize = 16;

/// Caller-driven asynchronous DNS resolver backed by `c-ares`.
///
/// Each query owns its resolver channel and performs non-blocking DNS I/O when
/// [`DnsQuery::poll`] is called. No worker or event-loop thread is created.
///
/// Queries ask for IPv4 addresses only and keep them in the order the DNS server returned them.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaresDnsResolver;

impl CaresDnsResolver {
    /// Create a caller-driven resolver.
    pub const fn new() -> Self {
        Self
    }
}

impl DnsResolver for CaresDnsResolver {
    type Query = CaresDnsQuery;

    fn new_query(&self, host: impl AsRef<str>, port: u16) -> io::Result<Self::Query> {
        CaresDnsQuery::new(host, port)
    }
}

/// A caller-driven, non-blocking DNS query produced by [`CaresDnsResolver`].
///
/// Calling [`DnsQuery::poll`] checks the DNS sockets without waiting and lets
/// `c-ares` process any ready I/O or expired timeouts.
pub struct CaresDnsQuery {
    channel: c_ares::Channel,
    response: Receiver<io::Result<Addrs>>,
    outcome: Option<io::Result<Addrs>>,
    host: SmallString<[u8; MAX_HOSTNAME_LEN_BEFORE_SPILL]>,
    port: u16,
}

impl CaresDnsQuery {
    fn new(host: impl AsRef<str>, port: u16) -> io::Result<Self> {
        let host: SmallString<[u8; MAX_HOSTNAME_LEN_BEFORE_SPILL]> = host.as_ref().into();
        let mut channel = c_ares::Channel::new().map_err(cares_error)?;
        let (response_tx, response) = std::sync::mpsc::sync_channel(1);
        let mut service_buffer = itoa::Buffer::new();
        let service = service_buffer.format(port);
        // IPv4 only: endpoints bind IPv4 interfaces. NOSORT keeps the server's order and skips
        // the RFC 6724 sort, which connects a UDP socket per address; the factory picks the address.
        let hints = AddrInfoHints {
            flags: AddrInfoFlags::NUMERICSERV | AddrInfoFlags::NOSORT,
            family: Some(AddressFamily::INET),
            ..Default::default()
        };

        channel.get_addrinfo(&host, Some(service), &hints, move |result| {
            let result = result.map_err(cares_error).map(|result| {
                result
                    .nodes()
                    .filter_map(|node| node.socket_addr())
                    .take(MAX_ADDRS_PER_QUERY)
                    .collect()
            });
            let _ = response_tx.try_send(result);
        });

        Ok(Self {
            channel,
            response,
            outcome: None,
            host,
            port,
        })
    }

    fn try_response(&mut self) -> Option<io::Result<Addrs>> {
        match self.response.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(io::Error::other("c-ares query ended without a result"))),
        }
    }
}

impl Display for CaresDnsQuery {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

impl DnsQuery for CaresDnsQuery {
    fn poll(&mut self) -> io::Result<impl IntoIterator<Item = SocketAddr>> {
        if let Some(outcome) = &self.outcome {
            return replay(outcome);
        }
        // Numeric hosts complete inside get_addrinfo, before the first poll.
        let outcome = match self.try_response() {
            Some(outcome) => outcome,
            None => {
                poll_cares_channel(&mut self.channel)?;
                self.try_response().ok_or(ErrorKind::WouldBlock)?
            }
        };
        replay(self.outcome.insert(outcome))
    }
}

/// Check the channel's sockets without waiting, then let `c-ares` handle the ready ones and any
/// expired timeouts.
fn poll_cares_channel(channel: &mut c_ares::Channel) -> io::Result<()> {
    let mut fds: SmallVec<[libc::pollfd; MAX_SOCKETS]> = channel
        .sockets()
        .iter()
        .map(|(fd, readable, writable)| libc::pollfd {
            fd,
            events: if readable { libc::POLLIN } else { 0 } | if writable { libc::POLLOUT } else { 0 },
            revents: 0,
        })
        .collect();
    if !fds.is_empty() {
        // SAFETY: `fds` is a valid array of `fds.len()` pollfd entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::Interrupted {
                return Err(err);
            }
            fds.clear();
        }
    }
    let events: SmallVec<[FdEvents; MAX_SOCKETS]> = fds
        .iter()
        .filter_map(|fd| {
            let mut flags = FdEventFlags::empty();
            // c-ares reads to discover errors and hangups.
            if fd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                flags |= FdEventFlags::READ;
            }
            if fd.revents & libc::POLLOUT != 0 {
                flags |= FdEventFlags::WRITE;
            }
            (!flags.is_empty()).then(|| FdEvents::new(fd.fd, flags))
        })
        .collect();
    channel.process_fds(&events, ProcessFlags::empty()).map_err(cares_error)
}

fn cares_error(err: c_ares::Error) -> io::Error {
    let kind = match err {
        c_ares::Error::ENODATA | c_ares::Error::ENOTFOUND | c_ares::Error::ENONAME => ErrorKind::NotFound,
        c_ares::Error::ETIMEOUT => ErrorKind::TimedOut,
        c_ares::Error::ECONNREFUSED => ErrorKind::ConnectionRefused,
        _ => ErrorKind::Other,
    };
    io::Error::new(kind, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn should_resolve_numeric_address() {
        let resolver = CaresDnsResolver::new();
        let mut query = resolver.new_query("127.0.0.1", 443).unwrap();
        let addrs = query.poll().unwrap().into_iter().collect::<Vec<_>>();
        assert_eq!(addrs, ["127.0.0.1:443".parse().unwrap()]);
    }

    fn wait(query: &mut CaresDnsQuery) -> io::Result<Vec<SocketAddr>> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match query.poll() {
                Err(err) if err.kind() == ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => return result.map(|addrs| addrs.into_iter().collect()),
            }
        }
    }

    #[test]
    fn should_resolve_ipv4_only() {
        let resolver = CaresDnsResolver::new();
        let addrs = wait(&mut resolver.new_query("localhost", 443).unwrap()).unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|addr| addr.is_ipv4() && addr.port() == 443), "{addrs:?}");
        assert!(wait(&mut resolver.new_query("::1", 443).unwrap()).is_err());
    }

    #[test]
    fn failure_is_returned_and_repeated() {
        let mut query = CaresDnsResolver::new().new_query("", 443).unwrap();
        let first = wait(&mut query).unwrap_err();
        let second = wait(&mut query).unwrap_err();
        assert_eq!((first.kind(), first.to_string()), (second.kind(), second.to_string()));
    }

    #[test]
    #[ignore]
    fn should_resolve_dns() {
        let resolver = CaresDnsResolver::new();
        let addrs = wait(&mut resolver.new_query("example.com", 443).unwrap()).unwrap();
        assert!(addrs.iter().all(|addr| addr.is_ipv4() && addr.port() == 443), "{addrs:?}");
        let err = wait(&mut resolver.new_query("does-not-exist.invalid", 443).unwrap()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }
}
