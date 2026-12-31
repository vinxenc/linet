//! Files that clients send and get back, of any size, with little memory:
//!
//! ```sh
//! cargo run --release -p linet-http --example upload
//! curl -i -T film.mp4 http://127.0.0.1:8080/files/film.mp4
//! curl -o copy.mp4 http://127.0.0.1:8080/files/film.mp4
//! ```

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;
use std::{env, io, thread};

use linet_http::{App, Config, HttpError, Req, Res, Sent};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

const MAX_FILE: u64 = 10 * 1024 * 1024 * 1024;
/// For a whole upload. Else a client that sends a byte now and then could stay forever.
const MAX_TIME: Duration = Duration::from_secs(60 * 60);

/// Where the file of a request is. The state of the app is the folder.
fn path(req: &Req<PathBuf>) -> Result<PathBuf, HttpError> {
    let name = req.param("name").unwrap_or_default();
    // Decoded, so it may contain `/` and `..`. Only what is surely the name of a file goes on.
    let valid = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if name.is_empty() || name.len() > 100 || name.starts_with('.') || !name.chars().all(valid) {
        return Err(HttpError::new(400, "not a valid name"));
    }
    Ok(req.state().join(&*name))
}

/// Deletes the file, unless it is complete. Also if the client is gone: then the handler is dropped
/// where it waits.
struct Incomplete(Option<PathBuf>);

impl Drop for Incomplete {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn upload(mut req: Req<PathBuf>, res: Res) -> Result<Sent, HttpError> {
    let path = path(&req)?;
    // Both in one step: the client may leave while this waits for the disk.
    let create = move || {
        // Not `create`: nobody can replace the file of another one.
        let file = std::fs::File::create_new(&path)?;
        io::Result::Ok((File::from_std(file), Incomplete(Some(path))))
    };
    let created = spawn_blocking(create).await?;
    let (mut file, mut incomplete) = created.map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => HttpError::new(409, "there is a file with this name"),
        _ => e.into(),
    })?;
    let write = async {
        let mut size = 0;
        while let Some(part) = req.read_body().await? {
            size += part.len() as u64;
            if size > MAX_FILE {
                return Err(HttpError::new(413, "the file is too large"));
            }
            file.write_all(&part).await?; // meanwhile, the client waits
        }
        file.flush().await?; // `sync_all` does not report a failed write
        file.sync_all().await?;
        Ok(size)
    };
    let size = timeout(MAX_TIME, write).await;
    let size = size.map_err(|_| HttpError::new(408, "the upload takes too long"))??;
    incomplete.0 = None;
    Ok(res.status(201).send(format!("{size} bytes\n")))
}

async fn download(req: Req<PathBuf>, res: Res) -> Result<Sent, HttpError> {
    let file = File::open(path(&req)?).await.map_err(|e| match e.kind() {
        ErrorKind::NotFound => HttpError::new(404, "no such file"),
        _ => e.into(),
    })?;
    let size = file.metadata().await?.len();
    // Never as a page: it could run scripts in the name of this site.
    let res = res
        .header("Content-Type", "application/octet-stream")
        .header("X-Content-Type-Options", "nosniff");
    Ok(res.stream_sized(size, async move |body| {
        let mut file = file.take(size); // it may be growing
        let mut part = vec![0; 64 * 1024];
        loop {
            let n = file.read(&mut part).await?;
            if n == 0 {
                return Ok(());
            }
            body.write(&part[..n]).await; // waits while the client is slow
        }
    }))
}

fn main() -> io::Result<()> {
    let folder = env::temp_dir().join("linet-uploads");
    std::fs::create_dir_all(&folder)?;
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080, files are in {folder:?}");
    run(listeners, |listener| async move {
        let mut app = App::with_state(folder);
        app.on_upload("PUT", "/files/:name", upload);
        app.get("/files/:name", download);
        let http = app.into_http1(Config::default());
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
