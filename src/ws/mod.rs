//! Websocket client protocol implementation.
//!
//! ## Examples
//!
//! Create a TLS websocket from a stream.
//!```no_run
//! use std::net::TcpStream;
//! use boomnet::stream::{BindAndConnect, ConnectionInfo};
//! use boomnet::stream::buffer::IntoBufferedStream;
//! use boomnet::stream::tls::IntoTlsStream;
//! use boomnet::ws::IntoWebsocket;
//!
//! let mut ws = ConnectionInfo::new("stream.binance.com", 9443)
//! .into_tcp_stream().unwrap()
//! .into_tls_stream().unwrap()
//! .into_default_buffered_stream()
//! .into_websocket("/ws");
//! ```
//!
//! Quickly create websocket from a valid url (for debugging purposes only).
//! ```no_run
//! use boomnet::ws::TryIntoTlsReadyWebsocket;
//!
//! let mut ws = "wss://stream.binance.com/ws".try_into_tls_ready_websocket().unwrap();
//! ```
//!
//! Receive messages in a batch for optimal performance.
//!```no_run
//! use std::io::{Read, Write};
//! use boomnet::stream::ReadHint;
//! use boomnet::ws::{Websocket, WebsocketFrame};
//!
//! fn consume_batch<S: Read + Write + ReadHint>(ws: &mut Websocket<S>) -> std::io::Result<()> {
//!    for frame in ws.read_batch()? {
//!      if let WebsocketFrame::Text(fin, body) = frame? {
//!        println!("({fin}) {}", String::from_utf8_lossy(body));
//!      }
//!    }
//!    Ok(())
//! }
//! ```
//!
//! Receive messages at most one at a time. If possible, use batch mode instead.
//!```no_run
//! use std::io::{Read, Write};
//! use boomnet::stream::ReadHint;
//! use boomnet::ws::{Websocket, WebsocketFrame};
//!
//! fn consume_individually<S: Read + Write + ReadHint>(ws: &mut Websocket<S>) -> std::io::Result<()> {
//!   if let Some(frame) = ws.receive_next() {
//!     if let WebsocketFrame::Text(fin, body) = frame? {
//!       println!("({fin}) {}", String::from_utf8_lossy(body));
//!     }
//!   }
//!   Ok(())
//! }
//! ```

use crate::buffer::{BufferPoolRef, default_buffer_pool_ref};
use crate::service::select::Selectable;
use crate::stream::tcp::TcpStream;
#[cfg(any(feature = "rustls", feature = "openssl"))]
use crate::stream::tls::{IntoTlsStream, TlsConnector, TlsReadyStream, TlsStream};
use crate::stream::{BindAndConnect, ConnectionInfoProvider, ReadHint};
use crate::util::NoBlock;
use crate::ws::Error::{Closed, ReceivedCloseFrame};
use crate::ws::decoder::Decoder;
pub use crate::ws::error::Error;
use crate::ws::handshake::Handshaker;
#[cfg(feature = "mio")]
use mio::{Interest, Registry, Token, event::Source};
use std::fmt::Debug;
use std::io;
use std::io::ErrorKind::WouldBlock;
use std::io::{Read, Write};
#[cfg(target_family = "unix")]
use std::os::fd::{AsRawFd, RawFd};
use thiserror::Error;
use url::Url;

mod decoder;
pub mod ds;
mod encoder;
mod error;
mod handshake;
mod protocol;
pub mod util;

