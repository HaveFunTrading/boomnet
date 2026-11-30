//! Provides TLS stream implementation for different backends.

use crate::service::select::Selectable;
use crate::stream::{ConnectionInfo, ConnectionInfoProvider, ReadHint};
#[cfg(feature = "openssl")]
pub use __openssl::TlsStream;
#[cfg(all(feature = "rustls", not(feature = "openssl")))]
pub use __rustls::TlsStream;
#[cfg(feature = "mio")]
use mio::{Interest, Registry, Token, event::Source};
#[cfg(feature = "openssl")]
use openssl::ssl::{SslConnectorBuilder, SslVerifyMode};
#[cfg(all(feature = "rustls", not(feature = "openssl")))]
use rustls::ClientConfig;
use smallstr::SmallString;
use std::fmt::Debug;
use std::io;
use std::io::{Read, Write};
#[cfg(target_family = "unix")]
use std::os::fd::{AsRawFd, RawFd};
use std::sync::OnceLock;

/// Longest server name kept on the stack while a stream is wrapped; longer names spill to the heap.
const MAX_SERVER_NAME_LEN_BEFORE_SPILL: usize = 256;

/// A TLS client context, built once and shared by every connection created from it.
///
/// Building a context is expensive. With OpenSSL it creates an `SSL_CTX`, which costs hundreds of
/// allocations and tens of microseconds; with rustls it builds a `ClientConfig` and its root
/// certificate store. Build a connector once, for example per endpoint factory, and pass it to
/// [`IntoTlsStream::into_tls_stream_with`] for each connection. Each connection then only creates
/// its own session state.
///
/// Cloning is cheap: OpenSSL increments the context's reference count and rustls clones an `Arc`.
/// The connector is `Send + Sync`, so connections can be created from it on any thread.
///
/// ```no_run
/// use boomnet::stream::ConnectionInfo;
/// use boomnet::stream::tls::{IntoTlsStream, TlsConfigExt, TlsConnector};
///
/// let connector = TlsConnector::new(|cfg| cfg.with_no_cert_verification()).unwrap();
/// let tls = ConnectionInfo::new("stream.binance.com", 9443)
///     .into_tcp_stream()
///     .unwrap()
///     .into_tls_stream_with(&connector)
///     .unwrap();
/// ```
#[derive(Clone)]
pub struct TlsConnector {
    #[cfg(feature = "openssl")]
    inner: openssl::ssl::SslConnector,
    #[cfg(all(feature = "rustls", not(feature = "openssl")))]
    inner: std::sync::Arc<ClientConfig>,
}

impl Debug for TlsConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConnector").finish_non_exhaustive()
    }
}

impl TlsConnector {
    /// Build a connector, using `configure` to adjust the backend's default client configuration.
    ///
    /// The configuration is applied once, here. With OpenSSL, `SSLKEYLOGFILE` is also read here.
    pub fn new(configure: impl FnOnce(&mut TlsConfig)) -> io::Result<Self> {
        #[cfg(feature = "openssl")]
        return __openssl::build_connector(configure);
        #[cfg(all(feature = "rustls", not(feature = "openssl")))]
        return __rustls::build_connector(configure);
    }

    /// A process-wide connector with the backend's default configuration, including certificate
    /// verification. It is built on first use.
    pub fn shared_default() -> io::Result<&'static TlsConnector> {
        static SHARED_DEFAULT: OnceLock<TlsConnector> = OnceLock::new();
        if let Some(connector) = SHARED_DEFAULT.get() {
            return Ok(connector);
        }
        let connector = Self::new(|_| {})?;
        Ok(SHARED_DEFAULT.get_or_init(|| connector))
    }

    /// Get the shared OpenSSL context.
    #[cfg(feature = "openssl")]
    pub const fn as_openssl(&self) -> &openssl::ssl::SslConnector {
        &self.inner
    }

    /// Get the shared rustls configuration.
    #[cfg(all(feature = "rustls", not(feature = "openssl")))]
    pub const fn as_rustls(&self) -> &std::sync::Arc<ClientConfig> {
        &self.inner
    }
}

#[cfg(feature = "openssl")]
impl From<openssl::ssl::SslConnector> for TlsConnector {
    fn from(inner: openssl::ssl::SslConnector) -> Self {
        Self { inner }
    }
}

