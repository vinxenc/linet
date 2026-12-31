//! HTTPS: a [`ConnectionHandler`] around another one, which sees only plaintext.
//!
//! The backend knows nothing of TLS. For it the records are the bytes of the connection, so its
//! queue, its timeouts and the slow close work as without TLS. This is the only file that calls
//! rustls: version 0.24 replaces the API used here. See `docs/adr/0011-rustls.md`.

use std::collections::HashMap;
use std::io;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::task::Waker;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, MAX_INPUT, Readiness};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, UnbufferedServerConnection};
use rustls::sign::CertifiedKey;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};

/// For the whole handshake, and for a client to take the alert that ends its connection.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Plaintext that is encrypted at once: four full records.
const CHUNK: usize = 64 * 1024;
/// Room for what TLS adds to a `CHUNK`. Only a guess: rustls says if it needs more.
const OVERHEAD: usize = 256;

/// The certificates and settings of an HTTPS server. Cheap to clone.
///
/// Make one for all workers, not one each: they share the keys of the session tickets, so a client
/// can resume its session with any of them.
///
/// ```no_run
/// use linet_http::{Http1, Response, Tls};
/// use linet_io::Watermarks;
/// use linet_rt_tokio::serve;
///
/// # async fn worker(listener: std::net::TcpListener) -> std::io::Result<()> {
/// let tls = Tls::from_pem_files("cert.pem", "key.pem")?;
/// let http = Http1::new(async |_| Response::text("Hello, World!"));
/// serve(listener, Watermarks::default(), || tls.handler(http.handler())).await
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Tls {
    config: Arc<ServerConfig>,
}

impl Tls {
    /// Reads the certificate, followed by those that lead to its root, and its private key.
    pub fn from_pem_files(cert: impl AsRef<Path>, key: impl AsRef<Path>) -> io::Result<Self> {
        Self::from_pem_pairs([(cert, key)])
    }

    /// Like [`from_pem_files`](Self::from_pem_files), for several certificates, each with its key.
    ///
    /// A client gets the one for the name that it asks for (SNI). The names are those in the
    /// certificates (`subjectAltName`). An exact name wins over a wildcard like `*.example.com`, and
    /// for the same name the first certificate wins. The first of all is also for clients that ask
    /// for another name or for none.
    ///
    /// ```no_run
    /// # use linet_http::Tls;
    /// let tls = Tls::from_pem_pairs([
    ///     ("example.com.pem", "example.com.key"),
    ///     ("example.org.pem", "example.org.key"),
    /// ])?;
    /// # std::io::Result::Ok(())
    /// ```
    pub fn from_pem_pairs<C: AsRef<Path>, K: AsRef<Path>>(
        files: impl IntoIterator<Item = (C, K)>,
    ) -> io::Result<Self> {
        let provider = aws_lc_rs::default_provider();
        let read = |(cert, key): (C, K)| {
            let (cert, key) = (cert.as_ref(), key.as_ref());
            let certs = CertificateDer::pem_file_iter(cert)
                .and_then(Iterator::collect)
                .map_err(|e| in_file(cert, e))?;
            let key_der = PrivateKeyDer::from_pem_file(key).map_err(|e| in_file(key, e))?;
            CertifiedKey::from_der(certs, key_der, &provider).map_err(|e| in_file(cert, e))
        };
        let certs = files.into_iter().map(read).collect::<io::Result<_>>()?;
        Self::new(config(certs)?).map_err(io::Error::other)
    }

    /// For settings of your own, made with [`rustls`](crate::rustls).
    ///
    /// Two of them are always replaced. ALPN offers only `http/1.1`. Early data is off, because an
    /// attacker can send it again.
    ///
    /// Session tickets are off in a new `ServerConfig`: `ticketer` turns them on. Without them the
    /// server remembers only the last sessions, 256 if `session_storage` does not say otherwise.
    ///
    /// # Errors
    /// If rustls does not accept the `max_fragment_size`.
    pub fn new(mut config: ServerConfig) -> Result<Self, rustls::Error> {
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        config.max_early_data_size = 0;
        let config = Arc::new(config);
        UnbufferedServerConnection::new(config.clone())?; // now, not at the first client
        Ok(Self { config })
    }

