//! The smallest application:
//!
//! ```sh
//! cargo run --release -p linet --example hello
//! curl -i http://127.0.0.1:8080/hello/Ann
//! ```

use linet::App;

fn main() -> std::io::Result<()> {
    println!("listening on port 8080");
    linet::listen(8080, async || {
        let mut app = App::new();
        app.get("/", async |_, res| res.send("Hello, World!"));
        app.get("/hello/:name", async |req, res| {
            res.send(format!("Hello, {}!", req.param("name").unwrap_or_default()))
        });
        app
    })
}
