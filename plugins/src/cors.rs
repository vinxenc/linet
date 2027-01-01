use linet_http::{Flow, HttpError, Req, Res};

/// Which pages may do what, for [`cors`]. By default pages of all sites may do everything, but
/// without cookies.
#[derive(Clone, Debug)]
pub struct Cors {
    pub origins: Origins,
    /// With commas, or `*`.
    pub methods: String,
    /// The headers that a page may set, with commas. `*` leaves out `Authorization`.
    pub headers: String,
    /// The headers of the answer that a page may read, with commas, besides a few that it always
    /// may, like `Content-Type`.
    pub expose: String,
    /// Browsers also send cookies, and let the page read the answer to such a request.
    pub credentials: bool,
}

/// The sites whose pages may use the server.
#[derive(Clone, Debug)]
pub enum Origins {
    Any,
    /// Exactly as browsers send them, e.g. `https://example.com`: with the scheme, with the port
    /// unless it is the usual one, and without a `/` at the end.
    List(Vec<String>),
}

impl Default for Cors {
    fn default() -> Self {
        Self {
            origins: Origins::Any,
            methods: "GET, HEAD, PUT, PATCH, POST, DELETE".to_owned(),
            headers: "Authorization, Content-Type".to_owned(),
            expose: String::new(),
            credentials: false,
        }
    }
}

/// A middleware that lets pages of other sites use the server (CORS), and answers the preflight
/// requests in which browsers ask for that.
///
/// Add it to the app, not to a router, whose middleware does not run for a preflight request. Add
/// it first, so that its headers are also on the errors of what comes after it.
///
/// ```
/// use linet_http::App;
/// use linet_plugins::{Cors, Origins, cors};
///
/// let mut app = App::new();
/// app.use_sync(cors(Cors {
///     origins: Origins::List(vec!["https://example.com".to_owned()]),
///     ..Cors::default()
/// }));
/// ```
///
/// This does not protect the server: every other client can still send what it wants, and so can a
/// page, for a request as simple as that of a form. It only cannot read the answer.
///
/// # Panics
/// If a text cannot be the value of a header. Also for `credentials` with [`Origins::Any`]:
/// browsers refuse that, and every site could act in the name of the user if they did not. And for
/// `credentials` with a `*` in the other lists, which means nothing to browsers then.
pub fn cors<S>(config: Cors) -> impl Fn(&mut Req<S>, Res) -> Result<Flow, HttpError> {
    assert!(
        !(config.credentials && matches!(config.origins, Origins::Any)),
        "credentials need a list of origins"
    );
    // Now, not at the first request.
    let texts = [&config.methods, &config.headers, &config.expose];
    let origins = match &config.origins {
        Origins::Any => &[][..],
        Origins::List(origins) => origins,
    };
    let any = |text: &String| text.split(',').any(|item| item.trim() == "*");
    assert!(
        !(config.credentials && texts.into_iter().any(any)),
        "credentials need lists without `*`"
    );
    for text in texts.into_iter().chain(origins) {
        let valid = |b: u8| b == b'\t' || b == b' ' || b.is_ascii_graphic();
        assert!(text.bytes().all(valid), "not valid in a header: {text:?}");
    }

    move |req, mut res| {
        let origin = req.header("origin");
        // Only texts of ours go into the answer, never what the client has sent.
        let allowed = match &config.origins {
            Origins::Any => Some("*"),
            Origins::List(origins) => {
                // Also if there is none: a cache must not give this answer to a page that has one.
                res = res.header("Vary", "Origin");
                let mut origins = origins.iter().map(String::as_str);
                origins.find(|&o| Some(o) == origin)
            }
        };
        if let Some(allowed) = allowed {
            res = res.header("Access-Control-Allow-Origin", allowed);
            if config.credentials {
                res = res.header("Access-Control-Allow-Credentials", "true");
            }
        }
        let preflight = req.method() == "OPTIONS"
            && origin.is_some()
            && req.header("access-control-request-method").is_some();
        if !preflight {
            if allowed.is_some() && !config.expose.is_empty() {
                res = res.header("Access-Control-Expose-Headers", &config.expose);
            }
            return Ok(Flow::Continue(res));
        }
        if allowed.is_some() {
            res = res
                .header("Access-Control-Allow-Methods", &config.methods)
                .header("Access-Control-Allow-Headers", &config.headers);
        }
        // Without these headers, the browser does not send the request.
        Ok(Flow::Respond(res.status(204).end()))
    }
}