    /// Puts TLS around the handler of a new connection.
    ///
    /// `inner` gets its first call, `on_open`, after the handshake. If that fails, it is just
    /// dropped. A client may also end the connection without the `close_notify` of TLS. `inner`
    /// cannot tell the difference, so its protocol has to know where a message ends, as HTTP does.
    pub fn handler(&self, inner: Box<dyn ConnectionHandler>) -> Box<dyn ConnectionHandler> {
        let conn = UnbufferedServerConnection::new(self.config.clone());
        Box::new(TlsHandler {
            inner,
            session: Session {
                conn: conn.expect("`new` has checked the config"),
                incoming: Vec::new(),
                plain: Vec::new(),
                peer_closed: false,
                read_closed: false,
                opened: false,
                has_timeout: false,
                draining: false,
                ended: false,
                failed: false,
            },
        })
    }
}

fn in_file(path: &Path, error: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {error}", path.display()))
}

/// The settings for these certificates, with session tickets.
fn config(certs: Vec<CertifiedKey>) -> io::Result<ServerConfig> {
    // The provider by name: the default of the process may be missing, or not clear.
    let mut config = ServerConfig::builder_with_provider(aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(ByName::new(certs)?));
    config.ticketer = aws_lc_rs::Ticketer::new().map_err(io::Error::other)?;
    Ok(config)
}

/// Finds the certificate for the name that a client asks for.
#[derive(Debug)]
struct ByName {
    /// Names in lower case, also wildcards as they are in the certificate: `*.example.com`.
    names: HashMap<String, Arc<CertifiedKey>>,
    first: Arc<CertifiedKey>,
}

impl ByName {
    fn new(certs: Vec<CertifiedKey>) -> io::Result<Self> {
        let certs: Vec<_> = certs.into_iter().map(Arc::new).collect();
        let first = certs.first().ok_or_else(|| {
            let kind = io::ErrorKind::InvalidInput;
            io::Error::new(kind, "at least one certificate is needed")
        })?;
        let mut names = HashMap::new();
        for cert in &certs {
            let der = cert.end_entity_cert().map_err(io::Error::other)?;
            let parsed = webpki::EndEntityCert::try_from(der).map_err(io::Error::other)?;
            // Only to choose one. If it is valid for the name is for the client to check.
            for name in parsed.valid_dns_names() {
                let name = name.to_ascii_lowercase();
                names.entry(name).or_insert_with(|| cert.clone());
            }
        }
        let first = first.clone();
        Ok(Self { names, first })
    }

    fn find(&self, name: &str) -> Option<&Arc<CertifiedKey>> {
        self.names.get(name).or_else(|| {
            let (_, parent) = name.split_once('.')?; // a wildcard is for exactly one label
            self.names.get(&format!("*.{parent}"))
        })
    }
}

impl ResolvesServerCert for ByName {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // rustls has the name in lower case.
        let found = hello.server_name().and_then(|name| self.find(name));
        Some(found.unwrap_or(&self.first).clone())
    }
}

struct TlsHandler {
    inner: Box<dyn ConnectionHandler>,
    session: Session,
}

/// All of a connection except its handler.
struct Session {
    conn: UnbufferedServerConnection,
    /// The start of a record, or of a message of the handshake. rustls changes these bytes in place
    /// and remembers positions in them, so every call needs them, and the backend cannot keep them.
    // ponytail: a copy of all that arrives. If that shows in a benchmark, use one buffer per worker
    // and keep only the rest here.
    incoming: Vec<u8>,
    /// Decrypted, and not consumed by the handler yet.
    plain: Vec<u8>,
    /// The peer sent `close_notify`. What comes after it does not count.
    peer_closed: bool,
    /// The handler may know that the peer is done: it has seen all bytes before that.
    read_closed: bool,
    /// The handshake is over, and the handler had its `on_open`.
    opened: bool,
    /// The handler has set a timeout. If not, the one that is due belongs to the handshake.
    has_timeout: bool,
    draining: bool,
    /// Shut down or stopped: nothing more is read or written.
    ended: bool,
    /// `ended` by an error of TLS, not by the handler.
    failed: bool,
}

/// What to do once the output of TLS itself is written.
enum Then<'a> {
    Nothing,
    Send(&'a [u8]),
    Close,
}

impl Session {
    /// Decrypts what has arrived, unless the handler has left too much already. The backend then
    /// keeps the rest, and stops reading at some point.
    fn receive(&mut self, io: &mut dyn IoContext) {
        let arrived = io.read_buf();
        if !arrived.is_empty() && self.plain.len() < MAX_INPUT {
            let n = arrived.len();
            if !self.peer_closed {
                self.incoming.extend_from_slice(arrived);
            }
            io.consume(n);
            if !self.peer_closed {
                self.advance(io, Then::Nothing);
            }
        }
        let end = io.readiness().contains(Readiness::READ_CLOSED) && io.read_buf().is_empty();
        self.read_closed |= self.peer_closed || end;
    }

