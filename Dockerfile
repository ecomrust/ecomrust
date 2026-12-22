FROM rust:1-bookworm AS builder
WORKDIR /app
COPY . .
RUN cargo build --release -p kernel-api

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/kernel-api /usr/local/bin/kernel-api
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/kernel-api"]
