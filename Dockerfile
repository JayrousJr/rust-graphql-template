# Production image: a release build on Debian slim, run as a non-root user.
#
#   docker build -t rust-graphql-template .
#   docker run --env-file .env -p 3005:3005 rust-graphql-template
#
# Migrations are compiled in and run when the server starts. Seed with:
#   docker run --env-file .env rust-graphql-template seed

FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked --bins \
    && mkdir /out \
    && cp target/release/rust-graphql-template target/release/seed /out/

FROM debian:bookworm-slim AS runner
RUN apt-get update -y \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home-dir /app app
WORKDIR /app
COPY --from=build /out/rust-graphql-template /usr/local/bin/server
COPY --from=build /out/seed /usr/local/bin/seed
COPY locales ./locales
RUN mkdir uploads && chown app:app uploads
USER app

ENV NODE_ENV=production
EXPOSE 3005
CMD ["server"]