    /// Lets rustls work until it needs more input. It can have output of its own at any time, e.g.
    /// session tickets or new keys.
    fn advance(&mut self, io: &mut dyn IoContext, then: Then) {
        let (mut out, mut used, mut failed) = (Vec::new(), 0, false);
        loop {
            let UnbufferedStatus { discard, state } =
                self.conn.process_tls_records(&mut self.incoming[used..]);
            used += discard;
            match state {
                Ok(ConnectionState::EncodeTlsData(mut data)) => {
                    append(&mut out, OVERHEAD, |buf| {
                        data.encode(buf).map_err(|e| match e {
                            EncodeError::InsufficientSize(e) => Some(e),
                            EncodeError::AlreadyEncoded => None,
                        })
                    });
                }
                _ if failed => break,
                Err(_) => failed = true,
                Ok(ConnectionState::TransmitTlsData(data)) => data.done(), // below, in order
                Ok(ConnectionState::ReadTraffic(mut traffic)) => {
                    while let Some(Ok(record)) = traffic.next_record() {
                        used += record.discard;
                        self.plain.extend_from_slice(record.payload);
                    }
                }
                Ok(ConnectionState::PeerClosed) => self.peer_closed = true,
                Ok(ConnectionState::WriteTraffic(mut traffic)) => {
                    let size = |e| match e {
                        EncryptError::InsufficientSize(e) => Some(e),
                        EncryptError::EncryptExhausted => None,
                    };
                    let done = match then {
                        Then::Nothing => true,
                        Then::Send(plain) => append(&mut out, plain.len() + OVERHEAD, |buf| {
                            traffic.encrypt(plain, buf).map_err(size)
                        }),
                        Then::Close => append(&mut out, OVERHEAD, |buf| {
                            traffic.queue_close_notify(buf).map_err(size)
                        }),
                    };
                    failed = !done;
                    break;
                }
                _ => break, // more input is needed
            }
            // After an error only the alert is left. Without one, rustls would read the wrong bytes
            // again, and panics in debug builds.
            if failed && !self.conn.wants_write() {
                break;
            }
        }
        self.incoming.drain(..used);
        if self.incoming.is_empty() || self.peer_closed {
            self.incoming = Vec::new(); // idle connections hold nothing
        }
        if !out.is_empty() {
            io.write(&out);
        }
        if failed {
            (self.ended, self.failed) = (true, true);
            io.set_timeout(HANDSHAKE_TIMEOUT);
            io.shutdown(); // not `stop`, which would drop the alert
        }
    }
}

/// Lets `write` fill the end of `out`, with more room if it asks for that. False if it fails.
fn append(
    out: &mut Vec<u8>,
    mut room: usize,
    mut write: impl FnMut(&mut [u8]) -> Result<usize, Option<InsufficientSizeError>>,
) -> bool {
    let start = out.len();
    loop {
        out.resize(start + room, 0);
        let result = write(&mut out[start..]);
        out.truncate(start + *result.as_ref().unwrap_or(&0));
        match result {
            Ok(_) => return true,
            Err(Some(e)) if e.required_size > room => room = e.required_size,
            Err(_) => return false,
        }
    }
}

impl TlsHandler {
    /// Calls the handler, and then the one that it passes the connection on to, if any: that must
    /// not reach the backend, which would leave TLS out.
    fn call(
        &mut self,
        io: &mut dyn IoContext,
        call: impl FnOnce(&mut dyn ConnectionHandler, &mut dyn IoContext),
    ) {
        let session = &mut self.session;
        let mut next = None;
        call(
            &mut *self.inner,
            &mut TlsIo {
                session,
                io,
                next: &mut next,
            },
        );
        while !self.session.ended
            && let Some(new) = next.take()
        {
            self.inner = new;
            let session = &mut self.session;
            session.has_timeout = false;
            let mut io = TlsIo {
                session,
                io,
                next: &mut next,
            };
            self.inner.on_open(&mut io);
            if io.is_active() && (!io.session.plain.is_empty() || io.session.read_closed) {
                self.inner.on_data(&mut io);
            }
            if io.is_active() && io.session.draining {
                self.inner.on_drain(&mut io);
            }
        }
    }

