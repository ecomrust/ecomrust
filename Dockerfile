FROM rust:1.100.1-bookworm AS builder
WORKDIR /app
RUN rustup target add wasm32-unknown-unknown
COPY . .
RUN cargo build --release --locked -p kernel-api -p ecomrust-cli \
 && cargo build --release --locked -p gst-india --target wasm32-unknown-unknown

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin ecomrust \
 && mkdir -p /var/lib/ecomrust/media /usr/local/share/ecomrust/plugins \
 && chown -R ecomrust:ecomrust /var/lib/ecomrust

COPY --from=builder /app/target/release/kernel-api /usr/local/bin/kernel-api
COPY --from=builder /app/target/release/ecomrust /usr/local/bin/ecomrust
COPY --from=builder /app/target/wasm32-unknown-unknown/release/gst_india.wasm /usr/local/share/ecomrust/plugins/gst_india.wasm

USER ecomrust
ENV KERNEL_API_BIND=0.0.0.0:8080
ENV ECOMRUST_MEDIA_DIR=/var/lib/ecomrust/media
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/kernel-api"]
