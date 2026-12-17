# Builder stage
FROM rust:1-trixie@sha256:df62ac7989cb1de3fe91497ed50fdb5148534baafcb75bdabef0a5f7b965f7a2 AS builder

WORKDIR /app

# Copy source code
COPY . .

# Build the release binary and prepare the runtime cache mount point.
RUN cargo build --locked --release && mkdir -p /app/cache

# Runtime stage
FROM gcr.io/distroless/cc-debian13@sha256:d3060f1f46d2e4b2e11b5dfc1244df4402ec9f3e3cc2ecca5eae6bd1ee76890a

WORKDIR /app

# Run as distroless nonroot and keep Zebra's peer cache out of /root.
ENV XDG_CACHE_HOME=/cache \
    ZEEDER__DNS__LISTEN_ADDR=0.0.0.0:1053

COPY --from=builder --chown=65532:65532 /app/target/release/zeeder /app/zeeder
COPY --from=builder --chown=65532:65532 /app/cache /cache

# 1053: DNS (UDP/TCP)
# 9999: Metrics (TCP)
# 8080: Health and readiness (TCP)
EXPOSE 1053/udp 1053/tcp 9999/tcp 8080/tcp

USER 65532:65532

ENTRYPOINT ["/app/zeeder", "start"]
