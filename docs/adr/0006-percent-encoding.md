# 6. Decode URLs with `percent-encoding` and `form_urlencoded`

Date: 2026-12-28. Status: accepted.

**Decision.** `Req::param` decodes with `percent-encoding`, and `Request::query` splits and decodes the
query with `form_urlencoded`. Both come from the project of the `url` crate, which is built on them; we do not need the rest of it.

**Why.** Both borrow when there is nothing to decode, and follow the URL standard where it is easy
to get wrong: `+` is a space in a query but not in a path, and `%zz` stays as it is.

**Consequences.** Two more dependencies; the second needs only the first. A query is flat: `a[]=1`
is a value called `a[]`, not a list as in Express.
