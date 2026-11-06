# Tests run as part of the build, so CI needs nothing but a Docker daemon.
FROM rust:1.99.1-alpine3.22 AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo test --release --locked && cargo build --release --locked

FROM alpine:3.22.2

LABEL org.opencontainers.image.title="ffaerber/torrent-mcp" \
      org.opencontainers.image.description="BitTorrent client for agents: MCP tools, Prometheus metrics, no web UI" \
      org.opencontainers.image.source="https://github.com/ffaerber/torrent-mcp"

# wireguard-tools + iptables for the tunnel and kill switch (entrypoint.sh);
# su-exec to drop root once they are up.
RUN apk add --no-cache ca-certificates wireguard-tools iptables ip6tables su-exec
COPY --from=build /src/target/release/torrent-mcp /usr/local/bin/torrent-mcp
COPY entrypoint.sh /entrypoint.sh

ENV DOWNLOAD_DIR=/downloads STATE_DIR=/state LISTEN=0.0.0.0:8080 PEER_PORT=6881
EXPOSE 8080 6881 6881/udp

HEALTHCHECK --interval=30s --timeout=3s --start-period=20s --retries=3 \
  CMD wget -qO- http://127.0.0.1:8080/health >/dev/null || exit 1

ENTRYPOINT ["/entrypoint.sh"]
