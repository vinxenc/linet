#!/usr/bin/env bash
# The "feed-api" benchmark: examples/feed-api against other servers of the same API, with Postgres.
# Prints Markdown; the results belong in benchmark/README.md. Needs Docker with 4 CPUs.
#
#   benchmark/feed_api.sh          # build, seed, the 42 tests of the challenge, then the load
#   SERVERS="linet axum" RUNS=1 LOADS="10000 20000" benchmark/feed_api.sh
#
# A number in LOADS is that many users who scroll the feed; "posts" and "feed" are one route, as fast as possible.
#
# CPU 0 is for the server, 1 for the load, 2 and 3 for Postgres. All share one network, so requests and
# queries go over loopback. Every run has a new server and a new copy of the database.
set -euo pipefail

CHALLENGE=b1f40be2833b550813f8a382715fbbcc86c2ed34 # of github.com/arjaythedev/million-users-challenge
ALL="linet axum tokio-by-hand c-epoll gin fastify aspnet"
RUNS=${RUNS:-3} LOADS=${LOADS:-10000 20000 posts feed}
WANTED=${SERVERS:-$ALL}
. "$(dirname "$0")/common.sh"
IMAGE=linet-benchmark-feed SERVER=linet-benchmark-feed-server PG=linet-benchmark-feed-pg
read -ra SERVERS <<<"$WANTED"
C=/build/challenge

# --- In a container ---

folder() {
    case $1 in
    linet) echo /build/linet/examples/feed-api ;;
    axum) echo $C/examples/rust ;;
    tokio-by-hand) echo $C/submissions/rust-tokio-unorig-username ;;
    c-epoll) echo $C/submissions/c-epoll-unorig-username ;;
    gin) echo $C/examples/go ;;
    fastify) echo $C/examples/node ;;
    aspnet) echo $C/examples/csharp ;;
    *) echo "no server $1" >&2 && return 1 ;;
    esac
}

fetch() {
    [ -d $C ] || git clone -q https://github.com/arjaythedev/million-users-challenge $C
    git -C $C checkout -q $CHALLENGE
    (cd $C/bench/mload && go build -o /build/mload .)
    mkdir -p /build/linet
    cd /src && cp -R Cargo.toml Cargo.lock core examples framework http io plugins proto rt-tokio /build/linet/
}

# The servers in Rust with the same compiler and flags: those of the challenge (`target-cpu=native`).
build_one() {
    cd "$(folder "$1")"
    case $1 in
    linet | axum | tokio-by-hand)
        local package=()
        [ "$1" != linet ] || package=(-p feed-api --bin feed-api)
        CARGO_HOME=/build/cargo-$1 RUSTFLAGS="-C target-cpu=native" \
            cargo build -q --release --locked "${package[@]}"
        ;;
    *) HOME=/build bash build.sh ;;
    esac
}

wait_healthy() {
    local deadline=$((SECONDS + 30))
    until curl -sf http://127.0.0.1:3000/health >/dev/null && curl -sf http://127.0.0.1:3001/health >/dev/null; do
        ((SECONDS < deadline)) || { echo "$1 is not healthy" >&2 && exit 1; }
        sleep 0.2
    done
}

# cgroup ID: the directory of a container, which depends on the cgroup driver of Docker.
cgroup() {
    local dir
    for dir in /cgroup/docker/"$1" /cgroup/system.slice/docker-"$1".scope; do
        [ ! -r "$dir/cpu.stat" ] || { echo "$dir" && return; }
    done
    echo "no cgroup v2 of the container $1" >&2
    return 1
}

# CPU time in µs of the server, Postgres and this container, the time in ns, and the memory of the server in bytes.
cpu() {
    local dir
    for dir in "$server_cgroup" "$pg_cgroup" "/cgroup$(cut -d: -f3 /proc/self/cgroup)"; do
        awk '/^usage_usec/ { printf "%s ", $2 }' "$dir/cpu.stat"
    done
    echo "$(date +%s%N) $(awk '/^anon / { print $2 }' "$server_cgroup/memory.stat")"
}

# line SERVER LOAD REQUESTS P50 P99 FAILED BEFORE AFTER: requests/s, µs of CPU per request of the server and of
# Postgres, and the use of the CPUs in %.
line() {
    awk -v name="$1 $2" -v n="$3" -v p50="$4" -v p99="$5" -v failed="$6" -v a="$7" -v b="$8" \
        'BEGIN {
        split(a, x); split(b, y); us = (y[4] - x[4]) / 1000
        for (i = 1; i <= 3; i++) d[i] = y[i] - x[i]
        print name, n / us * 1e6, d[1] / n, d[2] / n, p50, p99, d[1] / us * 100, d[2] / us * 100, d[3] / us * 100, y[5] / 1048576, failed
    }'
}