#[cfg(all(feature = "rustls", not(feature = "openssl")))]
impl From<std::sync::Arc<ClientConfig>> for TlsConnector {
    fn from(inner: std::sync::Arc<ClientConfig>) -> Self {
        Self { inner }
    }
}

/// Used to configure TLS backend. Pass a closure that adjusts it to [`TlsConnector::new`].
pub struct TlsConfig {
    #[cfg(all(feature = "rustls", not(feature = "openssl")))]
    rustls_config: ClientConfig,
    #[cfg(feature = "openssl")]
    openssl_config: SslConnectorBuilder,
}

#[cfg(feature = "openssl")]
impl From<SslConnectorBuilder> for TlsConfig {
    fn from(config: SslConnectorBuilder) -> Self {
        Self { openssl_config: config }
    }
}

#[cfg(all(feature = "rustls", not(feature = "openssl")))]
impl From<ClientConfig> for TlsConfig {
    fn from(config: ClientConfig) -> Self {
        Self { rustls_config: config }
    }
}

/// Extension methods for `TlsConfig`.
pub trait TlsConfigExt {
    /// Disable certificate verification.
    fn with_no_cert_verification(&mut self);

    /// Retain OpenSSL's TLS record buffers while a connection remains open.
    ///
    /// [`openssl::ssl::SslConnector`] enables `SSL_MODE_RELEASE_BUFFERS` by default. This reduces
    /// memory consumption for idle connections, but can cause repeated allocation and deallocation
    /// when a nonblocking connection is polled continuously.
    ///
    /// Retaining the buffers trades a small amount of memory per connection for more deterministic
    /// receive latency.
    #[cfg(feature = "openssl")]
    fn with_retained_buffers(&mut self);

    #[cfg(feature = "openssl")]
    /// Try to resolve default certificate paths.
    ///
    /// NOTE: openssl will look at default locations for the ca/cert information set at compile
    /// time, however when the crate is included with the `vendored` feature flag, these are
    /// not set.
    /// If not the library will look under the following env vars:
    /// * SSL_CERT_FILE
    /// * SSL_CERT_DIR
    ///
    /// So here the system is probed for values to use as a starting point.
    ///
    /// NOTE: cargo leaks these env vars when running the binary under it.
    fn with_default_cert_paths(&mut self);
}

impl TlsConfig {
    /// Get reference to the `rustls` configuration object.
    #[cfg(all(feature = "rustls", not(feature = "openssl")))]
    pub const fn as_rustls(&self) -> &ClientConfig {
        &self.rustls_config
    }

    /// Get mutable reference to the `rustls` configuration object.
    #[cfg(all(feature = "rustls", not(feature = "openssl")))]
    pub const fn as_rustls_mut(&mut self) -> &mut ClientConfig {
        &mut self.rustls_config
    }

    /// Get reference to the `openssl` configuration object.
    #[cfg(feature = "openssl")]
    pub const fn as_openssl(&self) -> &SslConnectorBuilder {
        &self.openssl_config
    }

    /// Get mutable reference to the `openssl` configuration object.
    #[cfg(feature = "openssl")]
    pub const fn as_openssl_mut(&mut self) -> &mut SslConnectorBuilder {
        &mut self.openssl_config
    }

    /// Get mutable reference to the `openssl` configuration object.
    #[cfg(feature = "openssl")]
    pub fn into_openssl(self) -> SslConnectorBuilder {
        self.openssl_config
    }
}

impl TlsConfigExt for TlsConfig {
    fn with_no_cert_verification(&mut self) {
        #[cfg(all(feature = "rustls", not(feature = "openssl")))]
        self.rustls_config
            .dangerous()
            .set_certificate_verifier(std::sync::Arc::new(crate::stream::tls::__rustls::NoCertVerification));
        #[cfg(feature = "openssl")]
        self.openssl_config.set_verify(SslVerifyMode::NONE);
    }