    /// Decrypts and calls the handler, for as long as there is something new. Also after each other
    /// call: if the handler has taken some input, there may be room for what the backend kept.
    fn pump(&mut self, io: &mut dyn IoContext) {
        while !self.session.ended {
            let (had, was_closed) = (self.session.plain.len(), self.session.read_closed);
            self.session.receive(io);
            let session = &mut self.session;
            if session.ended {
                return;
            }
            if !session.opened {
                if session.conn.is_handshaking() {
                    if session.read_closed {
                        session.ended = true;
                        io.stop();
                    }
                    return;
                }
                session.opened = true;
                self.call(io, |inner, io| inner.on_open(io));
            }
            let session = &self.session;
            let is_new = session.plain.len() > had || session.read_closed != was_closed;
            if session.ended || !is_new {
                return;
            }
            self.call(io, |inner, io| inner.on_data(io));
        }
    }
}

impl ConnectionHandler for TlsHandler {
    fn on_open(&mut self, io: &mut dyn IoContext) {
        io.set_timeout(HANDSHAKE_TIMEOUT);
    }

    fn on_data(&mut self, io: &mut dyn IoContext) {
        self.pump(io);
    }

    fn on_writable(&mut self, io: &mut dyn IoContext) {
        if self.session.opened {
            self.call(io, |inner, io| inner.on_writable(io));
            self.pump(io);
        }
    }

    fn on_wake(&mut self, io: &mut dyn IoContext) {
        // In the handshake it is from a handler that had the connection before this one.
        if self.session.opened {
            self.call(io, |inner, io| inner.on_wake(io));
            self.pump(io);
        }
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        if !self.session.opened || self.session.failed {
            self.session.ended = true;
            io.stop();
        } else if self.session.has_timeout {
            self.call(io, |inner, io| inner.on_timeout(io));
            self.pump(io);
        }
    }

    fn on_drain(&mut self, io: &mut dyn IoContext) {
        self.session.draining = true;
        if self.session.opened {
            self.call(io, |inner, io| inner.on_drain(io));
            self.pump(io);
        } else {
            self.session.ended = true; // no request has begun
            io.shutdown();
        }
    }

    fn on_close(&mut self) {
        if self.session.opened {
            self.inner.on_close();
        }
    }
}

/// What the handler sees: plaintext in both directions.
struct TlsIo<'a> {
    session: &'a mut Session,
    io: &'a mut dyn IoContext,
    next: &'a mut Option<Box<dyn ConnectionHandler>>,
}

impl TlsIo<'_> {
    /// The handler still has the connection.
    fn is_active(&self) -> bool {
        !self.session.ended && self.next.is_none()
    }
}

impl IoContext for TlsIo<'_> {
    fn read_buf(&self) -> &[u8] {
        &self.session.plain
    }

    fn consume(&mut self, n: usize) {
        let plain = &mut self.session.plain;
        plain.drain(..n.min(plain.len()));
        if plain.is_empty() {
            *plain = Vec::new(); // idle connections hold nothing
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(CHUNK) {
            if self.session.ended {
                return;
            }
            self.session.advance(self.io, Then::Send(chunk));
        }
    }

    fn readiness(&self) -> Readiness {
        let mut ready = self.io.readiness();
        ready.remove(Readiness::READ_CLOSED);
        if self.session.read_closed {
            ready |= Readiness::READ_CLOSED;
        }
        ready
    }

    fn set_timeout(&mut self, after: Duration) {
        self.session.has_timeout = true;
        self.io.set_timeout(after);
    }

    fn waker(&self) -> Waker {
        self.io.waker()
    }

    fn upgrade(&mut self, handler: Box<dyn ConnectionHandler>) {
        *self.next = Some(handler);
    }

    fn shutdown(&mut self) {
        if !mem::replace(&mut self.session.ended, true) {
            self.session.advance(self.io, Then::Close);
            self.io.shutdown();
        }
    }

    fn stop(&mut self) {
        self.session.ended = true;
        self.io.stop();
    }
}

