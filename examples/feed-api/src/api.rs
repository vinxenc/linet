//! The five routes of the SPEC, and its error messages.

use std::collections::HashMap;
use std::time::Instant;

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use linet_http::{App, Flow, HttpError, Req, Res, Router, Sent};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_postgres::Row;
use tokio_postgres::error::SqlState;

use crate::db::Db;

pub struct State {
    pub db: Db,
    pub key: DecodingKey,
    pub validation: Validation,
    started: Instant,
}

/// From the token.
struct User {
    id: i64,
    name: String,
}

// The order of the fields is the one in the JSON, and the SPEC fixes it. So no `json!` for these,
// which sorts them.

#[derive(Serialize)]
pub struct Post<'a> {
    id: i64,
    body: &'a str,
    created_at: String,
    author: &'a str,
    like_count: i32,
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
    db: &'static str,
    uptime_s: u64,
}

#[derive(Serialize)]
struct Degraded {
    status: &'static str,
    db: &'static str,
    error: String,
}

#[derive(Serialize)]
struct Like {
    liked: bool,
    already_liked: bool,
    post_id: i64,
}

impl State {
    pub fn new(db: Db, key: DecodingKey) -> Self {
        // As the server in Node: no extra time, and a token without `exp` is valid.
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        validation.required_spec_claims.clear();
        validation.validate_nbf = true;
        validation.validate_aud = false;
        Self {
            db,
            key,
            validation,
            started: Instant::now(),
        }
    }
}

impl<'a> From<&'a Row> for Post<'a> {
    fn from(row: &'a Row) -> Self {
        Self {
            id: row.get(0),
            body: row.get(1),
            created_at: timestamp(row.get(2)),
            author: row.get(3),
            like_count: row.get(4),
        }
    }
}