/// Supported websocket frame variants.
///
/// Payloads borrow directly from the websocket's read buffer (zero-copy), so a frame is only valid
/// until the next network read. The lifetime `'a` enforces this: while a frame is alive the
/// websocket stays borrowed and cannot read again. Copy the payload out if it needs to outlive the
/// current batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebsocketFrame<'a> {
    /// Server has sent ping frame that will generate automatic pong response. This frame is not
    /// exposed to the user.
    Ping(&'a [u8]),
    /// Server has responded to a ping (see [`Websocket::send_ping`]) or sent an unsolicited pong.
    Pong(&'a [u8]),
    /// Text message, or the first fragment of a fragmented one. The `bool` is the `FIN` flag and is
    /// `false` when more fragments follow as [`WebsocketFrame::Continuation`].
    Text(bool, &'a [u8]),
    /// Binary message, or the first fragment of a fragmented one. The `bool` is the `FIN` flag and is
    /// `false` when more fragments follow as [`WebsocketFrame::Continuation`].
    Binary(bool, &'a [u8]),
    /// Subsequent fragment of a fragmented text or binary message. The `bool` is the `FIN` flag and is
    /// `true` for the last fragment.
    Continuation(bool, &'a [u8]),
    /// Server has sent close frame. The websocket will be closed as a result. This frame is not
    /// exposed to the user.
    Close(&'a [u8]),
}

/// Websocket client that owns underlying stream.
#[derive(Debug)]
pub struct Websocket<S> {
    stream: S,
    closed: bool,
    state: State,
}

impl<S> Websocket<S> {
    /// Create a new websocket by wrapping the provided `stream` and using `endpoint`. The client
    /// will first initiate handshake in order to upgrade the stream to a fully duplex web socket
    /// connection.
    pub fn new(stream: S, endpoint: &str) -> Websocket<S>
    where
        S: ConnectionInfoProvider,
    {
        let connection_info = stream.connection_info().clone();
        let server_name = connection_info.host();
        Self {
            stream,
            closed: false,
            state: State::handshake(server_name, endpoint, default_buffer_pool_ref()),
        }
    }

    /// Create a new websocket by wrapping a stream that has already performed the handshake. It is
    /// the user's responsibility to make sure the handshake has been completed. Otherwise, the
    /// server's HTTP response will be decoded as websocket frames, resulting in protocol errors or
    /// garbage frames.
    pub fn new_with_handshake_complete(stream: S) -> Websocket<S> {
        Self {
            stream,
            closed: false,
            state: State::connection(default_buffer_pool_ref()),
        }
    }

    /// Checks if the websocket is closed. This can be the result of an IO or protocol error, the other
    /// side sending a close frame (reported as [`Error::ReceivedCloseFrame`]) or calling
    /// [`Websocket::send_close`].
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Checks if the handshake has completed successfully. If attempt is made to send a message
    /// while the handshake is pending the message will be buffered and dispatched once handshake
    /// has finished.
    #[inline]
    pub const fn handshake_complete(&self) -> bool {
        match self.state {
            State::Handshake(_, _) => false,
            State::Connection(_) => true,
        }
    }
}

impl<S: Read + Write + ReadHint> Websocket<S> {
    /// Allows to decode and iterate over incoming messages in a batch efficient way. It will perform
    /// single network read operation if there is no more data available for processing. It is possible
    /// to receive more than one message from a single network read and when no messages are available
    /// in the current batch, the iterator will yield `None`.
    ///
    /// Returns [`Error::Closed`] without reading from the underlying stream when the WebSocket has
    /// already been closed.
    ///
    /// ## Examples
    ///
    /// Process incoming frames in a batch using iterator,
    /// ```no_run
    /// use std::io::{Read, Write};
    /// use boomnet::stream::ReadHint;
    /// use boomnet::ws::{Websocket, WebsocketFrame};
    ///
    /// fn process<S: Read + Write + ReadHint>(ws: &mut Websocket<S>) -> std::io::Result<()> {
    ///     for frame in ws.read_batch()? {
    ///         if let (WebsocketFrame::Text(fin, data)) = frame? {
    ///             println!("({fin}) {}", String::from_utf8_lossy(data));
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
    ///
    /// Read frames one by one without iterator,
    /// ```no_run
    /// use std::io::{Read, Write};
    /// use boomnet::stream::ReadHint;
    /// use boomnet::ws::{Websocket, WebsocketFrame};
    ///
    /// fn process<S: Read + Write + ReadHint>(ws: &mut Websocket<S>) -> std::io::Result<()> {
    ///     let mut batch = ws.read_batch()?;
    ///     while let Some(frame) = batch.receive_next() {
    ///         if let (WebsocketFrame::Text(fin, data)) = frame? {
    ///             println!("({fin}) {}", String::from_utf8_lossy(data));
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
    ///
    /// Frames borrow the websocket's read buffer, so they cannot be held across the next read,
    /// ```compile_fail
    /// use std::io::{Read, Write};
    /// use boomnet::stream::ReadHint;
    /// use boomnet::ws::{Websocket, WebsocketFrame};
    ///
    /// fn process<S: Read + Write + ReadHint>(ws: &mut Websocket<S>) {
    ///     let first = ws.read_batch().unwrap().receive_next();
    ///     let _second = ws.read_batch(); // error: `*ws` is still borrowed by `first`
    ///     drop(first);
    /// }
    /// ```
    #[inline]
    pub fn read_batch(&mut self) -> Result<Batch<'_, S>, Error> {
        self.ensure_not_closed()?;
        match self.state.read(&mut self.stream).no_block() {
            Ok(()) => Ok(Batch { websocket: self }),
            Err(err) => {
                self.closed = true;
                Err(err)?
            }
        }
    }

    /// Receive at most one frame. This is a shorthand for [`Websocket::read_batch`] followed by
    /// [`Batch::receive_next`], so the network is only read when no complete frame is buffered.
    /// Returns `None` when no frame is available yet. Prefer [`Websocket::read_batch`] when
    /// consuming more than one frame.
    ///
    /// Returns [`Error::Closed`] if the websocket has already been closed.
    #[inline]
    pub fn receive_next(&mut self) -> Option<Result<WebsocketFrame<'_>, Error>> {
        match self.read_batch() {
            Ok(mut batch) => batch.receive_next(),
            Err(err) => Some(Err(err)),
        }
    }
}

/// Sending frames.
///
/// Frames sent before the handshake has completed are buffered and dispatched once it completes.
/// All methods return [`Error::Closed`] if the websocket has already been closed, and an IO error
/// while sending closes the websocket.
impl<S: Read + Write> Websocket<S> {
    /// Send a text frame. Set `fin` to `false` to start a fragmented message and send the remaining
    /// fragments with [`Websocket::send_continuation`]. `None` sends an empty payload.
    #[inline]
    pub fn send_text(&mut self, fin: bool, body: Option<&[u8]>) -> Result<(), Error> {
        self.send(fin, protocol::op::TEXT_FRAME, body)
    }

    /// Send a binary frame. Set `fin` to `false` to start a fragmented message and send the remaining
    /// fragments with [`Websocket::send_continuation`]. `None` sends an empty payload.
    #[inline]
    pub fn send_binary(&mut self, fin: bool, body: Option<&[u8]>) -> Result<(), Error> {
        self.send(fin, protocol::op::BINARY_FRAME, body)
    }

    /// Send the next fragment of a message started with [`Websocket::send_text`] or
    /// [`Websocket::send_binary`] with `fin` set to `false`. Set `fin` to `true` on the last
    /// fragment. `None` sends an empty payload.
    ///
    /// The fragment sequence is not validated: sending a continuation frame without a started
    /// message, or starting a new text or binary message before the current one is finished,
    /// violates the protocol and the server will likely close the connection. Ping and pong frames
    /// can be sent between fragments.
    ///
    /// ## Examples
    ///
    /// Send `"hello world"` as a text message in three fragments,
    /// ```no_run
    /// use std::io::{Read, Write};
    /// use boomnet::ws::{Error, Websocket};
    ///
    /// fn send_fragmented<S: Read + Write>(ws: &mut Websocket<S>) -> Result<(), Error> {
    ///     ws.send_text(false, Some(b"hello"))?;
    ///     ws.send_continuation(false, Some(b" "))?;
    ///     ws.send_continuation(true, Some(b"world"))
    /// }
    /// ```
    #[inline]
    pub fn send_continuation(&mut self, fin: bool, body: Option<&[u8]>) -> Result<(), Error> {
        self.send(fin, protocol::op::CONTINUATION_FRAME, body)
    }

    /// Send an unsolicited pong frame, e.g. as a heartbeat. There is no need to call this in response
    /// to a server ping as those are answered automatically.
    #[inline]
    pub fn send_pong(&mut self, body: Option<&[u8]>) -> Result<(), Error> {
        self.send(true, protocol::op::PONG, body)
    }

    /// Send a ping frame. The server reply is received as [`WebsocketFrame::Pong`].
    #[inline]
    pub fn send_ping(&mut self, body: Option<&[u8]>) -> Result<(), Error> {
        self.send(true, protocol::op::PING, body)
    }

    /// Send a close frame without a status code and mark the websocket as closed. It does not wait
    /// for the server to acknowledge the close; any further operation returns [`Error::Closed`].
    #[inline]
    pub fn send_close(&mut self) -> Result<(), Error> {
        self.send(true, protocol::op::CONNECTION_CLOSE, None)?;
        self.closed = true;
        Ok(())
    }

    /// # Safety
    /// Same contract as [`State::next`].
    #[inline]
    unsafe fn next<'a>(&mut self) -> Result<Option<WebsocketFrame<'a>>, Error> {
        self.ensure_not_closed()?;
        // SAFETY: contract forwarded to the caller
        match unsafe { self.state.next(&mut self.stream) } {
            Ok(frame) => Ok(frame),
            Err(err) => {
                self.closed = true;
                Err(err)?
            }
        }
    }

    #[inline]
    fn send(&mut self, fin: bool, op_code: u8, body: Option<&[u8]>) -> Result<(), Error> {
        self.ensure_not_closed()?;
        match self.state.send(&mut self.stream, fin, op_code, body) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.closed = true;
                Err(err)?
            }
        }
    }

    #[inline]
    const fn ensure_not_closed(&self) -> Result<(), Error> {
        if self.closed {
            return Err(Closed);
        }
        Ok(())
    }
}

#[cfg(feature = "mio")]
impl<S: Source> Source for Websocket<S> {
    fn register(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
        registry.register(&mut self.stream, token, interests)
    }

    fn reregister(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
        registry.reregister(&mut self.stream, token, interests)
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        registry.deregister(&mut self.stream)
    }
}

impl<S: Selectable> Selectable for Websocket<S> {
    fn connected(&mut self) -> io::Result<bool> {
        self.stream.connected()
    }

    fn make_writable(&mut self) -> io::Result<()> {
        self.stream.make_writable()
    }

    fn make_readable(&mut self) -> io::Result<()> {
        self.stream.make_readable()
    }
}

#[cfg(target_family = "unix")]
impl<S: AsRawFd> AsRawFd for Websocket<S> {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum State {
    Handshake(Handshaker, BufferPoolRef),
    Connection(Decoder),
}

impl State {
    pub fn handshake(server_name: &str, endpoint: &str, mut pool: BufferPoolRef) -> Self {
        Self::Handshake(Handshaker::new(server_name, endpoint, &mut pool), pool)
    }

    pub fn connection(mut pool: BufferPoolRef) -> Self {
        Self::Connection(Decoder::new(&mut pool))
    }
}

impl State {
    #[inline]
    fn read<S: Read + ReadHint>(&mut self, stream: &mut S) -> io::Result<()> {
        match self {
            State::Handshake(handshake, _) => handshake.read(stream),
            State::Connection(decoder) => decoder.read(stream),
        }
    }

    /// Decodes the next frame. Pings are answered immediately and skipped, so frames buffered
    /// behind a ping are still delivered in the same batch.
    ///
    /// # Safety
    /// The returned frame borrows the read buffer for a caller-chosen lifetime `'a` (see
    /// [`Decoder::decode_next`]). It must not be used after the next [`State::read`] or after the
    /// state is dropped or replaced.
    #[inline]
    unsafe fn next<'a, S: Read + Write>(&mut self, stream: &mut S) -> Result<Option<WebsocketFrame<'a>>, Error> {
        loop {
            let frame = match self {
                State::Handshake(handshake, pool) => {
                    return match handshake.perform_handshake(stream) {
                        Ok(()) => {
                            handshake.drain_pending_message_buffer(stream, encoder::send)?;
                            *self = State::connection(pool.clone());
                            Ok(None)
                        }
                        Err(err) if err.kind() == WouldBlock => Ok(None),
                        Err(err) => Err(err)?,
                    };
                }
                // SAFETY: contract forwarded to the caller
                State::Connection(decoder) => unsafe { decoder.decode_next()? },
            };
            match frame {
                Some(WebsocketFrame::Ping(payload)) => {
                    self.send(stream, true, protocol::op::PONG, Some(payload))?;
                }
                Some(WebsocketFrame::Close(payload)) => {
                    // close payload is either empty or a 2 byte status code followed by an optional reason
                    return Err(match *payload {
                        [] => {
                            let _ = self.send(stream, true, protocol::op::CONNECTION_CLOSE, None);
                            ReceivedCloseFrame(protocol::status::NO_STATUS_RECEIVED, String::new())
                        }
                        [hi, lo, ref reason @ ..] => {
                            let _ = self.send(stream, true, protocol::op::CONNECTION_CLOSE, Some(payload));
                            ReceivedCloseFrame(
                                u16::from_be_bytes([hi, lo]),
                                String::from_utf8_lossy(reason).into_owned(),
                            )
                        }
                        [_] => {
                            let status = protocol::status::PROTOCOL_ERROR.to_be_bytes();
                            let _ = self.send(stream, true, protocol::op::CONNECTION_CLOSE, Some(&status));
                            Error::Protocol("close frame payload of 1 byte is not a valid status code".to_owned())
                        }
                    });
                }
                frame => return Ok(frame),
            }
        }
    }

    #[inline]
    fn send<S: Write>(&mut self, stream: &mut S, fin: bool, op_code: u8, body: Option<&[u8]>) -> Result<(), Error> {
        match self {
            State::Handshake(handshake, _) => {
                handshake.buffer_message(fin, op_code, body);
                Ok(())
            }
            State::Connection(_) => {
                encoder::send(stream, fin, op_code, body)?;
                Ok(())
            }
        }
    }
}

/// Represents a batch of 0 to N websocket frames since the last network read that are ready to be decoded.
pub struct Batch<'a, S> {
    websocket: &'a mut Websocket<S>,
}

impl<'a, S: Read + Write> IntoIterator for Batch<'a, S> {
    type Item = Result<WebsocketFrame<'a>, Error>;
    type IntoIter = BatchIter<'a, S>;

    fn into_iter(self) -> Self::IntoIter {
        BatchIter { batch: self }
    }
}

impl<'a, S: Read + Write> Batch<'a, S> {
    /// Try to decode next frame from the underlying `Batch`. If no more frames are available it
    /// will return `None`. Returned frames stay valid for the whole batch lifetime `'a`, so frames
    /// from the same batch can be held at the same time.
    pub fn receive_next(&mut self) -> Option<Result<WebsocketFrame<'a>, Error>> {
        // SAFETY: the batch holds the exclusive `&'a mut Websocket` borrow and never reads from the
        // stream. The read buffer can only be compacted, reallocated or recycled by another
        // `read_batch` call or by dropping the websocket, and both require that borrow to have
        // ended, i.e. no frame with lifetime `'a` can still be in use.
        unsafe { self.websocket.next() }.transpose()
    }
}

