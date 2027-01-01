FROM rust:1.99.1-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
RUN cargo build --locked --release -p k6-rs --bin k6-rs

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
LABEL org.opencontainers.image.source="https://github.com/huskercane/k6-rs" \
      org.opencontainers.image.description="Rust load testing with partial k6 JavaScript compatibility" \
      org.opencontainers.image.licenses="AGPL-3.0-only"
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/target/release/k6-rs /usr/local/bin/k6-rs
WORKDIR /scripts
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/k6-rs"]
CMD ["--help"]
