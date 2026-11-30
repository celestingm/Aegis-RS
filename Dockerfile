# Stage 1: Builder
# Pinned recent toolchain (code uses u64::is_multiple_of, stable since Rust 1.87)
FROM rust:1.89-bookworm AS builder

# reqwest uses native-tls (OpenSSL); plotters/font-kit need fontconfig
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    libfontconfig1-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/aegis-rs
COPY . .

# Build the release binary
RUN cargo build --release

# Stage 2: Runtime
FROM debian:bookworm-slim

WORKDIR /app

# Runtime dependencies:
# docker.io        : docker CLI used to talk to the host docker socket
# systemd          : provides journalctl, only needed by the clean_logs remediation
#                    (it acts on the HOST journal: mount /var/log/journal and /run/log/journal)
# libfontconfig1   : charts (plotters/font-kit)
# libssl3, ca-certificates : HTTPS webhooks (reqwest native-tls)
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    docker.io \
    systemd \
    libfontconfig1 \
    libssl3 \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Copy the binary from builder
COPY --from=builder /usr/src/aegis-rs/target/release/aegis-rs .
# Example config only; the real config is NOT baked in (it may contain webhooks/secrets)
COPY --from=builder /usr/src/aegis-rs/config.example.toml /etc/aegis/config.example.toml

# Expose the API port (default api_port = 3000)
EXPOSE 3000

# Mount your config at runtime, e.g.:
#   docker run -v ./config.toml:/etc/aegis/config.toml:ro -v /var/run/docker.sock:/var/run/docker.sock ...
ENTRYPOINT ["./aegis-rs"]
CMD ["--config", "/etc/aegis/config.toml"]