    #[cfg(feature = "openssl")]
    fn with_retained_buffers(&mut self) {
        // OpenSSL exposes SSL_CTX_clear_mode as a C macro around SSL_CTX_ctrl. openssl-sys does not
        // currently expose that macro or its control constant directly.
        const SSL_CTRL_CLEAR_MODE: std::ffi::c_int = 78;

        // SAFETY: The pointer belongs to the live SslConnectorBuilder; SSL_CTX_ctrl does not take
        // ownership of the context; and the control and mode values are part of OpenSSL's public ABI.
        unsafe {
            openssl_sys::SSL_CTX_ctrl(
                self.openssl_config.as_ptr(),
                SSL_CTRL_CLEAR_MODE,
                openssl_sys::SSL_MODE_RELEASE_BUFFERS,
                std::ptr::null_mut(),
            );
        }
    }

    #[cfg(feature = "openssl")]
    fn with_default_cert_paths(&mut self) {
        use log::warn;
        use std::path::PathBuf;
        use std::sync::OnceLock;

        static PROBED_CERTS: OnceLock<(Option<PathBuf>, Option<PathBuf>)> = OnceLock::new();

        fn probed_certs() -> &'static (Option<PathBuf>, Option<PathBuf>) {
            PROBED_CERTS.get_or_init(|| {
                let p = openssl_probe::probe();
                (p.cert_file, p.cert_dir)
            })
        }

        let (cert_file, cert_dir) = probed_certs();

        // if neither is set, skip the call to avoid a guaranteed error.
        if cert_file.is_none() && cert_dir.is_none() {
            return;
        }

        if let Err(e) = self
            .openssl_config
            .load_verify_locations(cert_file.as_deref(), cert_dir.as_deref())
        {
            warn!("was not able to default ssl paths due to {:?}", e);
        }
    }
}

#[cfg(all(test, feature = "openssl"))]
mod openssl_tests {
    use super::{IntoTlsStream, TlsConfig, TlsConfigExt, TlsConnector, TlsStream};
    use crate::stream::{ConnectionInfo, tcp};
    use foreign_types::ForeignTypeRef;
    use openssl::ssl::{NameType, SslConnector, SslMethod, SslMode, SslRef, SslVerifyMode};
    use std::net::TcpListener;

    /// A TLS stream whose handshake is in progress: the listener accepts but never answers.
    fn pending_stream(listener: &TcpListener, connector: &TlsConnector) -> TlsStream<tcp::TcpStream> {
        let port = listener.local_addr().unwrap().port();
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nonblocking(true).unwrap();
        tcp::TcpStream::new(stream, ConnectionInfo::new("localhost", port))
            .into_tls_stream_with(connector)
            .unwrap()
    }

    fn mode(ssl: &SslRef) -> SslMode {
        // SAFETY: SSL_get_mode is SSL_ctrl(SSL_CTRL_MODE, 0, NULL), which only reads the session.
        let bits = unsafe { openssl_sys::SSL_ctrl(ssl.as_ptr(), openssl_sys::SSL_CTRL_MODE, 0, std::ptr::null_mut()) };
        SslMode::from_bits_retain(bits as _)
    }

    #[test]
    fn streams_share_the_connector_context_and_its_settings() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let connector = TlsConnector::new(|cfg| {
            cfg.with_no_cert_verification();
            cfg.with_retained_buffers();
        })
        .unwrap();
        let first = pending_stream(&listener, &connector);
        let second = pending_stream(&listener, &connector.clone());

        let context = connector.as_openssl().context().as_ptr();
        for stream in [&first, &second] {
            let ssl = stream.ssl().unwrap();
            assert_eq!(ssl.ssl_context().as_ptr(), context);
            assert_eq!(ssl.verify_mode(), SslVerifyMode::NONE);
            assert!(!mode(ssl).contains(SslMode::RELEASE_BUFFERS));
            assert_eq!(ssl.servername(NameType::HOST_NAME), Some("localhost"));
        }
        assert_ne!(first.ssl().unwrap().as_ptr(), second.ssl().unwrap().as_ptr());
    }

    #[test]
    fn shared_default_is_built_once() {
        let first = TlsConnector::shared_default().unwrap();
        let second = TlsConnector::shared_default().unwrap();
        assert!(std::ptr::eq(first, second));
        assert_eq!(first.as_openssl().context().verify_mode(), SslVerifyMode::PEER);
    }

    #[test]
    fn retained_buffers_disable_release_buffers_mode() {
        let builder = SslConnector::builder(SslMethod::tls_client()).unwrap();
        let mut config = TlsConfig::from(builder);

        let initial_mode = config.as_openssl_mut().set_mode(SslMode::empty());
        assert!(initial_mode.contains(SslMode::RELEASE_BUFFERS));

        config.with_retained_buffers();

        let retained_mode = config.as_openssl_mut().set_mode(SslMode::empty());
        assert!(!retained_mode.contains(SslMode::RELEASE_BUFFERS));
    }
}

