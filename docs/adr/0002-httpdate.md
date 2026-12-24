# 2. Use `httpdate` in `linet-server`

Date: 2026-12-24. Status: accepted.

**Context.** Every response carries a `Date` header. The standard library cannot format dates.

**Decision.** `linet-server` formats it with `httpdate`, which hyper uses as well, instead of code
of our own. `linet-h1` only takes the finished bytes, so it needs neither the crate nor a clock.

**Consequences.** One more dependency; it has none of its own. Speed does not matter here: each
worker formats the date once per second. It can also parse dates, for `If-Modified-Since` later.
