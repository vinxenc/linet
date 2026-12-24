//! hyper has no server of its own. This is its fastest usual setup: a single-threaded tokio
//! runtime and an `SO_REUSEPORT` listener per CPU, started with linet's helpers.

use std::convert::Infallible;
use std::{io, thread};

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use linet_rt_tokio::{bind, run};
use tokio::net::TcpListener;

async fn hello(_: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let mut response = Response::new(Full::new(Bytes::from_static(b"Hello, World!")));
    let text = HeaderValue::from_static("text/plain; charset=utf-8");
    response.headers_mut().insert(CONTENT_TYPE, text);
    Ok(response)
}

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    run(
        bind(([127, 0, 0, 1], 8080).into(), workers)?,
        |listener| async {
            listener.set_nonblocking(true)?;
            let listener = TcpListener::from_std(listener)?;
            loop {
                let (sock, _) = listener.accept().await?;
                sock.set_nodelay(true)?;
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .pipeline_flush(true)
                        .serve_connection(TokioIo::new(sock), service_fn(hello))
                        .await;
                });
            }
        },
    )
}
