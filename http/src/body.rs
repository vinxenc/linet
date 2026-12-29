use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Poll, Waker};

use linet_io::ConnectionHandler;

use crate::HttpError;

/// A writer waits once this many bytes have not been taken by the connection.
const LIMIT: usize = 16 * 1024;

/// What a [`Response`](crate::Response) sends after its head.
pub enum Body {
    /// All of it, in memory.
    Full(Cow<'static, [u8]>),
    /// Written while it is sent: see [`Response::stream`](crate::Response::stream).
    Stream(BodyStream),
    /// Nothing: this handler takes over the connection. See
    /// [`Response::upgrade`](crate::Response::upgrade).
    Upgrade(Box<dyn ConnectionHandler>),
}

// Every answer is moved through several futures, so one without a stream must not pay for it.
const _: () = assert!(size_of::<Body>() == size_of::<Cow<[u8]>>());

/// A body that is written while it is sent.
pub struct BodyStream(Box<Parts>);

pub(crate) struct Parts {
    /// Writes the body. Nothing of it has run before the first poll.
    pub(crate) future: Pin<Box<dyn Future<Output = Result<(), HttpError>>>>,
    pub(crate) written: Written,
}

/// What the writer has written and the connection has not taken yet.
#[derive(Clone, Default)]
pub(crate) struct Written(Rc<Shared>);

#[derive(Default)]
struct Shared {
    bytes: RefCell<Vec<u8>>,
    /// Of a writer that waits for room.
    waker: Cell<Option<Waker>>,
}

#[cfg(test)]
impl Body {
    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Full(bytes) => bytes,
            _ => panic!("the body is not in memory"),
        }
    }
}

impl BodyStream {
    pub(crate) fn new<F>(write: F) -> Self
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        let written = Written::default();
        let mut writer = BodyWriter(written.clone());
        let future = Box::pin(async move { write(&mut writer).await });
        Self(Box::new(Parts { future, written }))
    }

    pub(crate) fn into_parts(self) -> Parts {
        *self.0
    }
}

impl Written {
    /// Takes all of it, so that the writer can go on.
    pub(crate) fn take(&self) -> Vec<u8> {
        if let Some(waker) = self.0.waker.take() {
            waker.wake();
        }
        self.0.bytes.take()
    }
}

/// Writes a streamed body: see [`Res::stream`](crate::Res::stream).
pub struct BodyWriter(Written);

impl BodyWriter {
    /// Adds bytes to the body. They are sent once the function that writes the body waits for
    /// something or is done, so many small writes in a row cost only one chunk.
    ///
    /// Waits while the client is so slow that 16 KiB or more are left from earlier calls. If this
    /// is dropped while it waits, nothing of `bytes` is written.
    pub async fn write(&mut self, bytes: impl AsRef<[u8]>) {
        let Shared {
            bytes: written,
            waker,
        } = &*self.0.0;
        poll_fn(|context| {
            if written.borrow().len() < LIMIT {
                return Poll::Ready(());
            }
            waker.set(Some(context.waker().clone()));
            Poll::Pending
        })
        .await;
        written.borrow_mut().extend_from_slice(bytes.as_ref());
    }
}
