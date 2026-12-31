//! JSON, and a database with sqlx. SQLite, so it needs no server; Postgres works the same way:
//!
//! ```sh
//! cargo run --release -p notes
//! curl -i http://127.0.0.1:8080/notes --json '{"text":"buy milk"}'
//! curl -i http://127.0.0.1:8080/notes/1
//! curl -i 'http://127.0.0.1:8080/notes?limit=10'
//! curl -i -X DELETE http://127.0.0.1:8080/notes/1
//! ```
//!
//! The notes are in `notes.db` in the current folder. `DATABASE_URL` changes that.

use std::{env, io, thread};

use linet_http::{App, Http1, HttpError};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};

const TABLE: &str = "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL)";

#[derive(Serialize, sqlx::FromRow)]
struct Note {
    id: i64,
    text: String,
}

#[derive(Deserialize)]
struct NewNote {
    text: String,
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

fn app(db: SqlitePool) -> App<SqlitePool> {
    let mut app = App::with_state(db);
    // `sqlx::query_as`, not the macro `query_as!`: that needs the database to compile.
    app.get("/notes", async |req, res| {
        let page: Page = req.query_as()?;
        let notes: Vec<Note> =
            sqlx::query_as("SELECT id, text FROM notes ORDER BY id DESC LIMIT ?")
                .bind(page.limit.unwrap_or(20).min(100))
                .fetch_all(req.state())
                .await?;
        Ok(res.json(&json!({ "notes": notes })))
    });
    app.post("/notes", async |req, res| {
        let new: NewNote = req.json()?;
        if new.text.trim().is_empty() {
            return Err(HttpError::new(400, "the text is empty"));
        }
        let note: Note = sqlx::query_as("INSERT INTO notes (text) VALUES (?) RETURNING id, text")
            .bind(new.text)
            .fetch_one(req.state())
            .await?;
        Ok(res.status(201).json(&note))
    });
    app.get("/notes/:id", async |req, res| {
        let Id { id } = req.params_as()?;
        let note: Option<Note> = sqlx::query_as("SELECT id, text FROM notes WHERE id = ?")
            .bind(id)
            .fetch_optional(req.state())
            .await?;
        let note = note.ok_or(HttpError::new(404, "no such note"))?;
        Ok(res.json(&note))
    });
    app.delete("/notes/:id", async |req, res| {
        let Id { id } = req.params_as()?;
        let done = sqlx::query("DELETE FROM notes WHERE id = ?")
            .bind(id)
            .execute(req.state())
            .await?;
        if done.rows_affected() == 0 {
            return Err(HttpError::new(404, "no such note"));
        }
        Ok(res.status(204).end())
    });
    app.on_error(|error, res| {
        let status = error.status();
        if status >= 500 {
            eprintln!("{error:?}"); // may tell too much, so not for the client
            return res
                .status(status)
                .json(&json!({ "error": "internal error" }));
        }
        res.status(status)
            .json(&json!({ "error": error.to_string() }))
    });
    app
}

fn main() -> io::Result<()> {
    let url = env::var("DATABASE_URL").unwrap_or("sqlite:notes.db?mode=rwc".to_owned());
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, |listener| async move {
        // A pool for each worker: a connection belongs to the runtime that has opened it. So the
        // server has this many times the number of workers.
        let pool = SqlitePoolOptions::new().max_connections(2);
        let db = pool.connect(&url).await.map_err(io::Error::other)?;
        let table = sqlx::query(TABLE).execute(&db).await;
        table.map_err(io::Error::other)?;
        let http = Http1::new(app(db).into_handler());
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
