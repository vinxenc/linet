# 5. Use `matchit` for the router of `linet-http`

Date: 2026-12-27. Status: accepted.

**Context.** The router must find the route of a request among many, and the values of its
parameters, without copying the path.

**Decision.** `linet_http::RouteTable` stores the routes in `matchit`, a radix tree that axum uses as well.
Our code only translates the path syntax of Express (`:id`, `*path`) and picks the tree: one per
method, and in it one for routes with a wildcard, which is searched last.

**Why.** Its values borrow from the path, and up to three of them need no allocation.

**Consequences.** One more dependency; it has none of its own. The order of
registration does not matter, unlike in Express: fixed text wins over a parameter, and routes with a
wildcard come last, so `/:a/:b` wins over `/static/*path`. Some routes are refused at startup
although Express takes them: two parameters in one segment (`/:from-:to`), a wildcard without a name
(`*`, Express 4) or not at the end, optional parts, and `/:a/*b` next to `/*c`.