/// Unit tests: a real client of rustls and a fake connection, so that every split can be played.
#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::rc::Rc;

    use rustls::server::NoServerSessionStorage;
    use rustls::version::{TLS12, TLS13};
    use rustls::{CertificateError, ClientConfig, ClientConnection, HandshakeKind};
    use rustls::{RootCertStore, SupportedProtocolVersion};

    use super::*;

    #[derive(Default)]
    struct FakeIo {
        input: Vec<u8>,
        output: Vec<u8>,
        read_closed: bool,
        timeout: Option<Duration>,
        closing: bool,
        stopped: bool,
    }

    impl IoContext for FakeIo {
        fn read_buf(&self) -> &[u8] {
            &self.input
        }

        fn consume(&mut self, n: usize) {
            self.input.drain(..n);
        }

        fn write(&mut self, bytes: &[u8]) {
            assert!(!self.closing, "nothing is written after the end");
            self.output.extend_from_slice(bytes);
        }

        fn readiness(&self) -> Readiness {
            if self.read_closed {
                Readiness::WRITABLE | Readiness::READ_CLOSED
            } else {
                Readiness::WRITABLE
            }
        }

        fn set_timeout(&mut self, after: Duration) {
            self.timeout = Some(after);
        }

        fn waker(&self) -> Waker {
            Waker::noop().clone()
        }

        fn upgrade(&mut self, _handler: Box<dyn ConnectionHandler>) {
            panic!("the new handler would not be behind TLS");
        }

        fn shutdown(&mut self) {
            self.closing = true;
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    /// The calls that all handlers of a test got.
    type Log = Rc<RefCell<Vec<&'static str>>>;

    /// Sends back what it gets, if that does not begin with one of the commands in `on_data`.
    struct Echo {
        log: Log,
        /// Leaves its input until `on_wake`.
        hold: bool,
    }

    impl Echo {
        fn log(&self, call: &'static str) {
            self.log.borrow_mut().push(call);
        }

        fn echo(io: &mut dyn IoContext) {
            let data = io.read_buf().to_vec();
            io.consume(data.len());
            io.write(&data);
        }
    }

    impl ConnectionHandler for Echo {
        fn on_open(&mut self, _io: &mut dyn IoContext) {
            self.log("open");
        }

        fn on_data(&mut self, io: &mut dyn IoContext) {
            if io.readiness().contains(Readiness::READ_CLOSED) {
                self.log("end");
            }
            if self.hold {
                return;
            }
            match io.read_buf() {
                b"bye" => {
                    io.write(b"bye!");
                    io.shutdown();
                    io.shutdown(); // once more changes nothing
                    io.write(b"too late");
                }
                b"stop" => io.stop(),
                b"timeout" => io.set_timeout(Duration::from_secs(1)),
                [b'>', ..] => {
                    io.consume(1);
                    io.upgrade(Box::new(Echo {
                        log: self.log.clone(),
                        hold: false,
                    }));
                }
                _ => Self::echo(io),
            }
        }

        fn on_writable(&mut self, _io: &mut dyn IoContext) {
            self.log("writable");
        }

        fn on_wake(&mut self, io: &mut dyn IoContext) {
            self.log("wake");
            io.waker().wake();
            Self::echo(io);
        }

        fn on_timeout(&mut self, io: &mut dyn IoContext) {
            self.log("timeout");
            io.stop();
        }

        fn on_drain(&mut self, _io: &mut dyn IoContext) {
            self.log("drain");
        }

        fn on_close(&mut self) {
            self.log("close");
        }
    }

    /// A certificate for these names, signed by itself.
    fn certified(names: &[&str]) -> CertifiedKey {
        let names: Vec<_> = names.iter().map(|name| name.to_string()).collect();
        let made = rcgen::generate_simple_self_signed(names).unwrap();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        let cert = made.cert.der().clone();
        CertifiedKey::from_der(vec![cert], key, &aws_lc_rs::default_provider()).unwrap()
    }

    /// The settings of a client that trusts these certificates.
    fn trusting(
        certs: &[CertifiedKey],
        version: &'static SupportedProtocolVersion,
    ) -> ClientConfig {
        let mut roots = RootCertStore::empty();
        for cert in certs {
            roots.add(cert.cert[0].clone()).unwrap();
        }
        ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth()
    }

    /// A client and a server that has `Echo` behind TLS.
    struct Pair {
        client: ClientConnection,
        server: Box<dyn ConnectionHandler>,
        io: FakeIo,
        log: Log,
    }

    impl Pair {
        fn new() -> Self {
            Self::with(&TLS13, &[b"h2", b"http/1.1"], false)
        }

        fn with(version: &'static SupportedProtocolVersion, alpn: &[&[u8]], hold: bool) -> Self {
            let certs = vec![certified(&["localhost"])];
            let mut client = trusting(&certs, version);
            client.alpn_protocols = alpn.iter().map(|name| name.to_vec()).collect();
            let tls = Tls::new(config(certs).unwrap()).unwrap();
            Self::connect(&tls, &client.into(), "localhost", hold)
        }

        fn connect(tls: &Tls, client: &Arc<ClientConfig>, name: &str, hold: bool) -> Self {
            let log = Log::default();
            let mut server = tls.handler(Box::new(Echo {
                log: log.clone(),
                hold,
            }));
            let name = name.to_owned().try_into().unwrap();
            let client = ClientConnection::new(client.clone(), name).unwrap();
            let mut io = FakeIo::default();
            server.on_open(&mut io);
            Self {
                client,
                server,
                io,
                log,
            }
        }

        /// What the client has to send.
        fn records(&mut self) -> Vec<u8> {
            let mut bytes = Vec::new();
            while self.client.wants_write() {
                self.client.write_tls(&mut bytes).unwrap();
            }
            bytes
        }

        /// Moves bytes in both directions, to the server at most `step` at once, until both wait.
        /// Returns what the client could decrypt.
        fn exchange(&mut self, step: usize) -> Result<Vec<u8>, rustls::Error> {
            let mut got = Vec::new();
            loop {
                let records = self.records();
                let output = mem::take(&mut self.io.output);
                if records.is_empty() && output.is_empty() {
                    return Ok(got);
                }
                for part in records.chunks(step) {
                    self.io.input.extend_from_slice(part);
                    self.server.on_data(&mut self.io);
                }
                let mut output = &output[..];
                while !output.is_empty() {
                    self.client.read_tls(&mut output).unwrap();
                    self.client.process_new_packets()?;
                    let _ = self.client.reader().read_to_end(&mut got); // `WouldBlock` at the end
                }
            }
        }

        fn send(&mut self, bytes: &[u8]) -> Vec<u8> {
            self.client.writer().write_all(bytes).unwrap();
            self.exchange(usize::MAX).unwrap()
        }

        #[track_caller]
        fn assert_log(&self, calls: &[&str]) {
            assert_eq!(*self.log.borrow(), calls);
        }
    }

    #[test]
    fn works_with_records_split_at_every_byte() {
        for version in [&TLS12, &TLS13] {
            let mut pair = Pair::with(version, &[b"h2", b"http/1.1"], false);
            pair.client.writer().write_all(b"hello").unwrap();
            assert_eq!(pair.exchange(1).unwrap(), b"hello");
            assert_eq!(pair.client.alpn_protocol(), Some(&b"http/1.1"[..]));
            assert_eq!(pair.client.protocol_version(), Some(version.version));
            assert_eq!(pair.send(b"again"), b"again");
            pair.assert_log(&["open"]);
        }
    }

    #[test]
    fn a_message_of_the_handshake_can_be_split_over_records() {
        let mut pair = Pair::new();
        let hello = pair.records();
        // Each part of the message gets a header of its own: type, version and length.
        for part in hello[5..].chunks(100) {
            pair.io.input.extend_from_slice(&hello[..3]);
            pair.io.input.extend((part.len() as u16).to_be_bytes());
            pair.io.input.extend_from_slice(part);
            pair.server.on_data(&mut pair.io);
        }
        assert_eq!(pair.send(b"hello"), b"hello");

        // The server cannot go on with a message that has a record of another type in it.
        let mut pair = Pair::new();
        let hello = pair.records();
        pair.io.input = [&hello[..3], &[0, 9], &hello[5..14], b"\x17\x03\x03\0\x01x"].concat();
        pair.server.on_data(&mut pair.io);
        assert!(pair.io.closing);
        pair.assert_log(&[]);
    }

    /// rustls checks this. Without that, one client could fill the memory with `incoming`.
    #[test]
    fn a_huge_message_of_the_handshake_is_refused_at_its_start() {
        let mut pair = Pair::new();
        // The first 4 bytes of a `ClientHello` of 16 MiB.
        pair.io.input = b"\x16\x03\x01\0\x04\x01\xff\xff\xff".to_vec();
        pair.server.on_data(&mut pair.io);
        assert!(pair.io.closing);
        pair.assert_log(&[]);
    }

    #[test]
    fn a_client_without_alpn_is_served_and_one_with_only_h2_gets_an_alert() {
        assert_eq!(Pair::with(&TLS13, &[], false).send(b"hello"), b"hello");

        let mut pair = Pair::with(&TLS13, &[b"h2"], false);
        let error = pair.exchange(usize::MAX).unwrap_err();
        let alert = rustls::AlertDescription::NoApplicationProtocol;
        assert_eq!(error, rustls::Error::AlertReceived(alert));
        assert!(pair.io.closing);
        pair.assert_log(&[]);
    }

    #[test]
    fn output_of_many_records_arrives_complete() {
        let mut pair = Pair::new();
        pair.client.set_buffer_limit(None);
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        assert!(pair.send(&data) == data, "echoed bytes differ");
    }

    #[test]
    fn plain_http_ends_the_handshake() {
        let mut pair = Pair::new();
        pair.io.input = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".to_vec();
        pair.server.on_data(&mut pair.io);
        assert!(pair.io.closing && !pair.io.output.is_empty(), "an alert");
        // A client that does not take the alert is not waited for.
        assert_eq!(pair.io.timeout, Some(HANDSHAKE_TIMEOUT));
        pair.server.on_timeout(&mut pair.io);
        assert!(pair.io.stopped);
        pair.server.on_close();
        pair.assert_log(&[]);
    }

    #[test]
    fn a_changed_record_never_reaches_the_handler() {
        let mut pair = Pair::new();
        pair.exchange(usize::MAX).unwrap();
        pair.client.writer().write_all(b"hello").unwrap();
        let mut records = pair.records();
        *records.last_mut().unwrap() ^= 1;
        pair.io.input = records;
        pair.server.on_data(&mut pair.io);
        assert!(pair.exchange(usize::MAX).is_err(), "an alert");
        assert!(pair.io.closing);
        pair.server.on_close();
        pair.assert_log(&["open", "close"]);
    }

    #[test]
    fn a_handler_that_takes_no_input_is_not_flooded() {
        let mut pair = Pair::with(&TLS13, &[], true);
        pair.exchange(usize::MAX).unwrap();
        pair.client.set_buffer_limit(None);
        let data = vec![7; MAX_INPUT];
        pair.client.writer().write_all(&data).unwrap();
        pair.exchange(usize::MAX).unwrap();
        assert!(pair.io.input.is_empty());

        pair.client.writer().write_all(b"more").unwrap();
        pair.client.send_close_notify();
        pair.exchange(usize::MAX).unwrap();
        assert!(!pair.io.input.is_empty(), "stays in the backend");
        pair.io.read_closed = true; // not to be told before the bytes above are
        pair.server.on_data(&mut pair.io);
        pair.assert_log(&["open"]);

        pair.server.on_wake(&mut pair.io); // takes all, so the rest follows without an event
        pair.assert_log(&["open", "wake", "end"]);
        pair.server.on_wake(&mut pair.io);
        assert_eq!(
            pair.exchange(usize::MAX).unwrap().len(),
            data.len() + "more".len()
        );
    }

    #[test]
    fn the_end_is_told_once_with_or_without_close_notify() {
        let mut pair = Pair::new();
        assert_eq!(pair.send(b"hello"), b"hello");
        pair.client.send_close_notify();
        pair.exchange(usize::MAX).unwrap();
        pair.io.input = b"does not count".to_vec();
        pair.io.read_closed = true;
        pair.server.on_data(&mut pair.io);
        assert!(pair.io.input.is_empty());
        pair.assert_log(&["open", "end"]);

        let mut pair = Pair::new();
        pair.exchange(usize::MAX).unwrap();
        pair.io.read_closed = true;
        pair.server.on_data(&mut pair.io);
        pair.assert_log(&["open", "end"]);

        let mut pair = Pair::new();
        pair.io.read_closed = true; // in the handshake
        pair.server.on_data(&mut pair.io);
        assert!(pair.io.stopped);
        pair.assert_log(&[]);
    }

    #[test]
    fn shutdown_sends_close_notify_after_the_output() {
        let mut pair = Pair::new();
        assert_eq!(pair.send(b"bye"), b"bye!");
        let state = pair.client.process_new_packets().unwrap();
        assert!(state.peer_has_closed() && pair.io.closing);

        let mut pair = Pair::new();
        pair.send(b"stop");
        assert!(pair.io.stopped && !pair.io.closing);
    }

    #[test]
    fn the_timeout_of_the_handshake_is_not_told_to_the_handler() {
        let mut pair = Pair::new();
        assert_eq!(pair.io.timeout, Some(HANDSHAKE_TIMEOUT));
        pair.server.on_writable(&mut pair.io);
        pair.server.on_wake(&mut pair.io); // nor is this
        pair.server.on_timeout(&mut pair.io);
        assert!(pair.io.stopped);
        pair.assert_log(&[]);

        let mut pair = Pair::new();
        pair.exchange(usize::MAX).unwrap();
        pair.server.on_timeout(&mut pair.io); // `Echo` has not asked for one
        assert!(!pair.io.stopped);
        pair.send(b"timeout");
        pair.server.on_writable(&mut pair.io);
        pair.server.on_timeout(&mut pair.io);
        assert!(pair.io.stopped);
        pair.assert_log(&["open", "writable", "timeout"]);
    }

    #[test]
    fn a_stop_of_the_server_ends_an_open_handshake() {
        let mut pair = Pair::new();
        pair.server.on_drain(&mut pair.io);
        assert!(pair.io.closing);
        pair.assert_log(&[]);

        let mut pair = Pair::new();
        pair.exchange(usize::MAX).unwrap();
        pair.server.on_drain(&mut pair.io);
        assert!(!pair.io.closing);
        pair.assert_log(&["open", "drain"]);
    }

    #[test]
    fn the_next_handler_is_behind_tls_too_and_gets_the_rest() {
        let mut pair = Pair::new();
        pair.exchange(usize::MAX).unwrap();
        pair.server.on_drain(&mut pair.io);
        assert_eq!(pair.send(b">hello"), b"hello");
        pair.assert_log(&["open", "drain", "open", "drain"]);
        assert_eq!(pair.send(b"again"), b"again");
    }

    #[test]
    fn a_client_gets_the_certificate_for_the_name_it_asks_for() {
        let names: [&[&str]; 4] = [
            &["first.test"],
            &["*.example.com"],
            &["Shop.Example.com", "example.org"],
            &["example.org"], // never used: the one before has the name too
        ];
        let certs = names.map(certified).to_vec();
        let mut client = trusting(&certs, &TLS13);
        client.resumption = rustls::client::Resumption::disabled();
        let mut no_sni = client.clone();
        no_sni.enable_sni = false;
        let (client, no_sni) = (Arc::new(client), Arc::new(no_sni));
        let tls = Tls::new(config(certs.clone()).unwrap()).unwrap();

        for (client, name, index) in [
            (&client, "first.test", 0),
            (&client, "www.example.com", 1),
            (&client, "shop.example.com", 2), // not the wildcard, which comes first
            (&client, "SHOP.example.com", 2),
            (&client, "example.org", 2),
            (&no_sni, "first.test", 0),
        ] {
            let mut pair = Pair::connect(&tls, client, name, false);
            assert_eq!(pair.send(b"hello"), b"hello", "{name}");
            let got = pair.client.peer_certificates().unwrap();
            assert_eq!(got, certs[index].cert, "{name}");
        }
        // The client refuses the first certificate, which it gets for all other names.
        for name in ["other.test", "example.com", "a.b.example.com", "com"] {
            let mut pair = Pair::connect(&tls, &client, name, false);
            let error = pair.exchange(usize::MAX).unwrap_err();
            let rustls::Error::InvalidCertificate(CertificateError::NotValidForNameContext {
                presented,
                ..
            }) = error
            else {
                panic!("{name}: {error}");
            };
            assert!(presented[0].contains("first.test"), "{name}: {presented:?}");
        }
        assert!(config(Vec::new()).is_err(), "no certificate at all");
    }

    #[test]
    fn a_ticket_resumes_a_session_that_the_server_has_not_kept() {
        for version in [&TLS12, &TLS13] {
            let certs = vec![certified(&["localhost"])];
            let client = trusting(&certs, version).into();
            let mut config = config(certs).unwrap();
            config.session_storage = Arc::new(NoServerSessionStorage {});
            let tls = Tls::new(config).unwrap();
            for kind in [HandshakeKind::Full, HandshakeKind::Resumed] {
                let mut pair = Pair::connect(&tls, &client, "localhost", false);
                pair.client.writer().write_all(b"hello").unwrap();
                assert_eq!(pair.exchange(1).unwrap(), b"hello");
                assert_eq!(pair.client.handshake_kind(), Some(kind), "{version:?}");
                pair.assert_log(&["open"]);
            }
        }
    }

    #[test]
    fn files_that_cannot_be_used_are_an_error() {
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let dir = std::env::temp_dir().join(format!("linet-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, made.cert.pem()).unwrap();
        std::fs::write(&key, made.signing_key.serialize_pem()).unwrap();
        assert!(Tls::from_pem_files(&cert, &key).is_ok());
        assert!(Tls::from_pem_files(&key, &key).is_err(), "no certificate");
        assert!(Tls::from_pem_files(&cert, &cert).is_err(), "no key");
        let error = Tls::from_pem_files(&cert, dir.join("none")).unwrap_err();
        assert!(error.to_string().contains("none"), "{error}");
        assert!(Tls::from_pem_pairs([(&cert, &key), (&cert, &key)]).is_ok());
        assert!(Tls::from_pem_pairs([(&cert, &key), (&key, &key)]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