/// Iterator that owns the current `Batch`. When no more frames are available to be decoded in the buffer
/// it will yield `None`.
pub struct BatchIter<'a, S> {
    batch: Batch<'a, S>,
}

impl<'a, S: Read + Write> Iterator for BatchIter<'a, S> {
    type Item = Result<WebsocketFrame<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.batch.receive_next()
    }
}

/// Conversion of a stream into a [`Websocket`].
pub trait IntoWebsocket {
    /// Wrap the stream in a websocket that upgrades the connection by performing the handshake
    /// against `endpoint` (e.g. `/ws`). The handshake is non-blocking and progresses as the websocket
    /// is polled with [`Websocket::read_batch`] or [`Websocket::receive_next`].
    fn into_websocket(self, endpoint: &str) -> Websocket<Self>
    where
        Self: Sized;
}

impl<T> IntoWebsocket for T
where
    T: Read + Write + ConnectionInfoProvider,
{
    fn into_websocket(self, endpoint: &str) -> Websocket<Self>
    where
        Self: Sized,
    {
        Websocket::new(self, endpoint)
    }
}

/// Conversion of a stream into a TLS [`Websocket`].
#[cfg(any(feature = "rustls", feature = "openssl"))]
pub trait IntoTlsWebsocket: Sized {
    /// Wrap in TLS using [`TlsConnector::shared_default`], then in a websocket.
    fn into_tls_websocket(self, endpoint: &str) -> io::Result<Websocket<TlsStream<Self>>> {
        self.into_tls_websocket_with(endpoint, TlsConnector::shared_default()?)
    }

