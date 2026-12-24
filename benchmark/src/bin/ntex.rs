use ntex::SharedCfg;
use ntex::http::HttpServiceConfig;
use ntex::web::{self, App, HttpServer};

#[ntex::main]
async fn main() -> std::io::Result<()> {
    // The defaults, 5 s and 25 600 connections, are too low for idle_connections.sh.
    let config = SharedCfg::new("bench").add(HttpServiceConfig::new().set_keepalive(600));
    HttpServer::new(async |_| App::new().route("/", web::get().to(async || "Hello, World!")))
        .workers(std::thread::available_parallelism()?.get())
        .max_connections(100_000)
        .bind("127.0.0.1:8080", config)?
        .run()
        .await
}
