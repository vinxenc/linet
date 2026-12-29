//! The Feed API of the [million-users-challenge](https://github.com/arjaythedev/million-users-challenge)
//! on linet: see the README.

mod api;
mod db;

use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{env, io, thread};

use jsonwebtoken::DecodingKey;
use linet_http::{Config, Http1};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};

fn main() -> Result<(), Box<dyn Error>> {
    let host: IpAddr = var("HOST", "127.0.0.1")?.parse()?;
    let port: u16 = var("PORT", "3000")?.parse()?;
    let extra_port: u16 = var("EXTRA_PORT", "3001")?.parse()?;
    let workers = match env::var("WORKERS") {
        Ok(workers) => workers.parse::<NonZeroUsize>()?,
        Err(_) => thread::available_parallelism()?,
    };
    // Of all workers together.
    let connections: NonZeroUsize = var("DB_POOL", "32")?.parse()?;
    let connections = connections.get().div_ceil(workers.get());
    let database: tokio_postgres::Config = var("DATABASE_URL", "")?.parse()?;
    let key = DecodingKey::from_secret(var("JWT_SECRET", "")?.as_bytes())?;
    let config = Config {
        // The SPEC wants at least 75. Not for a client that has not sent any request yet: that one
        // has `head_timeout`.
        idle_timeout: Duration::from_secs(120),
        ..Config::default()
    };

    let listeners = bind(SocketAddr::new(host, port), workers)?;
    // Each worker takes one of these too.
    let extra = Arc::new(Mutex::new(bind(
        SocketAddr::new(host, extra_port),
        workers,
    )?));
    println!("listening on {host}, ports {port} and {extra_port}, with {workers} workers");
    run(listeners, move |listener| async move {
        let extra = extra.lock().unwrap().pop().expect("one for each worker");
        let db = db::Db::open(&database, connections);
        let app = api::app(api::State::new(db, key));
        let http = Http1::with_config(config, app.into_handler());
        let serve = |listener| serve(listener, Watermarks::default(), || http.handler());
        tokio::try_join!(serve(listener), serve(extra))?;
        Ok(())
    })?;
    Ok(())
}

/// A variable of the environment. Without it `default`, or an error if that is empty.
fn var(name: &str, default: &str) -> io::Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(_) if !default.is_empty() => Ok(default.to_owned()),
        Err(error) => Err(io::Error::other(format!("{name}: {error}"))),
    }
}
