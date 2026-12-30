# 11. TLS with rustls, around the handler

Date: 2026-12-30. Status: accepted.

**Context.** HTTPS needs TLS 1.2 and 1.3. An idle connection should hold no buffers, a server without TLS
should pay nothing, and a later io_uring backend should not need TLS code of its own.

**Decision.** `linet_http::Tls` is a `ConnectionHandler` around the one of HTTP. It gets records from the
backend and lends plaintext to the inner handler. It uses the unbuffered API of rustls 0.23, with
`aws-lc-rs` for the cryptography, and it is behind the feature `tls`.

**Why.**

- Around the handler, not in the socket: the backend stays as it is. Its queue, backpressure, timeouts and slow
  close work on records as they do on plaintext.
- The unbuffered API: the buffers are ours, so they can be freed when a connection is idle. The other API of
  0.23 keeps at least 4 KiB for each connection.
- `aws-lc-rs`: the default of rustls, and it has the post-quantum key exchange, which `ring` does not.
- A feature, not a crate: it is one file. Not a default, because `aws-lc-rs` builds a library written in C.

**Consequences.**

- The feature needs a C compiler, and so do the tests, also without it: `rcgen` makes their certificates.
- All workers share the sessions that clients resume, in a cache with a lock. It is the only state they share, and
  only handshakes use it.
- rustls 0.24 has only one API, in which the caller also keeps the buffers, but the calls are different and `ring`
  is gone. So only `http/src/tls.rs` calls rustls. `Tls::new` takes a `ServerConfig`, so for
  applications that use it the update is a breaking change.
- After an error rustls must not read the same bytes again, and it must always get all bytes that were not
  discarded: it remembers positions in them.
