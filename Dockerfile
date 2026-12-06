# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p poster-engine && cp target/release/poster-engine /poster-engine

FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates fonts-liberation2 fonts-dejavu-core \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home /data poster \
 && mkdir -p /data /config && chown poster /data
COPY --from=build /poster-engine /usr/local/bin/poster-engine
USER poster
WORKDIR /data
ENV POSTER_CONFIG=/config/poster-engine.toml LOG_FORMAT=json RUST_LOG="info,sqlx=warn,fontdb=error"
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8080 && printf 'GET /healthz HTTP/1.0\\r\\n\\r\\n' >&3 && grep -q ok <&3"]
ENTRYPOINT ["poster-engine"]
CMD ["serve", "--bind", "0.0.0.0:8080"]
