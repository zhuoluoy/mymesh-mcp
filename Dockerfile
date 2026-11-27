# syntax=docker/dockerfile:1

# ==============================================================================
# Stage 1: Build binary
# ==============================================================================
FROM rust:1-bookworm AS builder

WORKDIR /usr/src/app

# Pre-build dependencies for fast incremental Docker builds
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo "pub fn placeholder() {}" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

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