#[cfg(test)]
mod tests {
    use linet_http::App;

    use super::*;
    use crate::testing::send;

    const PREFLIGHT: &str = "Access-Control-Request-Method: PUT\r\n";

    /// The status and the headers that are about CORS.
    fn ask(config: Cors, method: &str, headers: &str) -> (u16, Vec<String>) {
        let mut app = App::new();
        app.use_sync(cors(config));
        app.get("/", async |_, res| res.send("hello"));
        app.on("OPTIONS", "/", async |_, res| res.send("options"));
        let (status, head, _) = send(
            app,
            &format!("{method} / HTTP/1.1\r\nHost: a\r\n{headers}\r\n"),
        );
        let lines = head.lines();
        let lines = lines.filter(|l| l.starts_with("access-control-") || l.starts_with("vary"));
        let lines = lines.map(|l| l.trim_start_matches("access-control-").to_owned());
        (status, lines.collect())
    }

    fn list(credentials: bool) -> Cors {
        Cors {
            origins: Origins::List(vec!["https://a.com".into(), "https://b.com".into()]),
            expose: "X-Total".into(),
            credentials,
            ..Cors::default()
        }
    }

    #[test]
    fn any_origin() {
        let (status, headers) = ask(Cors::default(), "GET", "Origin: https://b.com\r\n");
        assert_eq!((status, headers), (200, vec!["allow-origin: *".to_owned()]));
        let headers = format!("Origin: https://b.com\r\n{PREFLIGHT}");
        let (status, headers) = ask(Cors::default(), "OPTIONS", &headers);
        let expected = [
            "allow-origin: *",
            "allow-methods: GET, HEAD, PUT, PATCH, POST, DELETE",
            "allow-headers: Authorization, Content-Type",
        ];
        assert_eq!(
            (status, &headers[..]),
            (204, &expected.map(String::from)[..])
        );
    }

    #[test]
    fn only_origins_of_the_list() {
        let allowed = [
            "vary: Origin",
            "allow-origin: https://b.com",
            "allow-credentials: true",
        ];
        for (origin, expected) in [
            ("Origin: https://b.com\r\n", &allowed[..]),
            ("Origin: https://b.com.evil.com\r\n", &allowed[..1]),
            ("Origin: http://b.com\r\n", &allowed[..1]),
            ("Origin: null\r\n", &allowed[..1]),
            // Would be an invalid header if it was sent back.
            ("Origin: \u{e9}\r\n", &allowed[..1]),
            ("", &allowed[..1]),
        ] {
            let (status, mut headers) = ask(list(true), "GET", origin);
            assert_eq!(status, 200);
            if expected.len() > 1 {
                assert_eq!(headers.pop().unwrap(), "expose-headers: X-Total");
            }
            assert_eq!(headers, expected, "{origin}");
        }
        let (status, headers) = ask(list(false), "OPTIONS", &format!("Origin: x\r\n{PREFLIGHT}"));
        assert_eq!(
            (status, &headers[..]),
            (204, &["vary: Origin".to_owned()][..])
        );
    }

    #[test]
    fn other_options_requests_go_on() {
        for headers in ["", "Origin: https://a.com\r\n", PREFLIGHT] {
            assert_eq!(ask(Cors::default(), "OPTIONS", headers).0, 200, "{headers}");
        }
    }

    #[test]
    fn wrong_settings_show_at_once() {
        let any = Cors {
            credentials: true,
            ..Cors::default()
        };
        let line_break = Cors {
            expose: "A\r\nB: c".into(),
            ..Cors::default()
        };
        let any_header = Cors {
            headers: "Content-Type, *".into(),
            ..list(true)
        };
        for config in [any, line_break, any_header] {
            assert!(std::panic::catch_unwind(|| drop(cors::<()>(config))).is_err());
        }
    }
}
