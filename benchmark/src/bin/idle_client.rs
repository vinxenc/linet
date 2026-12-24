//! Opens connections, uses each one once, and keeps them open. Prints a line whenever the next
//! goal is reached, then waits for a line on stdin. At the end it uses every connection again,
//! to prove that the server kept them all.
//!
//! Usage: idle_client GOAL..., each higher than the one before

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

fn request(sock: &mut TcpStream) -> io::Result<()> {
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
    let goals = std::env::args().skip(1).map(|goal| goal.parse());
    let goals: Vec<usize> = goals.collect::<Result<_, _>>().map_err(io::Error::other)?;
    // Connections are never closed, so a lower goal would be reported with too many open.
    if !goals.is_sorted_by(|a, b| a < b) {
        return Err(io::Error::other(
            "each goal must be higher than the one before",
        ));
    }
    let mut conns = Vec::new();
    for goal in goals {
        while conns.len() < goal {
            let mut sock = TcpStream::connect("127.0.0.1:8080")?;
            sock.set_read_timeout(Some(Duration::from_secs(10)))?;
            request(&mut sock)?;
            conns.push(sock);
        }
        println!("{goal}");
        io::stdin().read_line(&mut String::new())?;
    }
    for sock in &mut conns {
        request(sock)?;
    }
    println!("all alive");
    Ok(())
}