#[cfg(all(test, feature = "rustls", not(feature = "openssl")))]
mod rustls_tests {
    use super::{TlsConfigExt, TlsConnector};
    use std::sync::Arc;

    #[test]
    fn clones_share_one_config() {
        let connector = TlsConnector::new(|cfg| cfg.with_no_cert_verification()).unwrap();
        assert!(Arc::ptr_eq(connector.as_rustls(), connector.clone().as_rustls()));
    }

    #[test]
    fn shared_default_is_built_once() {
        let first = TlsConnector::shared_default().unwrap();
        assert!(std::ptr::eq(first, TlsConnector::shared_default().unwrap()));
    }
}

#[cfg(all(feature = "rustls", not(feature = "openssl")))]
mod __rustls {
    use crate::service::select::Selectable;
    use crate::stream::tls::{TlsConfig, TlsConnector};
    use crate::stream::{ConnectionInfo, ConnectionInfoProvider, ReadHint};
    use crate::util::NoBlock;
    #[cfg(feature = "mio")]
    use mio::{Interest, Registry, Token, event::Source};
    use rustls::SignatureScheme::{
        ECDSA_NISTP256_SHA256, ECDSA_NISTP384_SHA384, ECDSA_NISTP521_SHA512, ECDSA_SHA1_Legacy, ED448, ED25519,
        RSA_PKCS1_SHA1, RSA_PKCS1_SHA256, RSA_PKCS1_SHA384, RSA_PKCS1_SHA512, RSA_PSS_SHA256, RSA_PSS_SHA384,
        RSA_PSS_SHA512,
    };
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
    use std::fmt::Debug;
    use std::io;
    use std::io::{Read, Write};
    #[cfg(target_family = "unix")]
    use std::os::fd::{AsRawFd, RawFd};

    pub struct TlsStream<S> {
        inner: S,
        tls: ClientConnection,
    }

    #[cfg(feature = "mio")]
    impl<S: Source> Source for TlsStream<S> {
        fn register(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
            registry.register(&mut self.inner, token, interests)
        }

        fn reregister(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
            registry.reregister(&mut self.inner, token, interests)
        }

        fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
            registry.deregister(&mut self.inner)
        }
    }

    impl<S: Selectable> Selectable for TlsStream<S> {
        fn connected(&mut self) -> io::Result<bool> {
            self.inner.connected()
        }

        fn make_writable(&mut self) -> io::Result<()> {
            self.inner.make_writable()
        }

        fn make_readable(&mut self) -> io::Result<()> {
            self.inner.make_readable()
        }
    }

    impl<S> ReadHint for TlsStream<S> {
        #[inline]
        fn read_hint(&self) -> bool {
            // rustls can hold decrypted plaintext independently of the
            // underlying transport. Until that state is exposed precisely,
            // preserve its existing eager-read behavior.
            true
        }
    }

    #[cfg(target_family = "unix")]
    impl<S: AsRawFd> AsRawFd for TlsStream<S> {
        fn as_raw_fd(&self) -> RawFd {
            self.inner.as_raw_fd()
        }
    }

    impl<S: Read + Write> Read for TlsStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let (_, _) = self.complete_io()?;
            self.tls.reader().read(buf)
        }
    }

    impl<S: Read + Write> Write for TlsStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.tls.writer().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.tls.writer().flush()
        }
    }

    pub(super) fn build_connector(configure: impl FnOnce(&mut TlsConfig)) -> io::Result<TlsConnector> {
        #[cfg(not(all(feature = "rustls-native-certs", feature = "webpki-roots")))]
        let mut root_store = RootCertStore::empty();

        #[cfg(all(feature = "rustls-native-certs", feature = "webpki-roots"))]
        let root_store = RootCertStore::empty();

        #[cfg(all(feature = "webpki-roots", not(feature = "rustls-native-certs")))]
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        #[cfg(all(feature = "rustls-native-certs", not(feature = "webpki-roots")))]
        {
            for cert in rustls_native_certs::load_native_certs()? {
                root_store.add(cert).map_err(io::Error::other)?;
            }
        }

        let config = ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();

        let mut config = TlsConfig { rustls_config: config };
        configure(&mut config);
        Ok(TlsConnector::from(std::sync::Arc::new(config.rustls_config)))
    }

    impl<S: Read + Write> TlsStream<S> {
        /// Start a TLS session over `stream` using the shared `connector`.
        pub fn connect(stream: S, server_name: &str, connector: &TlsConnector) -> io::Result<TlsStream<S>> {
            let server_name = ServerName::try_from(server_name).map_err(io::Error::other)?.to_owned();
            let tls = ClientConnection::new(connector.as_rustls().clone(), server_name).map_err(io::Error::other)?;
            Ok(Self { inner: stream, tls })
        }

        /// Start a TLS session using [`TlsConnector::shared_default`].
        pub fn new(stream: S, server_name: &str) -> io::Result<TlsStream<S>> {
            Self::connect(stream, server_name, TlsConnector::shared_default()?)
        }

        fn complete_io(&mut self) -> io::Result<(usize, usize)> {
            let wrote = if self.tls.wants_write() {
                self.tls.write_tls(&mut self.inner)?
            } else {
                0
            };

            if wrote > 0 && !self.tls.is_handshaking() {
                return Ok((0, wrote));
            }

            let read = if self.tls.wants_read() {
                let read = self.tls.read_tls(&mut self.inner).no_block()?;
                if read > 0 {
                    self.tls.process_new_packets().map_err(io::Error::other)?;
                }
                read
            } else {
                0
            };

            Ok((read, wrote))
        }
    }

    impl<S: ConnectionInfoProvider> ConnectionInfoProvider for TlsStream<S> {
        fn connection_info(&self) -> &ConnectionInfo {
            self.inner.connection_info()
        }
    }

    #[derive(Debug)]
    pub(crate) struct NoCertVerification;

    impl ServerCertVerifier for NoCertVerification {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                RSA_PKCS1_SHA1,
                ECDSA_SHA1_Legacy,
                RSA_PKCS1_SHA256,
                ECDSA_NISTP256_SHA256,
                RSA_PKCS1_SHA384,
                ECDSA_NISTP384_SHA384,
                RSA_PKCS1_SHA512,
                ECDSA_NISTP521_SHA512,
                RSA_PSS_SHA256,
                RSA_PSS_SHA384,
                RSA_PSS_SHA512,
                ED25519,
                ED448,
            ]
        }
    }
}

#[cfg(feature = "openssl")]
mod __openssl {
    use crate::service::select::Selectable;
    use crate::stream::tls::{TlsConfig, TlsConnector};
    use crate::stream::{ConnectionInfo, ConnectionInfoProvider, ReadHint};
    #[cfg(feature = "mio")]
    use mio::{Interest, Registry, Token, event::Source};
    use openssl::ssl::{
        HandshakeError, MidHandshakeSslStream, SslConnector, SslConnectorBuilder, SslMethod, SslRef, SslStream,
    };
    use openssl::x509::X509VerifyResult;
    use std::fmt::Debug;
    use std::fs::OpenOptions;
    use std::io;
    use std::io::ErrorKind::WouldBlock;
    use std::io::{Read, Write};
    #[cfg(target_family = "unix")]
    use std::os::fd::{AsRawFd, RawFd};

    trait SslConnectionBuilderExt {
        fn setup_default_keylog_policy(&mut self);
    }

    impl SslConnectionBuilderExt for SslConnectorBuilder {
        fn setup_default_keylog_policy(&mut self) {
            fn default_key_log_callback(_ssl: &SslRef, line: &str) {
                let path = std::env::var("SSLKEYLOGFILE").expect("SSLKEYLOGFILE not set");
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .expect("Failed to open SSL key log file");

                writeln!(file, "{line}").expect("Failed to write to SSL key log file");
            }

            if std::env::var("SSLKEYLOGFILE").is_ok() {
                self.set_keylog_callback(default_key_log_callback)
            }
        }
    }

    #[derive(Debug)]
    pub struct TlsStream<S> {
        state: State<S>,
        plaintext_pending: bool,
    }

