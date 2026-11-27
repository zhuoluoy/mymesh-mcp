# syntax=docker/dockerfile:1

# ==============================================================================
# Stage 1: Build binary
# ==============================================================================
FROM rust:1-bookworm AS builder

WORKDIR /usr/src/app

# Pre-build dependencies for fast incremental Docker builds.
# Generate `pub use <crate> as _;` stubs from `[dependencies]` so Cargo 1.100+
# (`cargo::unused_dependencies`) does not warn on the placeholder target.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && awk '{ sub(/\r$/, ""); } \
        depth == 0 && /^\[/ { in_deps = ($0 ~ /^\[dependencies\][ \t]*(#.*)?$/); next; } \
        in_deps { \
            if (depth == 0 && $0 ~ /^[A-Za-z0-9_-]+[ \t]*=/) { \
                name = $0; sub(/[ \t]*=.*/, "", name); gsub(/-/, "_", name); \
                print "pub use " name " as _;"; \
            } \
            depth += gsub(/[{]/, "{") - gsub(/[}]/, "}") + gsub(/\[/, "[") - gsub(/\]/, "]"); \
        }' Cargo.toml > src/lib.rs \
    && echo "use mymesh_mcp as _; fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/.fingerprint/mymesh-mcp-* target/release/deps/*mymesh_mcp* target/release/deps/*mymesh-mcp* target/release/mymesh-mcp

# Copy actual application source and compile
COPY src ./src
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked --bin mymesh-mcp \
    && strip target/release/mymesh-mcp

# ==============================================================================
# Stage 2: Minimal distroless runtime for Google Cloud Run
# ==============================================================================
FROM gcr.io/distroless/cc-debian12:nonroot

WORKDIR /app

COPY --from=builder /usr/src/app/target/release/mymesh-mcp /app/mymesh-mcp

ENV HOST=0.0.0.0
ENV PORT=8080
ENV DEFAULT_TIMEZONE=Asia/Shanghai
ENV RUST_LOG=info,rmcp=info

EXPOSE 8080

USER nonroot:nonroot

ENTRYPOINT ["/app/mymesh-mcp"]
