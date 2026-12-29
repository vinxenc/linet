//! The connections of one worker to Postgres.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use linet_http::HttpError;
use tokio::task::spawn_local;
use tokio::time::sleep;
use tokio_postgres::{Client, Config, NoTls, Statement};

/// Between two attempts to connect.
const RETRY: Duration = Duration::from_secs(1);

/// The SPEC fixes these queries: one for each request, and no more work for Postgres.
macro_rules! select_post {
    ($end:literal) => {
        concat!(
            "SELECT p.id, p.body, p.created_at, u.username,
                    (SELECT count(*) FROM likes l WHERE l.post_id = p.id)::int AS like_count
               FROM posts p JOIN users u ON u.id = p.user_id ",
            $end
        )
    };
}

/// A connection with its prepared queries. Requests share it: `tokio-postgres` sends the queries
/// of all of them without waiting for the answers in between.
pub struct Conn {
    pub client: Client,
    pub health: Statement,
    pub feed: Statement,
    pub post: Statement,
    pub insert_post: Statement,
    pub insert_like: Statement,
}

/// Empty while there is no connection.
type Slot = Rc<RefCell<Option<Rc<Conn>>>>;

pub struct Db {
    slots: Vec<Slot>,
    next: Cell<usize>,
}

impl Db {
    /// Connects in the background, again and again if a connection breaks. For a worker, which has
    /// a `LocalSet`.
    pub fn open(config: &Config, connections: usize) -> Self {
        let slots: Vec<Slot> = (0..connections).map(|_| Slot::default()).collect();
        for slot in &slots {
            let (config, slot) = (config.clone(), slot.clone());
            spawn_local(async move {
                loop {
                    let result = stay_connected(&config, &slot).await;
                    slot.take();
                    // `Debug`, because the text of an error is only "db error".
                    eprintln!("a connection to Postgres ended: {result:?}");
                    sleep(RETRY).await;
                }
            });
        }
        Self {
            slots,
            next: Cell::new(0),
        }
    }

    /// The next connection that is up. They take turns.
    pub fn conn(&self) -> Result<Rc<Conn>, HttpError> {
        let (len, start) = (self.slots.len(), self.next.get());
        self.next.set((start + 1) % len);
        let mut slots = (0..len).map(|i| &self.slots[(start + i) % len]);
        let conn = slots.find_map(|slot| slot.borrow().clone());
        conn.ok_or_else(|| HttpError::new(500, "no connection to Postgres"))
    }
}

/// Fills `slot` with a connection, and returns when that ends.
async fn stay_connected(config: &Config, slot: &Slot) -> Result<(), tokio_postgres::Error> {
    let (client, connection) = config.connect(NoTls).await?;
    let prepare = async {
        let (health, feed, post, insert_post, insert_like) = tokio::try_join!(
            client.prepare("SELECT 1"),
            client.prepare(select_post!(
                "ORDER BY p.created_at DESC, p.id DESC LIMIT 20"
            )),
            client.prepare(select_post!("WHERE p.id = $1")),
            client.prepare(
                "INSERT INTO posts (user_id, body) VALUES ($1, $2) RETURNING id, created_at"
            ),
            client.prepare(
                "INSERT INTO likes (user_id, post_id) VALUES ($1, $2)
                 ON CONFLICT (user_id, post_id) DO NOTHING"
            ),
        )?;
        slot.replace(Some(Rc::new(Conn {
            client,
            health,
            feed,
            post,
            insert_post,
            insert_like,
        })));
        Ok(())
    };
    // `connection` does the work for `client`, also while that prepares.
    tokio::try_join!(connection, prepare)?;
    Ok(())
}
