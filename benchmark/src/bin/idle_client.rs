//! Opens connections, uses each one once, and keeps them open. Prints a line whenever the next
//! goal is reached, then waits for a line on stdin. At the end it uses every connection again,
//! to prove that the server kept them all.
//!
//! Usage: idle_client PORT CERT GOAL..., each goal higher than the one before. CERT is the
//! certificate (PEM) to trust for HTTPS, or empty for HTTP.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::Resumption;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use socket2::{Domain, Socket, Type};

trait Conn: Read + Write {}
impl<T: Read + Write> Conn for T {}

fn tls_config(cert: &str) -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let cert = CertificateDer::from_pem_file(cert).map_err(io::Error::other)?;
    roots.add(cert).map_err(io::Error::other)?;
    let mut config = ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Every connection is one of a new client, with a full handshake.
    config.resumption = Resumption::disabled();
    Ok(config.into())
}

/// The `n`th connection. Each 20000 have an address of their own: Linux needs milliseconds to find
/// a free port once half of those of an address are taken.
fn connect(port: u16, n: usize) -> io::Result<TcpStream> {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    let from = SocketAddr::from(([127, 0, 0, 1 + (n / 20_000) as u8], 0));
    sock.bind(&from.into())?;
    sock.connect(&SocketAddr::from(([127, 0, 0, 1], port)).into())?;
    Ok(sock.into())
}

fn request(sock: &mut dyn Conn) -> io::Result<()> {
    sock.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    let mut answer = Vec::new();
    while !answer.ends_with(b"Hello, World!") {
        let mut buf = [0; 1024];
        let n = sock.read(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        answer.extend_from_slice(&buf[..n]);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let (Some(port), Some(cert)) = (args.next(), args.next()) else {
        return Err(io::Error::other("usage: idle_client PORT CERT GOAL..."));
    };
    let port: u16 = port.parse().map_err(io::Error::other)?;
    let tls = (!cert.is_empty()).then(|| tls_config(&cert)).transpose()?;
    let goals = args.map(|goal| goal.parse());
    let goals: Vec<usize> = goals.collect::<Result<_, _>>().map_err(io::Error::other)?;
    // Connections are never closed, so a lower goal would be reported with too many open.
    if !goals.is_sorted_by(|a, b| a < b) {
        return Err(io::Error::other(
            "each goal must be higher than the one before",
        ));
    }
    let mut conns: Vec<Box<dyn Conn>> = Vec::new();
    for goal in goals {
        while conns.len() < goal {
            let sock = connect(port, conns.len())?;
            sock.set_read_timeout(Some(Duration::from_secs(10)))?;
            let mut sock: Box<dyn Conn> = match &tls {
                None => Box::new(sock),
                Some(config) => {
                    let name = ServerName::try_from("localhost").expect("a valid name");
                    let conn = ClientConnection::new(config.clone(), name);
                    Box::new(StreamOwned::new(conn.map_err(io::Error::other)?, sock))
                }
            };
            request(&mut *sock)?;
            conns.push(sock);
        }
        println!("{goal}");
        io::stdin().read_line(&mut String::new())?;
    }
    for sock in &mut conns {
        request(&mut **sock)?;
    }
    println!("all alive");
    Ok(())
}
