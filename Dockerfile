FROM rust:1-slim AS builder
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/* && rustup target add x86_64-unknown-linux-musl
WORKDIR /app
COPY Cargo.toml ./
COPY main.rs ./
RUN cargo build --release --target x86_64-unknown-linux-musl

FROM alpine:3.20
RUN apk add --no-cache ca-certificates
COPY --from=builder /app/target/x86_64-unknown-linux-musl/release/cl999-rust-vless /usr/local/bin/cl999-rust-vless
ENV PORT=3000 TUNNEL=0
EXPOSE 3000
CMD ["cl999-rust-vless"]
