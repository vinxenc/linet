# Shared by the benchmark scripts, which source it. Runs on the host and in the containers.

SERVERS=(linet hyper actix ntex uws)
IMAGE=linet-benchmark SERVER=linet-benchmark-server

# In a container: builds all servers into /build and prints the versions.
build() {
    export CARGO_TARGET_DIR=/build/target CARGO_HOME=/build/cargo
    # A copy, because /src is read-only and cargo writes next to the sources.
    mkdir -p /work/uws && cd /src
    cp -r Cargo.toml Cargo.lock core http io proto rt-tokio server benchmark /work/
    cargo build --release --manifest-path /work/benchmark/Cargo.toml >&2
    cargo build --release --manifest-path /work/Cargo.toml -p linet-server --example hello >&2
    cp /build/target/release/examples/hello /build/target/release/linet
    cd /work/uws
    gcc -O3 -flto -DLIBUS_NO_SSL -I/uws/uSockets/src -c /uws/uSockets/src/*.c \
        /uws/uSockets/src/eventing/*.c /uws/uSockets/src/crypto/*.c
    g++ -O3 -flto -std=c++20 -DLIBUS_NO_SSL -DUWS_NO_ZLIB -I/uws/src -I/uws/uSockets/src \
        /src/benchmark/uws.cpp ./*.o -o /build/target/release/uws

    echo "- Linux $(uname -rm), $(rustc -V)"
    grep -A1 -E '^name = "(hyper|actix-web|ntex)"$' /work/benchmark/Cargo.lock |
        awk -F'"' '/^name/ { n = $2 } /^version/ { print "- " n " " $2 }'
    echo "- uWebSockets $(git -C /uws describe --tags)"
}

# wait_ready NAME: in a client container, where process 1 is the server, until it listens.
wait_ready() {
    local deadline=$((SECONDS + 10))
    until (exec 3<>/dev/tcp/127.0.0.1/8080) 2>/dev/null; do
        if [ ! -d /proc/1 ] || ((SECONDS >= deadline)); then
            echo "$1 does not listen on port 8080" >&2
            exit 1
        fi
        sleep 0.1
    done
}

# The rest runs on the host.

in_image() { docker run --rm -v "$PWD:/src:ro" "$@"; }

# Builds the image and the servers.
prepare() {
    docker build -q -t $IMAGE benchmark >&2
    versions=$(in_image -v $IMAGE:/build $IMAGE bash -c 'set -e; . /src/benchmark/common.sh; build')
}

print_versions() {
    echo "- Date $(date -u +%F), linet $(git describe --always --dirty)"
    echo "$versions"
    echo "- Docker host: $vm_cpus CPUs, $((vm_mem >> 20)) MiB in total"
}

# start_server NAME CPUS GIB: on the first CPUs, without swap. Only linet reads IDLE_TIMEOUT;
# the others have theirs in the source.
start_server() {
    docker run -d --name $SERVER --cpuset-cpus "0-$(($2 - 1))" --memory "${3}g" --memory-swap "${3}g" \
        --ulimit nofile=200000:200000 --sysctl net.ipv4.ip_local_port_range="1024 65535" \
        -e IDLE_TIMEOUT=600 -v $IMAGE:/build:ro $IMAGE "/build/target/release/$1" >/dev/null
}

stop_server() { docker rm -f $SERVER >/dev/null 2>&1 || true; }

if command -v docker >/dev/null; then
    cd "$(dirname "$0")/.."
    read -r vm_cpus vm_mem <<<"$(docker info --format '{{.NCPU}} {{.MemTotal}}')"
fi
