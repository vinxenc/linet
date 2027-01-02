use linet_http::{App, Plugin};

/// Lets handlers use [`req.ip()`](linet_http::Request::ip), which panics without this. It costs every
/// connection a system call and 16 bytes.
///
/// ```
/// use linet_http::App;
/// use linet_plugins::ClientIp;
///
/// let mut app = App::new();
/// app.use_plugin(ClientIp);
/// app.get("/ip", async |req, res| res.send(req.ip().to_string()));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct ClientIp;

impl<S: 'static> Plugin<S> for ClientIp {
    fn install(self, app: &mut App<S>) {
        app.client_ip();
    }
}
