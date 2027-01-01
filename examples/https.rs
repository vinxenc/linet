//! HTTPS. The first command makes a certificate for tests:
//!
//! ```sh
//! openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
//!     -pkeyopt ec_param_enc:named_curve -nodes -days 30 -subj /CN=localhost \
//!     -addext subjectAltName=DNS:localhost -keyout key.pem -out cert.pem
//! cargo run --release -p linet --features tls --example https
//! curl -i --cacert cert.pem https://localhost:8443/
//! ```

use linet::{App, Server, Tls};

fn main() -> std::io::Result<()> {
    let tls = Tls::from_pem_files("cert.pem", "key.pem")?;
    println!("listening on port 8443");
    Server::new().tls(tls).listen("0.0.0.0:8443", async || {
        let mut app = App::new();
        app.get("/", async |_, res| res.send("Hello, World!"));
        app
    })
}
