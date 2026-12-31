//! HTTPS with one worker per core. The first command makes a certificate for tests:
//!
//! ```sh
//! openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
//!     -pkeyopt ec_param_enc:named_curve -nodes -days 30 -subj /CN=localhost \
//!     -addext subjectAltName=DNS:localhost -keyout key.pem -out cert.pem
//! cargo run --release -p linet-http --features tls --example https -- cert.pem key.pem
//! curl -i --cacert cert.pem https://localhost:8443/
//! ```
//!
//! With more certificates and keys behind these, a client gets the one for the name it asks for.

use std::{env, io, thread};

use linet_http::{App, Http1, Tls};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};

fn main() -> io::Result<()> {
    let files: Vec<_> = env::args().skip(1).collect();
    let (pairs, rest) = files.as_chunks();
    if pairs.is_empty() || !rest.is_empty() {
        let usage = "usage: https <cert.pem> <key.pem> [<cert.pem> <key.pem>]...";
        return Err(io::Error::other(usage));
    }
    // Once for all workers: a client can resume its session with any of them.
    let tls = Tls::from_pem_pairs(pairs.iter().map(|[cert, key]| (cert, key)))?;
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8443).into(), workers)?;
    println!("listening on https://localhost:8443 with {workers} workers");
    run(listeners, move |listener| async move {
        let mut app = App::new();
        app.get("/", async |_, res| res.send("Hello, World!"));
        let http = Http1::new(app.into_handler());
        serve(listener, Watermarks::default(), || {
            tls.handler(http.handler())
        })
        .await
    })
}
