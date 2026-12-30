# Tools only, for all servers of feed_api.sh and for its load. The sources are mounted or cloned.
FROM golang:1.27-trixie AS go
FROM node:22-trixie-slim AS node
FROM mcr.microsoft.com/dotnet/sdk:10.0 AS dotnet

FROM rust:slim-trixie
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl g++ gcc git jq libicu76 make openssl \
        postgresql-client wrk \
    && rm -rf /var/lib/apt/lists/*
COPY --from=go /usr/local/go /usr/local/go
# Where the scripts of the challenge look for it.
COPY --from=node /usr/local /opt/node22
COPY --from=dotnet /usr/share/dotnet /usr/share/dotnet
RUN ln -s /usr/share/dotnet/dotnet /usr/local/bin/dotnet
ENV PATH=/usr/local/go/bin:/opt/node22/bin:$PATH
