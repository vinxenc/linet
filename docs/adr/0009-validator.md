# 9. Check what clients send with `validator`

Date: 2026-12-29. Status: accepted.

**Decision.** `linet_plugins::valid` takes any type that implements `validator::Validate`, usually with
its derive macro. We have no trait of our own.

**Why.** It is the usual crate for this, with rules for lengths, ranges, email addresses and URLs. One
function on a value works for everything that `Req` can read (`json`, `query_as`, `params_as`, `form_as`), so
no middleware is needed: the handler has the value where it uses it, as with `req.json()`.
`garde` can count UTF-16 units, which nothing here needs.

**Consequences.** `linet-http` does not depend on it. It brings `regex` and `url` with their tables, also for an
application that only wants another plugin. A feature could leave them out, once somebody needs that.