scroll() {
    local server=$1 users=$2 ticks=0 requests=0 before after out
    # Users that scroll the feed, half as long idle as in mload by default. One round takes 10 s on average, as
    # the ramp, so the load is even. CPU time from second 15 to 30, memory at the
    # end of that, latency of the whole run.
    rm -f /tmp/mload.json
    while read -r out; do
        [[ $out == t=* ]] || continue
        ticks=$((ticks + 1))
        if ((ticks > 3 && ticks <= 6)); then
            out=${out#*req/s=}
            requests=$((requests + ${out%% *} * 5))
        fi
        [ $ticks != 3 ] || before=$(cpu)
        [ $ticks != 6 ] || after=$(cpu)
    done < <(/build/mload -target 127.0.0.1 -ports 3000,3001 -users "$users" -ramp 10s -hold 21s \
        -think-scale 0.5 -tokens $C/seed/tokens.json -out /tmp/mload.json)
    # It writes the file at the end.
    if [ ! -s /tmp/mload.json ] || ((ticks < 6)); then
        echo "$server: mload failed with $users users" >&2
        exit 1
    fi
    line "$server" "$users" $requests "$(jq '.p50_ms * 1000' /tmp/mload.json)" "$(jq '.p99_ms * 1000' /tmp/mload.json)" \
        "$(jq .fails /tmp/mload.json)" "$before" "$after"
}

load() {
    local server=$1 requests p50 p99 failed before after load
    server_cgroup=$(cgroup "$SERVER_ID")
    pg_cgroup=$(cgroup "$PG_ID")
    wait_healthy "$server"
    ulimit -n 200000
    # As many requests as possible, for "posts" and "feed". 512 connections, because some servers collect queries for a few ms: with 64
    # they wait most of the time.
    for load in $LOADS; do
        if [[ $load != [pf]* ]]; then
            scroll "$server" "$load"
            continue
        fi
        local wrk=(wrk -t1 -c512 --latency http://127.0.0.1:3000/feed)
        [ $load = feed ] || wrk=(wrk -t1 -c512 --latency -s /src/benchmark/feed-api/posts.lua http://127.0.0.1:3000)
        "${wrk[@]}" -d2s >/dev/null
        before=$(cpu)
        "${wrk[@]}" -d4s >/tmp/out
        after=$(cpu)
        read -r requests p50 p99 failed < <(awk '
            function us(t) { return t ~ /us$/ ? t + 0 : t ~ /ms$/ ? t * 1000 : t * 1000000 }
            $1 == "50%" { p50 = us($2) } $1 == "99%" { p99 = us($2) } / requests in / { n = $1 }
            /Socket errors|Non-2xx/ { failed = 1 } END { print n, p50, p99, failed + 0 }' /tmp/out)
        line "$server" $load "$requests" "$p50" "$p99" "$failed" "$before" "$after"
    done
}

case ${1:-} in
fetch | build_one | wait_healthy | load)
    "$@"
    exit
    ;;
esac

# --- On the host ---

run_in() { in_image -v $IMAGE:/build "$@"; }
sql() { docker exec $PG psql -qXAt -v ON_ERROR_STOP=1 -U postgres "$@"; }

start_feed() {
    sql -c "DROP DATABASE IF EXISTS feed WITH (FORCE)" -c "CREATE DATABASE feed TEMPLATE feed_seed" -c CHECKPOINT
    # 8 connections to Postgres: what the frameworks of the challenge take for one CPU. The two by hand have a
    # fixed number: tokio-by-hand 128, c-epoll 64.
    docker run -d --name $SERVER --network container:$PG --cpuset-cpus 0 --memory 2g --memory-swap 2g \
        --ulimit nofile=200000:200000 -v $IMAGE:/build:ro -v "$PWD:/src:ro" \
        -e DATABASE_URL=postgres://postgres:feed@127.0.0.1:5432/feed -e JWT_SECRET=million-users-challenge \
        -e HOST=127.0.0.1 -e PORT=3000 -e EXTRA_PORT=3001 -e DB_POOL=8 \
        $IMAGE bash "$(folder "$1")/start.sh" >/dev/null
}

[ "$vm_cpus" -ge 4 ] || { echo "Docker has $vm_cpus CPUs, 4 are needed" >&2 && exit 1; }
results=$(mktemp -d)
trap 'stop_server; docker rm -fv $PG >/dev/null 2>&1 || true; rm -rf "$results"' EXIT

docker build -q -t $IMAGE benchmark/feed-api >&2
script=/src/benchmark/feed_api.sh
run_in $IMAGE $script fetch >&2
# At the same time: Postgres with the seed, and all servers.
docker run -d --name $PG --cpuset-cpus 2-3 --shm-size 1g -e POSTGRES_PASSWORD=feed \
    --ulimit nofile=200000:200000 --sysctl net.ipv4.ip_local_port_range="1024 65535" --sysctl net.core.somaxconn=65535 \
    postgres:18-alpine -c shared_buffers=1GB -c max_connections=600 -c random_page_cost=1.1 -c jit=off \
    -c enable_memoize=off -c max_wal_size=4GB -c checkpoint_timeout=15min >/dev/null
pids=()
for server in "${SERVERS[@]}"; do
    run_in $IMAGE $script build_one "$server" >"$results/build-$server" 2>&1 &
    pids+=($!)
done
deadline=$((SECONDS + 30))
until docker exec $PG pg_isready -q -h 127.0.0.1; do
    ((SECONDS < deadline)) || { docker logs $PG >&2 && exit 1; }
    sleep 0.5
done
run_in --network container:$PG -e PGHOST=127.0.0.1 -e PGUSER=postgres -e PGPASSWORD=feed \
    $IMAGE bash $C/seed/make-seed.sh >&2
for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || { cat "$results/build-${SERVERS[$i]}" >&2 && exit 1; }
done

echo "- Date $(date -u +%F), linet $(git describe --always --dirty), challenge $CHALLENGE"
run_in $IMAGE bash -c 'echo "- Linux $(uname -rm), $(rustc -V), $(go version | cut -d" " -f3), node $(/opt/node22/bin/node -v), .NET $(dotnet --version)"'
echo "- $(docker exec $PG postgres --version), Docker host: $vm_cpus CPUs, $((vm_mem >> 20)) MiB in total"

# A server that answers wrong is not measured.
for server in "${SERVERS[@]}"; do
    start_feed "$server"
    in_image -v $IMAGE:/build:ro --network container:$PG $IMAGE \
        bash -c "$script wait_healthy $server && bash $C/test/test.sh http://127.0.0.1:3000" >"$results/test" 2>&1 ||
        { cat "$results/test" && docker logs $SERVER && exit 1; } >&2
    echo "- Tests, $server: $(tail -1 "$results/test")"
    stop_server
done

for ((run = 0; run < RUNS; run++)); do
    for ((i = 0; i < ${#SERVERS[@]}; i++)); do
        server=${SERVERS[(run + i) % ${#SERVERS[@]}]}
        start_feed "$server"
        id() { docker inspect -f '{{.Id}}' "$1"; }
        in_image --cpuset-cpus 1 --network container:$PG --cgroupns host -v /sys/fs/cgroup:/cgroup:ro \
            --ulimit nofile=200000:200000 -v $IMAGE:/build:ro -e SERVER_ID="$(id $SERVER)" -e PG_ID="$(id $PG)" -e LOADS="$LOADS" \
            $IMAGE $script load "$server" | tee -a "$results/all" >&2
        stop_server
    done
done

for load in $LOADS; do
    # mload counts requests; of wrk only a run with an error is counted.
    failed="Failed runs"
    [[ $load == [pf]* ]] || failed="Failed requests"
    echo
    case $load in
    posts) echo "#### \`GET /posts/:id\`, as many as possible (wrk: 512 connections)" ;;
    feed) echo "#### \`GET /feed\`, as many as possible (wrk: 512 connections)" ;;
    *) echo "#### $load users who scroll the feed" ;;
    esac
    echo
    echo "| Server | Requests/s | Server CPU per request | min – max | Postgres CPU per request | p50 / p99 ms | Server CPU | Postgres CPU (of 200%) | Load CPU | Memory, with the connections of the users | $failed |"
    echo "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    for server in "${SERVERS[@]}"; do
        column() { awk -v s="$server" -v l=$load -v c="$1" '$1 == s && $2 == l { print $c }' "$results/all" | sort -n; }
        median() { column "$1" | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }
        memory=–
        [[ $load == [pf]* ]] || memory="$(median 11 | awk '{ printf "%.0f MiB", $1 }')"
        printf '| %s | %.0f | %.1f µs | %.1f – %.1f | %.0f µs | %.2f / %.2f | %.0f%% | %.0f%% | %.0f%% | %s | %s |\n' \
            "$server" "$(median 3)" "$(median 4)" "$(column 4 | head -1)" "$(column 4 | tail -1)" "$(median 5)" \
            "$(median 6 | awk '{ print $1 / 1000 }')" "$(median 7 | awk '{ print $1 / 1000 }')" \
            "$(median 8)" "$(median 9)" "$(median 10)" "$memory" "$(column 12 | awk '{ n += $1 } END { print n }')"
    done
done
