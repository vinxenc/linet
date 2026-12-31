#!/usr/bin/env bash
# The "helloworld" benchmark: GET / answered with a 13-byte plain text body.
# Prints Markdown; the results belong in benchmark/README.md. Needs Docker.
#
#   benchmark/helloworld.sh
#   SERVERS="linet linet-tls" LIMITS=1:2 benchmark/helloworld.sh
#
# Each server runs alone in a container limited to the CPUs and memory of LIMITS. wrk runs in
# a second one, on other CPUs, and shares its network, so requests go over loopback.
set -euo pipefail

RUNS=${RUNS:-5} SECS=${SECS:-2} LIMITS=${LIMITS:-1:2 2:4} # CPUs:GiB
CONNS=64
LOADS="1 16 browser"
. "$(dirname "$0")/common.sh"

# In the wrk container, where process 1 is the server. Prints one line per load of pipeline.lua:
# server, load, requests/s, p50 and p99 in µs, failed, server CPU %, wrk CPU %, peak RSS in MiB.
load() {
    local server=$1 threads=$2 load before start
    wait_ready "$server"
    TIMEFORMAT='wrk-time %R %U %S'
    for load in $LOADS; do
        local wrk=(wrk -t"$threads" -c$CONNS --latency -s /src/benchmark/pipeline.lua)
        "${wrk[@]}" -d1s "$(url "$server")" -- $load >/dev/null # warm up
        before=$(awk '{ print $14 + $15 }' /proc/1/stat) start=$(date +%s%N)
        { time "${wrk[@]}" -d"${SECS}s" "$(url "$server")" -- $load; } >/tmp/out 2>&1
        awk -v server="$server" -v load=$load -v ns=$(($(date +%s%N) - start)) \
            -v ticks=$(($(awk '{ print $14 + $15 }' /proc/1/stat) - before)) \
            -v rss="$(awk '/VmHWM/ { print $2 }' /proc/1/status)" '
            function us(t) { return t ~ /us$/ ? t + 0 : t ~ /ms$/ ? t * 1000 : t * 1000000 }
            $1 == "50%" { p50 = us($2) } $1 == "99%" { p99 = us($2) }
            /Socket errors|Non-2xx/ { failed = 1 } /Requests\/sec/ { rps = $2 }
            $1 == "wrk-time" { wrk = ($3 + $4) / $2 * 100 }
            END { print server, load, rps, p50, p99, failed + 0, ticks * 1e9 / ns, wrk, rss / 1024 }
        ' /tmp/out
    done
}

if [ "${1:-}" = load ]; then
    "$@"
    exit
fi

for limit in $LIMITS; do
    cpus=${limit%:*} gib=${limit#*:}
    # wrk needs up to twice the CPUs of the server, or it is wrk that gets measured.
    if ((vm_cpus < 3 * cpus || vm_mem <= gib << 30)); then
        echo "Docker has $vm_cpus CPUs and $((vm_mem >> 20)) MiB:" \
            "not enough for a server with $cpus CPUs and $gib GiB, and wrk" >&2
        exit 1
    fi
done

prepare
results=$(mktemp)
trap 'stop_server; rm -f "$results"' EXIT

print_versions
echo "- $CONNS connections, median of $RUNS runs of ${SECS}s after 1s of warm-up, order rotated"

for limit in $LIMITS; do
    cpus=${limit%:*} gib=${limit#*:}
    : >"$results"
    for ((run = 0; run < RUNS; run++)); do
        for ((i = 0; i < ${#SERVERS[@]}; i++)); do
            server=${SERVERS[(run + i) % ${#SERVERS[@]}]}
            start_server "$server" "$cpus" "$gib"
            in_image -e SECS="$SECS" --cpuset-cpus "$cpus-$((vm_cpus - 1))" \
                --network container:$SERVER --pid container:$SERVER \
                $IMAGE /src/benchmark/helloworld.sh load "$server" $((2 * cpus)) >>"$results"
            stop_server
        done
    done

    for load in $LOADS; do
        echo
        what="pipelining $load"
        [ $load != browser ] || what="13 headers"
        echo "**$cpus CPU, $gib GiB RAM, $what** (wrk: $((2 * cpus)) threads)"
        echo
        echo "| Server | Requests/s | min – max | p50 / p99 µs | Server CPU | wrk CPU | Peak RSS | Failed runs |"
        echo "| --- | --- | --- | --- | --- | --- | --- | --- |"
        for server in "${SERVERS[@]}"; do
            column() { awk -v s="$server" -v l=$load -v c="$1" '$1 == s && $2 == l { print $c }' "$results" | sort -n; }
            median() { column "$1" | awk '{ v[NR] = $1 } END { printf "%.0f", v[int((NR + 1) / 2)] }'; }
            # The percentiles of wrk are wrong with pipelining: it drops samples.
            latency=–
            [ $load = 16 ] || latency="$(median 4) / $(median 5)"
            printf '| %s | %.0f | %.0f – %.0f | %s | %s%% | %s%% | %s MiB | %s |\n' "$server" \
                "$(median 3)" "$(column 3 | head -1)" "$(column 3 | tail -1)" "$latency" \
                "$(median 7)" "$(median 8)" "$(median 9)" "$(column 6 | awk '{ n += $1 } END { print n }')"
        done
    done
done
