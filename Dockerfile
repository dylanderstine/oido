FROM node:24-bookworm-slim AS web
WORKDIR /build/web
COPY web/package*.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

FROM rust:1.100-bookworm AS backend
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ ./src/
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home oido \
    && mkdir -p /app/data && chown oido /app/data
WORKDIR /app
COPY --from=backend /build/target/release/oido /usr/local/bin/oido
COPY --from=web /build/web/dist /app/web/dist
USER oido
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/oido"]
