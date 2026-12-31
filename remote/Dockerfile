# syntax=docker/dockerfile:1.7
FROM rust:1.95-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /source
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/source/target \
    cargo build --release --locked -p builder-gateway --bin buildog-gateway && \
    cp target/release/buildog-gateway /buildog-gateway

FROM alpine:3.22
RUN addgroup -S buildog && adduser -S -G buildog -h /data buildog
COPY --from=build /buildog-gateway /usr/local/bin/buildog-gateway
RUN mkdir -p /data && chown buildog:buildog /data
USER buildog
ENV BUILDOG_GATEWAY_LISTEN=0.0.0.0:8080
ENV BUILDOG_GATEWAY_DATA=/data
EXPOSE 8080
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=3s CMD wget -q -O /dev/null http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["buildog-gateway"]