    #[derive(Debug)]
    enum State<S> {
        Handshake(Option<(MidHandshakeSslStream<S>, Vec<u8>)>),
        Drain(Option<(SslStream<S>, Vec<u8>, usize)>),
        Stream(SslStream<S>),
    }

    impl<S> State<S> {
        fn get_mut(&mut self) -> io::Result<&mut S> {
            match self {
                State::Handshake(stream_and_buf) => match stream_and_buf.as_mut() {
                    Some((stream, _)) => Ok(stream.get_mut()),
                    None => Err(io::Error::other("unable to perform TLS handshake")),
                },
                State::Drain(stream_and_buf) => match stream_and_buf.as_mut() {
                    Some((stream, ..)) => Ok(stream.get_mut()),
                    None => Err(io::Error::other("unable to drain pending message buffer")),
                },
                State::Stream(stream) => Ok(stream.get_mut()),
            }
        }
    }

    impl<S: ConnectionInfoProvider> ConnectionInfoProvider for State<S> {
        fn connection_info(&self) -> &ConnectionInfo {
            match self {
                State::Handshake(stream_and_buf) => stream_and_buf.as_ref().unwrap().0.get_ref().connection_info(),
                State::Drain(stream_and_buf) => stream_and_buf.as_ref().unwrap().0.get_ref().connection_info(),
                State::Stream(stream) => stream.get_ref().connection_info(),
            }
        }
    }

    #[cfg(feature = "mio")]
    impl<S: Source> Source for TlsStream<S> {
        fn register(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
            registry.register(self.state.get_mut()?, token, interests)
        }

        fn reregister(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
            registry.reregister(self.state.get_mut()?, token, interests)
        }

        fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
            registry.deregister(self.state.get_mut()?)
        }
    }

    impl<S: Selectable> Selectable for TlsStream<S> {
        fn connected(&mut self) -> io::Result<bool> {
            self.state.get_mut()?.connected()
        }

        fn make_writable(&mut self) -> io::Result<()> {
            self.state.get_mut()?.make_writable()
        }

        fn make_readable(&mut self) -> io::Result<()> {
            self.state.get_mut()?.make_readable()
        }
    }

    impl<S: ReadHint> ReadHint for TlsStream<S> {
        #[inline]
        fn read_hint(&self) -> bool {
            match &self.state {
                State::Handshake(_) | State::Drain(_) => true,
                State::Stream(stream) => self.plaintext_pending || stream.get_ref().read_hint(),
            }
        }
    }

    #[cfg(target_family = "unix")]
    impl<S: AsRawFd> AsRawFd for TlsStream<S> {
        fn as_raw_fd(&self) -> RawFd {
            match &self.state {
                State::Handshake(stream_and_buf) => stream_and_buf
                    .as_ref()
                    .expect("TLS stream unavailable during handshake transition")
                    .0
                    .get_ref()
                    .as_raw_fd(),
                State::Drain(stream_and_buf) => stream_and_buf
                    .as_ref()
                    .expect("TLS stream unavailable during drain transition")
                    .0
                    .get_ref()
                    .as_raw_fd(),
                State::Stream(stream) => stream.get_ref().as_raw_fd(),
            }
        }
    }

    impl<S: Read + Write> Read for TlsStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match &mut self.state {
                State::Handshake(stream_and_buf) => {
                    if let Some((mid_handshake, buffer)) = stream_and_buf.take() {
                        return match mid_handshake.handshake() {
                            Ok(ssl_stream) => {
                                self.state = State::Drain(Some((ssl_stream, buffer, 0)));
                                Err(io::Error::from(WouldBlock))
                            }
                            Err(HandshakeError::WouldBlock(mid)) => {
                                self.state = State::Handshake(Some((mid, buffer)));
                                Err(io::Error::from(WouldBlock))
                            }
                            Err(err) => match err {
                                HandshakeError::Failure(stream) => {
                                    let verify = stream.ssl().verify_result();
                                    if verify != X509VerifyResult::OK {
                                        Err(io::Error::other(format!("{} {}", stream.error(), verify)))
                                    } else {
                                        Err(io::Error::other(stream.error().to_string()))
                                    }
                                }
                                _ => Err(io::Error::other("TLS handshake failed")),
                            },
                        };
                    }
                    Err(io::Error::from(WouldBlock))
                }
                State::Drain(stream_and_buf) => {
                    let (mut stream, buffer, written) = stream_and_buf
                        .take()
                        .ok_or_else(|| io::Error::other("stream not present"))?;
                    let mut from = written;
                    let remaining = &buffer[from..];
                    if remaining.is_empty() {
                        stream.flush()?;
                        self.plaintext_pending = stream.ssl().pending() > 0;
                        self.state = State::Stream(stream);
                    } else {
                        from += stream.write(remaining)?;
                        self.state = State::Drain(Some((stream, buffer, from)));
                    }
                    Err(io::Error::from(WouldBlock))
                }
                State::Stream(stream) => {
                    let result = stream.read(buf);
                    self.plaintext_pending = stream.ssl().pending() > 0;
                    result
                }
            }
        }
    }

    impl<S: Read + Write> Write for TlsStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match &mut self.state {
                State::Handshake(stream_and_buf) => {
                    let (_, buffer) = stream_and_buf.as_mut().unwrap();
                    buffer.extend_from_slice(buf);
                    Ok(buf.len())
                }
                State::Drain(stream_and_buf) => {
                    let (_, buffer, _) = stream_and_buf.as_mut().unwrap();
                    buffer.extend_from_slice(buf);
                    Ok(buf.len())
                }
                State::Stream(stream) => stream.write(buf),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            match &mut self.state {
                State::Handshake(_) => Ok(()),
                State::Drain(_) => Ok(()),
                State::Stream(stream) => stream.flush(),
            }
        }
    }

    pub(super) fn build_connector(configure: impl FnOnce(&mut TlsConfig)) -> io::Result<TlsConnector> {
        let mut builder = SslConnector::builder(SslMethod::tls_client()).map_err(io::Error::other)?;
        builder.setup_default_keylog_policy();
        let mut tls_config = TlsConfig {
            openssl_config: builder,
        };
        configure(&mut tls_config);
        Ok(TlsConnector::from(tls_config.openssl_config.build()))
    }

    impl<S: Read + Write + Debug> TlsStream<S> {
        /// Start a TLS session over `stream` using the shared `connector`. This creates the
        /// connection's `SSL` object from the connector's context and sends the first handshake
        /// flight if the stream accepts it.
        pub fn connect(stream: S, server_name: &str, connector: &TlsConnector) -> io::Result<TlsStream<S>> {
            match connector.as_openssl().connect(server_name, stream) {
                Ok(stream) => {
                    let plaintext_pending = stream.ssl().pending() > 0;
                    Ok(Self {
                        state: State::Stream(stream),
                        plaintext_pending,
                    })
                }
                Err(HandshakeError::WouldBlock(mid_handshake)) => Ok(Self {
                    state: State::Handshake(Some((mid_handshake, Vec::with_capacity(4096)))),
                    plaintext_pending: false,
                }),
                Err(e) => Err(io::Error::other(e.to_string())),
            }
        }

        /// Start a TLS session using [`TlsConnector::shared_default`].
        pub fn new(stream: S, server_name: &str) -> io::Result<TlsStream<S>> {
            Self::connect(stream, server_name, TlsConnector::shared_default()?)
        }
    }

    impl<S> TlsStream<S> {
        /// The connection's OpenSSL session, available unless a handshake transition failed.
        pub fn ssl(&self) -> Option<&SslRef> {
            match &self.state {
                State::Handshake(stream_and_buf) => stream_and_buf.as_ref().map(|(stream, _)| stream.ssl()),
                State::Drain(stream_and_buf) => stream_and_buf.as_ref().map(|(stream, ..)| stream.ssl()),
                State::Stream(stream) => Some(stream.ssl()),
            }
        }
    }

    impl<S: ConnectionInfoProvider> ConnectionInfoProvider for TlsStream<S> {
        fn connection_info(&self) -> &ConnectionInfo {
            self.state.connection_info()
        }
    }
}

/// Trait to convert underlying stream into [TlsStream].
pub trait IntoTlsStream: Sized {
    /// Convert underlying stream into [TlsStream] using [`TlsConnector::shared_default`].
    ///
    /// ## Examples
    /// ```no_run
    /// use boomnet::stream::tcp::TcpStream;
    /// use boomnet::stream::tls::IntoTlsStream;
    ///
    /// let tls = TcpStream::try_from(("127.0.0.1", 4222)).unwrap().into_tls_stream();
    /// ```
    fn into_tls_stream(self) -> io::Result<TlsStream<Self>> {
        self.into_tls_stream_with(TlsConnector::shared_default()?)
    }

