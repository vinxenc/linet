use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Poll, Waker};

use linet_io::ConnectionHandler;

use crate::HttpError;

/// A writer waits once this many bytes have not been taken by the connection.
pub(crate) const LIMIT: usize = 16 * 1024;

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
    /// How many bytes that will be, if it is known.
    pub(crate) length: Option<u64>,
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
    pub(crate) fn new<F>(length: Option<u64>, write: F) -> Self
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        let written = Written::default();
        let mut writer = BodyWriter(written.clone());
        let future = Box::pin(async move { write(&mut writer).await });
        Self(Box::new(Parts {
            future,
            written,
            length,
        }))
    }

    pub(crate) fn length(&self) -> Option<u64> {
        self.0.length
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

/// The body of a request on its way from the connection to a handler that reads it while it arrives.
#[derive(Clone, Default)]
pub(crate) struct Arriving(Rc<ArrivingBody>);

#[derive(Default)]
struct ArrivingBody {
    /// What the handler has not taken yet.
    bytes: RefCell<Vec<u8>>,
    end: Cell<Option<End>>,
    /// Of a handler that waits for bytes.
    reader: Cell<Option<Waker>>,
    /// Of the connection, if it has something to do once the handler reads: to take input that it
    /// holds back, or to ask the client for the body.
    connection: Cell<Option<Waker>>,
}

/// Why nothing more arrives.
#[derive(Clone, Copy)]
pub(crate) enum End {
    /// That was all.
    Complete,
    /// The status that an error of this kind has, and what happened.
    Broken(u16, &'static str),
}

impl Arriving {
    /// One that is here already.
    pub(crate) fn complete(bytes: Vec<u8>) -> Self {
        let body = ArrivingBody::default();
        body.bytes.replace(bytes);
        body.end.set(Some(End::Complete));
        Self(Rc::new(body))
    }

    /// The next bytes, `None` after the last ones.
    pub(crate) async fn read(&self) -> Result<Option<Vec<u8>>, HttpError> {
        poll_fn(|context| {
            let body = &*self.0;
            let bytes = body.bytes.take();
            if bytes.is_empty() && body.end.get().is_none() {
                body.reader.set(Some(context.waker().clone()));
            }
            // If the connection is what polls this, it looks by itself.
            if let Some(waker) = body.connection.take()
                && !waker.will_wake(context.waker())
            {
                waker.wake();
            }
            if !bytes.is_empty() {
                return Poll::Ready(Ok(Some(bytes)));
            }
            match body.end.get() {
                Some(End::Complete) => Poll::Ready(Ok(None)),
                Some(End::Broken(status, text)) => Poll::Ready(Err(HttpError::new(status, text))),
                None => Poll::Pending,
            }
        })
        .await
    }

    /// Lets `fill` add bytes, and wakes the reader if it did: not if that has the waker of the connection,
    /// `own`, which polls it anyway.
    pub(crate) fn fill<T>(&self, own: &Waker, fill: impl FnOnce(&mut Vec<u8>) -> T) -> T {
        let mut bytes = self.0.bytes.borrow_mut();
        let before = bytes.len();
        let result = fill(&mut bytes);
        let filled = bytes.len() > before;
        drop(bytes);
        if filled {
            self.wake_reader(Some(own));
        }
        result
    }

    /// Only the first end counts.
    pub(crate) fn finish(&self, end: End, own: Option<&Waker>) {
        if self.end().is_none() {
            self.0.end.set(Some(end));
            self.wake_reader(own);
        }
    }

    fn wake_reader(&self, own: Option<&Waker>) {
        if let Some(waker) = self.0.reader.take()
            && !own.is_some_and(|own| own.will_wake(&waker))
        {
            waker.wake();
        }
    }

    pub(crate) fn end(&self) -> Option<End> {
        self.0.end.get()
    }

    /// Not so much is waiting for the handler that the client has to wait too.
    pub(crate) fn has_room(&self) -> bool {
        self.0.bytes.borrow().len() < LIMIT
    }

    /// Wakes `connection` once somebody reads.
    pub(crate) fn watch(&self, connection: &Waker) {
        self.0.connection.set(Some(connection.clone()));
    }

    /// The handler has taken everything and waits for more.
    pub(crate) fn is_wanted(&self) -> bool {
        let reader = self.0.reader.take();
        let wanted = reader.is_some();
        self.0.reader.set(reader);
        wanted
    }
}
