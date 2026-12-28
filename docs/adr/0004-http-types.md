# 4. Take HTTP types from the `http` crate

Date: 2026-12-26. Status: accepted.

**Decision.** `linet-core` re-exports `StatusCode` of the `http` crate, which hyper, axum and most of
the ecosystem use, instead of a type of our own. Other types follow when they are needed, if they
fit: `HeaderMap` copies every header, for example, and the core must not.

Since 2026-12-28 also `HeaderName` and `HeaderValue`, for the headers of a response: they cannot
hold a line break, so a value cannot start a header of its own. A response keeps them in a
list behind one pointer, which takes no allocation while it is empty. The headers of a request stay
places in its bytes.

**Why.** It has every status code with its text, and users know it already.

**Consequences.** Two more dependencies below it, `bytes` and `itoa`. The text of 413 is the older
"Payload Too Large"; clients ignore it.
