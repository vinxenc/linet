# 10. Futures of our own with `pin-project-lite`

Date: 2026-12-29. Status: accepted.

**Decision.** Where an `async` block costs too much, `linet-http` writes the future by hand and uses
`pin-project-lite` to reach the future inside it. So far that is one: `Attempt`, around every handler.

**Why.** An `async` block that only waits for another future has room for it twice, and copies it from one
place to the other. In front of a handler that future holds the whole request, so this was 312 of 3,454
instructions of a small one. To poll a pinned field needs `unsafe`, which this workspace denies; the crate
has that code, checked by many users.

**Consequences.** No new code to build: tokio already needs the crate, and it has no dependencies or procedural
macros. For anything that is not on the way of every request, an `async` block stays the first choice.
