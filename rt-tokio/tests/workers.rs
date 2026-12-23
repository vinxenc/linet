//! Integration test: many clients talk to several workers over TCP.

use std::cell::Cell;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, Watermarks};
use linet_rt_tokio::{bind, run, serve};

/// Answers every message with the number of its worker (one byte), and counts the messages in
/// a cell that all connections of the worker share.
struct WhoAmI {
    messages: Rc<Cell<usize>>,
}

impl ConnectionHandler for WhoAmI {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let len = io.read_buf().len();
        if len == 0 {
            return io.shutdown();
        }
        io.consume(len);
        self.messages.set(self.messages.get() + 1);
        let name = thread::current().name().unwrap().to_owned();
        io.write(&name.as_bytes()[name.len() - 1..]);
    }

    fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
}

#[test]
fn every_client_is_served_and_linux_spreads_them() {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::new(2).unwrap()).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(|| {
        run(listeners, |listener| async {
            let messages = Rc::new(Cell::new(0));
            let new_handler = || -> Box<dyn ConnectionHandler> {
                Box::new(WhoAmI {
                    messages: messages.clone(),
                })
            };
            serve(listener, Watermarks::default(), new_handler).await
        })
    });

    // All open at the same time.
    let mut clients: Vec<_> = (0..40).map(|_| TcpStream::connect(addr).unwrap()).collect();
    let mut workers = HashSet::new();
    for client in &mut clients {
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap(); // a stuck server fails the test instead of hanging it
        client.write_all(b"?").unwrap();
        let mut worker = [0];
        client.read_exact(&mut worker).unwrap();
        workers.insert(worker[0]);
    }

    // macOS may give every client to the same listener. On Linux, one worker staying idle by
    // chance has odds of 1 in 2^39.
    if cfg!(target_os = "linux") {
        assert_eq!(workers, HashSet::from(*b"01"));
    }
}