/// `2025-12-31T23:59:19.409Z`: `%.3f` cuts off the rest, it does not round.
fn timestamp(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// A positive integer that JavaScript can hold, in digits only.
pub fn parse_id(text: &str) -> Option<i64> {
    let digits = text.bytes().all(|b| b.is_ascii_digit());
    let id = digits.then(|| text.parse().ok())?;
    id.filter(|id| (1..1 << 53).contains(id))
}

pub fn app(state: State) -> App<State> {
    let mut app = App::with_state(state);
    app.on_error(|error, res| {
        let text = if error.status() < 500 {
            error.to_string()
        } else {
            eprintln!("{error:?}");
            "internal server error".to_owned()
        };
        res.status(error.status()).json(&json!({ "error": text }))
    });
    app.get("/health", health);
    app.get("/feed", feed);
    app.use_path("/posts", posts());
    app.all("/", not_found);
    app.all("/*rest", not_found);
    app
}

fn posts() -> Router<State> {
    let mut posts = Router::<State>::new();
    posts.get("/:id", post);
    posts.use_sync(auth); // for the routes below, before they look at the id or the body
    posts.post("/", create);
    posts.post("/:id/like", like);
    posts
}

async fn not_found(_: Req<State>, _: Res) -> Result<Sent, HttpError> {
    Err(HttpError::new(404, "not found"))
}

fn auth(req: &mut Req<State>, res: Res) -> Result<Flow, HttpError> {
    let header = req.header("authorization").unwrap_or_default();
    let token = header.strip_prefix("Bearer ");
    let token = token.ok_or_else(|| HttpError::new(401, "missing bearer token"))?;
    let State {
        key, validation, ..
    } = req.state();
    let token = decode::<Value>(token, key, validation);
    let claims = token
        .map_err(|_| HttpError::new(401, "invalid or expired token"))?
        .claims;
    let id = claims["sub"].as_str().and_then(parse_id);
    let (Some(id), Some(name)) = (id, claims["username"].as_str()) else {
        return Err(HttpError::new(401, "invalid token payload"));
    };
    let name = name.to_owned();
    req.locals.insert(User { id, name });
    Ok(Flow::Continue(res))
}

fn user(req: &Req<State>) -> &User {
    req.locals.get().expect("`auth` has set it")
}

fn post_id(req: &Req<State>) -> Result<i64, HttpError> {
    let id = req.param("id").and_then(|id| parse_id(&id));
    id.ok_or_else(|| HttpError::new(400, "invalid post id"))
}

async fn health(req: Req<State>, res: Res) -> Sent {
    let ping = async {
        let conn = req.state().db.conn()?;
        conn.client.query_one(&conn.health, &[]).await?;
        Ok::<_, HttpError>(())
    };
    match ping.await {
        Ok(()) => res.json(&Health {
            status: "ok",
            db: "ok",
            uptime_s: req.state().started.elapsed().as_secs(),
        }),
        Err(error) => res.status(503).json(&Degraded {
            status: "degraded",
            db: "unreachable",
            error: error.to_string(),
        }),
    }
}

async fn feed(req: Req<State>, res: Res) -> Result<Sent, HttpError> {
    let conn = req.state().db.conn()?;
    let rows = conn.client.query(&conn.feed, &[]).await?;
    let posts: Vec<Post> = rows.iter().map(Post::from).collect();
    Ok(res.json(&HashMap::from([("posts", posts)])))
}

async fn post(req: Req<State>, res: Res) -> Result<Sent, HttpError> {
    let id = post_id(&req)?;
    let conn = req.state().db.conn()?;
    let row = conn.client.query_opt(&conn.post, &[&id]).await?;
    let row = row.ok_or_else(|| HttpError::new(404, "post not found"))?;
    let post = Post::from(&row);
    Ok(res.json(&HashMap::from([("post", post)])))
}

async fn create(req: Req<State>, res: Res) -> Result<Sent, HttpError> {
    // Not a type of its own: `{"body":5}` is valid JSON here, but has another error.
    let json: Value = match req.json() {
        Ok(json) => json,
        Err(error) if error.status() == 415 => Value::Null, // no JSON, so no `body` in it
        Err(_) => return Err(HttpError::new(400, "malformed JSON body")),
    };
    let body = json["body"].as_str().unwrap_or_default().trim();
    if body.is_empty() {
        return Err(HttpError::new(400, "body is required"));
    }
    if body.chars().count() > 500 {
        let text = "body must be at most 500 characters";
        return Err(HttpError::new(400, text));
    }
    let user = user(&req);
    let conn = req.state().db.conn()?;
    let query = &conn.insert_post;
    let row = conn.client.query_one(query, &[&user.id, &body]).await?;
    let post = Post {
        id: row.get(0),
        body,
        created_at: timestamp(row.get(1)),
        author: &user.name,
        like_count: 0,
    };
    Ok(res.status(201).json(&HashMap::from([("post", post)])))
}

async fn like(req: Req<State>, res: Res) -> Result<Sent, HttpError> {
    let post_id = post_id(&req)?;
    let conn = req.state().db.conn()?;
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&user(&req).id, &post_id];
    let new = conn.client.execute(&conn.insert_like, &params).await;
    let new = new.map_err(|error| match error.code() {
        Some(&SqlState::FOREIGN_KEY_VIOLATION) => HttpError::new(404, "post not found"),
        _ => error.into(),
    })?;
    Ok(res.status(if new == 1 { 201 } else { 200 }).json(&Like {
        liked: true,
        already_liked: new == 0,
        post_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        for (text, id) in [
            ("1", Some(1)),
            ("007", Some(7)),
            ("9007199254740991", Some((1 << 53) - 1)),
            ("9007199254740992", None),
            ("99999999999999999999", None),
            ("0", None),
            ("-1", None),
            ("+1", None),
            ("1.5", None),
            ("abc", None),
            ("", None),
        ] {
            assert_eq!(parse_id(text), id, "{text:?}");
        }
    }

    #[test]
    fn timestamps_are_cut_off() {
        let time = DateTime::from_timestamp_micros(1_767_225_559_409_999).unwrap();
        assert_eq!(timestamp(time), "2025-12-31T23:59:19.409Z");
    }
}
