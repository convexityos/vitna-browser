# Multi-stage pure-Rust release build for vitna-browser (zero Chromium, zero C/C++ build dependencies).
FROM rust:1.85-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY apps ./apps

RUN cargo build --release --bin vitna-browser && \
    ls -lh target/release/vitna-browser

FROM debian:bookworm-slim AS runtime
RUN useradd --create-home --uid 10001 vitna
COPY --from=builder /src/target/release/vitna-browser /usr/local/bin/vitna-browser
USER vitna
EXPOSE 9222
ENTRYPOINT ["/usr/local/bin/vitna-browser"]
CMD ["serve", "--bind", "0.0.0.0:9222", "--cdp"]