    /// Wrap in TLS using a shared `connector`, then in a websocket.
    fn into_tls_websocket_with(
        self,
        endpoint: &str,
        connector: &TlsConnector,
    ) -> io::Result<Websocket<TlsStream<Self>>>;
}

#[cfg(any(feature = "rustls", feature = "openssl"))]
impl<T> IntoTlsWebsocket for T
where
    T: Read + Write + Debug + ConnectionInfoProvider,
{
    fn into_tls_websocket_with(
        self,
        endpoint: &str,
        connector: &TlsConnector,
    ) -> io::Result<Websocket<TlsStream<Self>>> {
        Ok(self.into_tls_stream_with(connector)?.into_websocket(endpoint))
    }
}

/// Creation of a [`Websocket`] straight from a url, intended for debugging and examples.
#[cfg(any(feature = "rustls", feature = "openssl"))]
pub trait TryIntoTlsReadyWebsocket {
    /// Parse a `ws://` or `wss://` url, resolve and connect to its first address (blocking), wrap the
    /// connection in TLS for `wss` and return a websocket for the url path and query. Not intended
    /// for production use as name resolution and connecting both block.
    fn try_into_tls_ready_websocket(self) -> io::Result<Websocket<TlsReadyStream<TcpStream>>>
    where
        Self: Sized;
}

