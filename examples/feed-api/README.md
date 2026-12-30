# Feed API

The API of the [million-users-challenge](https://github.com/arjaythedev/million-users-challenge) on linet:
five routes, JWT, and Postgres. It is the acceptance test of the framework API (M3 in the
[roadmap](../../ROADMAP.md)).

- `src/api.rs`: the routes, the guard for the token, and the error messages.
- `src/db.rs`: the connections of a worker. Its requests share them, so queries are pipelined, and a
  connection that breaks is opened again.
- `src/main.rs`: settings from the environment, and two ports for each worker.

## Run the tests of the challenge

They need Postgres, `psql`, `jq`, Node and a clone of the challenge:

```sh
git clone https://github.com/arjaythedev/million-users-challenge
docker run -d --name feed-pg -e POSTGRES_PASSWORD=feed -p 127.0.0.1:55432:5432 postgres:18-alpine
export PGHOST=127.0.0.1 PGPORT=55432 PGUSER=postgres PGPASSWORD=feed
bash million-users-challenge/seed/make-seed.sh # about a minute
bash million-users-challenge/test/run.sh path/to/linet/examples/feed-api
```

| Variable | Default | |
| --- | --- | --- |
| `DATABASE_URL`, `JWT_SECRET` | – | Needed |
| `HOST`, `PORT`, `EXTRA_PORT` | `127.0.0.1`, 3000, 3001 | |
| `WORKERS` | One per CPU | |
| `DB_POOL` | 32 | Connections of all workers together, rounded up to the same number for each. Many more than Postgres has CPUs make the p99 longer once it is at its limit, see [the benchmark](../../benchmark/README.md#where-the-p99-comes-from) |

CI does not run them, because it has no Postgres. Last result: 42 of 42, with 1 and with 4 workers (2026-12-29,
challenge b1f40be).

## Different from the reference server in Node

Found with 91 requests to both (2026-12-29, the script is not kept). `test.sh` checks none of these:

- A `/` at the end makes no difference: `/feed/` is `/feed`, and `GET /posts/` is a 404, not a 400.
- An empty id, `/posts//like`, is a 404 and not a 400.
- An id that is not UTF-8 (`%ff`) is also a 400, but with the text for a wrong id.
- Half of a surrogate pair (`"\ud800"`) is not valid JSON here; Node stores U+FFFD for it.

Not done: compressed answers, which are optional. `cpu.py` compares the CPU time with routes written by
hand; the result is in the [roadmap](../../ROADMAP.md), at the end of M3.
