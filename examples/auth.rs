//! A guard that checks a JWT, CORS, a line for each request, and rules for what clients send:
//!
//! ```sh
//! JWT_SECRET=change-me cargo run --release -p linet-plugins --example auth
//! curl -i http://127.0.0.1:8080/posts # 401
//! TOKEN=$(curl -s http://127.0.0.1:8080/login --json '{"name":"Ann","password":"secret"}')
//! curl -i http://127.0.0.1:8080/posts -H "Authorization: Bearer $TOKEN" --json '{"title":"Hello"}'
//! curl -i http://127.0.0.1:8080/posts -H "Authorization: Bearer $TOKEN" --json '{"title":""}'
//! ```

use std::cell::RefCell;
use std::error::Error;
use std::{env, thread};

use jsonwebtoken::{
    DecodingKey, EncodingKey, Header, Validation, decode, encode, get_current_timestamp,
};
use linet_http::{App, Flow, Http1, HttpError, Req, Res, Router, Sent};
use linet_io::Watermarks;
use linet_plugins::{Cors, Origins, cors, logger, valid};
use linet_rt_tokio::{bind, run, serve};
use serde::{Deserialize, Serialize};
use serde_json::json;
use validator::Validate;

/// How long a token is valid, in seconds.
const LIFETIME: u64 = 3600;

struct State {
    encoding: EncodingKey,
    decoding: DecodingKey,
    /// Each worker has its own: a real application has a database here.
    posts: RefCell<Vec<Post>>,
}

/// What a token says. `decode` checks `exp`.
#[derive(Serialize, Deserialize)]
struct Claims {
    sub: String,
    exp: u64,
}

/// Left by `guard` for the handlers behind it.
struct User(String);

#[derive(Deserialize)]
struct Login {
    name: String,
    password: String,
}

#[derive(Deserialize, Validate)]
struct NewPost {
    #[validate(length(min = 1, max = 100, message = "must have 1 to 100 characters"))]
    title: String,
}

#[derive(Serialize)]
struct Post {
    title: String,
    author: String,
}

fn main() -> Result<(), Box<dyn Error>> {
    let secret = env::var("JWT_SECRET").map_err(|e| format!("JWT_SECRET: {e}"))?;
    let encoding = EncodingKey::from_secret(secret.as_bytes())?;
    let decoding = DecodingKey::from_secret(secret.as_bytes())?;
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, move |listener| async move {
        let state = State {
            encoding,
            decoding,
            posts: RefCell::default(),
        };
        let http = Http1::new(app(state).into_handler());
        serve(listener, Watermarks::default(), || http.handler()).await
    })?;
    Ok(())
}

fn app(state: State) -> App<State> {
    let mut app = App::with_state(state);
    app.use_(logger(|entry| println!("{entry}")));
    // Before the guard, so that a page can also read its 401.
    app.use_sync(cors(Cors {
        origins: Origins::List(vec!["http://localhost:5173".to_owned()]),
        ..Cors::default()
    }));
    app.on_error(|error, res| {
        let text = if error.status() < 500 {
            error.to_string()
        } else {
            eprintln!("{error:?}");
            "internal error".to_owned()
        };
        let res = match error.status() {
            401 => res.header("WWW-Authenticate", "Bearer"), // HTTP wants it with every 401
            _ => res,
        };
        res.status(error.status()).json(&json!({ "error": text }))
    });
    app.post("/login", login);
    app.use_path("/posts", posts());
    app
}

async fn login(req: Req<State>, res: Res) -> Result<Sent, HttpError> {
    let login: Login = req.json()?;
    // An example: a real application compares a hash, e.g. with the `argon2` crate.
    if login.password != "secret" {
        return Err(HttpError::new(401, "wrong name or password"));
    }
    let claims = Claims {
        sub: login.name,
        exp: get_current_timestamp() + LIFETIME,
    };
    // `Header::default` is HS256, and so is `Validation::default` below.
    let token = encode(&Header::default(), &claims, &req.state().encoding)?;
    Ok(res.send(token))
}

/// Lets only requests with a valid token through.
fn guard(req: &mut Req<State>, res: Res) -> Result<Flow, HttpError> {
    let header = req.header("authorization").unwrap_or_default();
    let token = match header.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("Bearer") => token,
        _ => return Err(HttpError::new(401, "a token is needed")),
    };
    // The algorithm is ours, never the one that the token names.
    let claims = decode::<Claims>(token, &req.state().decoding, &Validation::default());
    // Not why: that only helps somebody who tries tokens.
    let claims = claims.map_err(|_| HttpError::new(401, "the token is not valid"))?;
    req.locals.insert(User(claims.claims.sub));
    Ok(Flow::Continue(res))
}

fn posts() -> Router<State> {
    let mut posts = Router::<State>::new();
    posts.use_sync(guard); // for all routes below
    posts.get("/", async |req, res| res.json(&*req.state().posts.borrow()));
    posts.post("/", async |req, res| {
        let NewPost { title } = valid(req.json()?)?;
        let User(author) = req.locals.get().expect("the guard has set it");
        let post = Post {
            title,
            author: author.clone(),
        };
        let sent = res.status(201).json(&post);
        req.state().posts.borrow_mut().push(post);
        Ok(sent)
    });
    posts
}