#[cfg(any(feature = "rustls", feature = "openssl"))]
impl<T> TryIntoTlsReadyWebsocket for T
where
    T: AsRef<str>,
{
    fn try_into_tls_ready_websocket(self) -> io::Result<Websocket<TlsReadyStream<TcpStream>>>
    where
        Self: Sized,
    {
        let url = Url::parse(self.as_ref()).map_err(io::Error::other)?;

        let addr = url.socket_addrs(|| match url.scheme() {
            "ws" => Some(80),
            "wss" => Some(443),
            _ => None,
        })?;

        let endpoint = match url.query() {
            Some(query) => format!("{}?{}", url.path(), query),
            None => url.path().to_string(),
        };

        let stream = std::net::TcpStream::bind_and_connect(addr[0], None, None)?;
        let stream = TcpStream::new(stream, url.clone().try_into()?);

        let tls_ready_stream = match url.scheme() {
            "ws" => Ok(TlsReadyStream::Plain(stream)),
            "wss" => {
                let host = url.host_str().ok_or_else(|| io::Error::other("url has no host"))?;
                Ok(TlsReadyStream::Tls(TlsStream::new(stream, host)?))
            }
            scheme => Err(io::Error::other(format!("unrecognised url scheme: {scheme}"))),
        }?;

        Ok(Websocket::new(tls_ready_stream, &endpoint))
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, Websocket, WebsocketFrame};
    use crate::stream::ReadHint;
    use std::cell::{Cell, RefCell};
    use std::cmp::min;
    use std::io::{self, Read, Write};
    use std::rc::Rc;

    #[derive(Debug)]
    struct HintStream {
        bytes: Vec<u8>,
        cursor: usize,
        hint: Rc<Cell<bool>>,
        reads: Rc<Cell<usize>>,
        written: Rc<RefCell<Vec<u8>>>,
    }

    impl ReadHint for HintStream {
        fn read_hint(&self) -> bool {
            self.hint.get()
        }
    }

    impl Read for HintStream {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads.set(self.reads.get() + 1);
            let length = min(buffer.len(), self.bytes.len() - self.cursor);
            buffer[..length].copy_from_slice(&self.bytes[self.cursor..self.cursor + length]);
            self.cursor += length;
            Ok(length)
        }
    }

    impl Write for HintStream {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.written.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stream(bytes: &[u8], hint: bool) -> (HintStream, Rc<Cell<bool>>, Rc<Cell<usize>>) {
        let hint = Rc::new(Cell::new(hint));
        let reads = Rc::new(Cell::new(0));
        (
            HintStream {
                bytes: bytes.to_vec(),
                cursor: 0,
                hint: hint.clone(),
                reads: reads.clone(),
                written: Rc::default(),
            },
            hint,
            reads,
        )
    }

    #[test]
    fn false_read_hint_returns_empty_batch_without_reading() {
        let (stream, _, reads) = stream(&[], false);
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        assert!(websocket.read_batch().unwrap().receive_next().is_none());
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn false_read_hint_does_not_hide_buffered_websocket_frames() {
        let (stream, hint, reads) = stream(&[0x81, 0x01, b'a', 0x81, 0x01, b'b'], true);
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        {
            let mut first_batch = websocket.read_batch().unwrap();
            let first = first_batch.receive_next().unwrap().unwrap();
            assert!(matches!(first, WebsocketFrame::Text(true, b"a")));
        }

        hint.set(false);
        let second = websocket.read_batch().unwrap().receive_next().unwrap().unwrap();
        assert!(matches!(second, WebsocketFrame::Text(true, b"b")));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn closed_websocket_rejects_batch_without_reading() {
        let (stream, _, reads) = stream(&[], true);
        let mut websocket = Websocket::new_with_handshake_complete(stream);
        websocket.closed = true;

        assert!(matches!(websocket.read_batch(), Err(Error::Closed)));
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn ping_is_answered_and_does_not_end_batch() {
        // ping("hi") followed by text("a") in a single network read
        let (stream, _, reads) = stream(&[0x89, 0x02, b'h', b'i', 0x81, 0x01, b'a'], true);
        let written = stream.written.clone();
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        {
            let mut batch = websocket.read_batch().unwrap();
            let frame = batch.receive_next().unwrap().unwrap();
            assert!(matches!(frame, WebsocketFrame::Text(true, b"a")));
            assert!(batch.receive_next().is_none());
        }

        // pong with "hi" payload, masked with zero key
        assert_eq!(written.borrow().as_slice(), &[0x8A, 0x82, 0, 0, 0, 0, b'h', b'i']);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn frames_from_same_batch_can_be_held_together() {
        let (stream, _, _) = stream(&[0x81, 0x01, b'a', 0x82, 0x02, b'b', b'c'], true);
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        let frames = websocket
            .read_batch()
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(frames, [WebsocketFrame::Text(true, b"a"), WebsocketFrame::Binary(true, b"bc")]);
    }

    #[test]
    fn close_frame_with_status_and_reason() {
        let (stream, _, _) = stream(&[0x88, 0x04, 0x03, 0xE8, b'o', b'k'], true);
        let written = stream.written.clone();
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        let err = websocket.receive_next().unwrap().unwrap_err();
        assert!(matches!(err, Error::ReceivedCloseFrame(1000, ref reason) if reason == "ok"), "{err:?}");
        assert!(websocket.closed());
        // close echoed back with the same payload
        assert_eq!(written.borrow().as_slice(), &[0x88, 0x84, 0, 0, 0, 0, 0x03, 0xE8, b'o', b'k']);
    }

    #[test]
    fn close_frame_without_payload_does_not_panic() {
        let (stream, _, _) = stream(&[0x88, 0x00], true);
        let written = stream.written.clone();
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        let err = websocket.receive_next().unwrap().unwrap_err();
        assert!(matches!(err, Error::ReceivedCloseFrame(1005, ref reason) if reason.is_empty()), "{err:?}");
        assert!(websocket.closed());
        assert_eq!(written.borrow().as_slice(), &[0x88, 0x80, 0, 0, 0, 0]);
    }

    #[test]
    fn close_frame_with_one_byte_payload_is_protocol_error() {
        let (stream, _, _) = stream(&[0x88, 0x01, 0x03], true);
        let written = stream.written.clone();
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        let err = websocket.receive_next().unwrap().unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(websocket.closed());
        // replied with 1002 (protocol error)
        assert_eq!(written.borrow().as_slice(), &[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xEA]);
    }

    #[test]
    fn send_fragmented_message_with_continuation() {
        let (stream, _, _) = stream(&[], true);
        let written = stream.written.clone();
        let mut websocket = Websocket::new_with_handshake_complete(stream);

        websocket.send_text(false, Some(b"he")).unwrap();
        websocket.send_continuation(false, None).unwrap();
        websocket.send_continuation(true, Some(b"llo")).unwrap();

        #[rustfmt::skip]
        let expected = [
            0x01, 0x82, 0, 0, 0, 0, b'h', b'e',           // TEXT, FIN = 0
            0x00, 0x80, 0, 0, 0, 0,                       // CONTINUATION, FIN = 0, empty
            0x80, 0x83, 0, 0, 0, 0, b'l', b'l', b'o',     // CONTINUATION, FIN = 1
        ];
        assert_eq!(written.borrow().as_slice(), &expected);
    }
}