    /// Convert underlying stream into [TlsStream] using a shared [`TlsConnector`]. The server name
    /// is the stream's host.
    ///
    /// ## Examples
    ///
    /// Build the connector once, without server certificate verification, and reuse it.
    /// ```no_run
    /// use boomnet::stream::tcp::TcpStream;
    /// use boomnet::stream::tls::{IntoTlsStream, TlsConfigExt, TlsConnector};
    ///
    /// let connector = TlsConnector::new(|config| config.with_no_cert_verification()).unwrap();
    /// let tls = TcpStream::try_from(("127.0.0.1", 4222)).unwrap().into_tls_stream_with(&connector);
    /// ```
    fn into_tls_stream_with(self, connector: &TlsConnector) -> io::Result<TlsStream<Self>>;
}

impl<T> IntoTlsStream for T
where
    T: Read + Write + Debug + ConnectionInfoProvider,
{
    fn into_tls_stream_with(self, connector: &TlsConnector) -> io::Result<TlsStream<Self>> {
        let server_name = SmallString::<[u8; MAX_SERVER_NAME_LEN_BEFORE_SPILL]>::from(self.connection_info().host());
        TlsStream::connect(self, &server_name, connector)
    }
}

#[allow(clippy::large_enum_variant)]
pub enum TlsReadyStream<S> {
    Plain(S),
    Tls(TlsStream<S>),
}

impl<S: ReadHint> ReadHint for TlsReadyStream<S> {
    #[inline]
    fn read_hint(&self) -> bool {
        match self {
            TlsReadyStream::Plain(stream) => stream.read_hint(),
            TlsReadyStream::Tls(stream) => stream.read_hint(),
        }
    }
}

impl<S: Read + Write> Read for TlsReadyStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            TlsReadyStream::Plain(stream) => stream.read(buf),
            TlsReadyStream::Tls(stream) => stream.read(buf),
        }
    }
}

impl<S: Read + Write> Write for TlsReadyStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            TlsReadyStream::Plain(stream) => stream.write(buf),
            TlsReadyStream::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => stream.flush(),
            TlsReadyStream::Tls(stream) => stream.flush(),
        }
    }
}

impl<S: ConnectionInfoProvider> ConnectionInfoProvider for TlsReadyStream<S> {
    fn connection_info(&self) -> &ConnectionInfo {
        match self {
            TlsReadyStream::Plain(stream) => stream.connection_info(),
            TlsReadyStream::Tls(stream) => stream.connection_info(),
        }
    }
}

#[cfg(feature = "mio")]
impl<S: Source> Source for TlsReadyStream<S> {
    fn register(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => registry.register(stream, token, interests),
            TlsReadyStream::Tls(stream) => registry.register(stream, token, interests),
        }
    }

    fn reregister(&mut self, registry: &Registry, token: Token, interests: Interest) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => registry.reregister(stream, token, interests),
            TlsReadyStream::Tls(stream) => registry.reregister(stream, token, interests),
        }
    }

    fn deregister(&mut self, registry: &Registry) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => registry.deregister(stream),
            TlsReadyStream::Tls(stream) => registry.deregister(stream),
        }
    }
}

impl<S: Selectable> Selectable for TlsReadyStream<S> {
    fn connected(&mut self) -> io::Result<bool> {
        match self {
            TlsReadyStream::Plain(stream) => stream.connected(),
            TlsReadyStream::Tls(stream) => stream.connected(),
        }
    }

    fn make_writable(&mut self) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => stream.make_writable(),
            TlsReadyStream::Tls(stream) => stream.make_writable(),
        }
    }

    fn make_readable(&mut self) -> io::Result<()> {
        match self {
            TlsReadyStream::Plain(stream) => stream.make_readable(),
            TlsReadyStream::Tls(stream) => stream.make_readable(),
        }
    }
}

#[cfg(target_family = "unix")]
impl<S: AsRawFd> AsRawFd for TlsReadyStream<S> {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            TlsReadyStream::Plain(stream) => stream.as_raw_fd(),
            TlsReadyStream::Tls(stream) => stream.as_raw_fd(),
        }
    }
}
