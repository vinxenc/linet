//! Some routes of the Feed API with a `match`, directly on `Http1`. Only to compare the CPU time of an
//! `App` with it: see `cpu.py`.

#[allow(dead_code, reason = "only what both have in common is used here")]
#[path = "../api.rs"]
mod api;
#[allow(dead_code, reason = "not all queries are needed here")]
#[path = "../db.rs"]
mod db;

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::num::NonZeroUsize;
use std::rc::Rc;

use api::{Post, State, parse_id};
use jsonwebtoken::{DecodingKey, decode};
use linet_http::{Body, Http1, HttpError, Request, Response, StatusCode};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use serde::Serialize;
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn Error>> {
    let port: u16 = env::var("PORT")?.parse()?;
    let listeners = bind(([127, 0, 0, 1], port).into(), NonZeroUsize::MIN)?;
    let database: tokio_postgres::Config = env::var("DATABASE_URL")?.parse()?;
    let key = DecodingKey::from_secret(env::var("JWT_SECRET")?.as_bytes())?;
    run(listeners, move |listener| async move {
        let state = Rc::new(State::new(db::Db::open(&database, 1), key));
        let http = Http1::new(move |request| respond(state.clone(), request));
        serve(listener, Watermarks::default(), || http.handler()).await
    })?;
    Ok(())
}

async fn respond(state: Rc<State>, request: Request) -> Response {
    let segments = request.path().strip_prefix("/posts/");
    match (request.method(), segments) {
        ("GET", Some(id)) if !id.is_empty() && !id.contains('/') => match parse_id(id) {
            Some(id) => post(&state, id)
                .await
                .unwrap_or_else(|_| error(500, "internal server error")),
            None => error(400, "invalid post id"),
        },
        ("POST", Some(rest)) if rest.ends_with("/like") => {
            if let Err(text) = auth(&state, &request) {
                return error(401, text);
            }
            match rest.strip_suffix("/like").and_then(parse_id) {
                Some(_) => error(501, "only measured without the database"),
                None => error(400, "invalid post id"),
            }
        }
        _ => error(404, "not found"),
    }
}

async fn post(state: &State, id: i64) -> Result<Response, HttpError> {
    let conn = state.db.conn()?;
    let Some(row) = conn.client.query_opt(&conn.post, &[&id]).await? else {
        return Ok(error(404, "post not found"));
    };
    let post = Post::from(&row);
    Ok(answer(200, &HashMap::from([("post", post)])))
}

fn auth(state: &State, request: &Request) -> Result<(i64, String), &'static str> {
    let header = request.header("authorization").unwrap_or_default();
    let token = header
        .strip_prefix("Bearer ")
        .ok_or("missing bearer token")?;
    let token = decode::<Value>(token, &state.key, &state.validation);
    let claims = token.map_err(|_| "invalid or expired token")?.claims;
    let id = claims["sub"].as_str().and_then(parse_id);
    let name = claims["username"].as_str().map(str::to_owned);
    id.zip(name).ok_or("invalid token payload")
}

fn error(status: u16, text: &str) -> Response {
    answer(status, &json!({ "error": text }))
}

fn answer(status: u16, value: &impl Serialize) -> Response {
    let mut response = Response::text("");
    response.status = StatusCode::from_u16(status).expect("a status");
    response.content_type = "application/json; charset=utf-8";
    response.body = Body::Full(serde_json::to_vec(value).expect("JSON").into());
    response
}
