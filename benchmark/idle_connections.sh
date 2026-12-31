#!/usr/bin/env bash
# The "idle-connections" benchmark: the memory a server needs per keep-alive connection that
# was used for one request and is now silent.
# Prints Markdown; the results belong in benchmark/README.md. Needs Docker.
#
#   benchmark/idle_connections.sh
#   SERVERS="linet linet-tls" benchmark/idle_connections.sh
#
# The server runs in a container limited to 1 CPU and 2 GiB, the client in a second one that
# shares its network. At the end every connection is used again, to prove that it was kept.
set -euo pipefail

RUNS=${RUNS:-3} GOALS=${GOALS:-10000 50000} GIB=${GIB:-2}
. "$(dirname "$0")/common.sh"

# In the client container, where process 1 is the server. Prints one line per goal:
# server, connections, bytes of server memory (RSS) per connection.
measure() {
    local server=$1 cert= rss rss0 goal
    [ "$server" != linet-tls ] || cert=/build/cert.pem
    wait_ready "$server"
    # Not a coproc: the bash of macOS, which reads this file too, does not know it.
    mkfifo /tmp/to /tmp/from
    /build/target/release/idle_client "$(port "$server")" "$cert" 1 $GOALS </tmp/to >/tmp/from &
    exec 5>/tmp/to 4</tmp/from
    for goal in 1 $GOALS; do
        read -r reached <&4
        [ "$reached" = "$goal" ]
        rss=$(awk '/VmRSS/ { print $2 * 1024 }' /proc/1/status)
        if [ "$goal" = 1 ]; then
            rss0=$rss # what the server needs anyway
        else
            echo "$server $goal $(((rss - rss0) / goal))"
        fi
        echo >&5
    done
    read -r reached <&4
    [ "$reached" = "all alive" ]
}

if [ "${1:-}" = measure ]; then
    "$@"
    exit
fi

if ((vm_cpus < 2 || vm_mem <= GIB << 30)); then
    echo "Docker has $vm_cpus CPUs and $((vm_mem >> 20)) MiB: not enough" >&2
    exit 1
fi
prepare
results=$(mktemp)
trap 'stop_server; rm -f "$results"' EXIT

for ((run = 0; run < RUNS; run++)); do
    for server in "${SERVERS[@]}"; do
        start_server "$server" 1 "$GIB"
        in_image -v $IMAGE:/build:ro -e GOALS="$GOALS" --cpuset-cpus "1-$((vm_cpus - 1))" \
            --ulimit nofile=200000:200000 --network container:$SERVER --pid container:$SERVER \
            $IMAGE /src/benchmark/idle_connections.sh measure "$server" >>"$results"
        stop_server
    done
done

print_versions
echo "- Median of $RUNS runs"
for goal in $GOALS; do
    echo
    echo "#### 1 CPU, $GIB GiB RAM, $goal idle connections"
    echo
    echo "| Server | Server memory per connection | min – max |"
    echo "| --- | --- | --- |"
    for server in "${SERVERS[@]}"; do
        column() { awk -v s="$server" -v g="$goal" -v c="$1" '$1 == s && $2 == g { print $c }' "$results" | sort -n; }
        median() { column "$1" | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }
        echo "| $server | $(median 3) B | $(column 3 | head -1) – $(column 3 | tail -1) |"
    done
done
