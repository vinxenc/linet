use std::time::Duration;

use actix_web::{App, HttpServer, rt, web};

fn main() -> std::io::Result<()> {
    rt::System::new().block_on(async {
        // The defaults, 5 s and 25 600 connections, are too low for idle_connections.sh.
        HttpServer::new(|| App::new().route("/", web::get().to(async || "Hello, World!")))
            .workers(std::thread::available_parallelism()?.get())
            .max_connections(100_000)
            .keep_alive(Duration::from_secs(600))
            .bind("127.0.0.1:8080")?
            .run()
            .await
    })
}
