# Tools only: the sources are mounted (see helloworld.sh).
FROM rust:slim
ARG UWS=v20.81.0
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates g++ gcc git make wrk zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*
# Only the submodule it needs without TLS; the others are large.
RUN git clone --depth 1 --branch $UWS https://github.com/uNetworking/uWebSockets.git /uws \
    && git -C /uws submodule update --init --depth 1 uSockets
# Its limits for idle connections cannot be set: 10 s is too short for idle_connections.sh.
RUN sed -i -E 's/(HTTP_IDLE_TIMEOUT_S|HTTP_TIMEOUT_S) = 10;/\1 = 200;/' /uws/src/*.h \
    && [ "$(grep -hE 'HTTP_(IDLE_)?TIMEOUT_S = 200;' /uws/src/*.h | wc -l)" = 2 ]
