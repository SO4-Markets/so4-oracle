# Build stage
# Must match [workspace.package] rust-version in Cargo.toml — that field is the
# single source of truth for the MSRV and is verified by CI (#1283).
# Pinned to digest for reproducibility and supply-chain security (#1218).
FROM rust:1.95-slim@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS builder

WORKDIR /app

# ── Dependency caching layer (#1260) ─────────────────────────────────────────
# Copy only the manifest files and a stub source tree first.  Docker caches
# this layer and the `cargo build` below as long as Cargo.toml / Cargo.lock
# don't change, so subsequent builds skip the full dependency compile even when
# application source files are edited.
COPY Cargo.toml Cargo.lock ./
COPY shared/config/Cargo.toml ./shared/config/Cargo.toml
COPY oracle/Cargo.toml ./oracle/Cargo.toml
# config/tokens.json is embedded at compile time; provide a minimal stub so
# include_str! resolves during the dependency-cache build.
COPY config ./config
# oracle/Cargo.toml declares an explicit [lib] target (src/lib.rs), and Cargo
# validates every declared target before building any, so the stub needs a
# lib.rs as well as main.rs (#1426).
RUN mkdir -p shared/config/src oracle/src \
    && echo 'pub fn placeholder() {}' > shared/config/src/lib.rs \
    && echo '' > oracle/src/lib.rs \
    && echo 'fn main() {}' > oracle/src/main.rs \
    && cargo build --release --locked --bin oracle \
    && rm -rf oracle/src shared/config/src
# ─────────────────────────────────────────────────────────────────────────────

# Copy workspace files
COPY shared/config ./shared/config
COPY oracle ./oracle

# Build the binary (deps already compiled above; only changed crates recompile)
RUN cargo build --release --locked --bin oracle

# Runtime stage
# Pinned to digest for reproducibility and supply-chain security (#1218).
FROM debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587

WORKDIR /app

# Install runtime dependencies. Only the trust store rustls needs: the
# HEALTHCHECK below uses the binary itself (`/app/oracle --health-check`),
# so neither curl nor wget is installed in the runtime image (#1431, #1531).
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && ! command -v curl >/dev/null \
    && ! command -v wget >/dev/null

# Copy the binary from builder as read/exec-only owned by root
COPY --from=builder /app/target/release/oracle /app/oracle
RUN chmod 555 /app/oracle

# No configuration files are copied into the runtime stage: the binary embeds
# config/tokens.json at compile time via include_str! (see
# oracle/src/config.rs) and PRICE_FEED_CONFIG, when set, is an inline JSON
# value rather than a path. There is no file for the process to read (#769, #896).

# Create non-root user
RUN useradd -r -s /bin/false oracle
USER oracle

# Expose port
EXPOSE 8080

# Health check — probes /health, which is a pure in-memory liveness check and
# always responds in well under 1s (#1283). The 20s --timeout is therefore
# generous; a hung process will be caught long before it expires.
# `oracle --health-check` GETs /health on loopback at BIND_ADDR's port and
# exits 0/1 (#1431).
HEALTHCHECK --interval=30s --timeout=20s --start-period=10s --retries=3 \
    CMD ["/app/oracle", "--health-check"]

# Run the binary
CMD ["/app/oracle"]