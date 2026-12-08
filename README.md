# rust-graphql-template

A Rust port of `nestjs-graphql-template`: the same GraphQL schema, REST routes,
Socket.IO events and database, so a frontend can switch between the two backends
without changes. `tests/contract.rs` fails if the two GraphQL schemas drift apart.

Built with axum, async-graphql, sqlx (PostgreSQL), Redis, socketioxide and lettre.

## Starting a new project

```sh
git clone https://github.com/JayrousJr/rust-graphql-template.git my-shop
cd my-shop
./scripts/init.sh my-shop             # add -y to skip the question
```

`init.sh` renames the crate, binaries and database to `my-shop`, writes `.env`
with new JWT secrets and free ports, and sets `COMPOSE_PROJECT_NAME` so the
project gets its own containers and volumes. It then replaces the template's git
history with a single commit, after asking. Running it a second time does nothing.

## Running it

```sh
docker compose up -d                  # PostgreSQL and Redis
cargo run --bin seed                  # permissions, USER/ADMIN roles, demo accounts
cargo run                             # http://localhost:<PORT>/api
```

Without `init.sh`, copy `.env.example` to `.env` and set the two JWT secrets first.

Migrations run at startup. Outside production the seeder creates
`admin@example.com` and `user@example.com`, both with password `Password123!`.

| Path | What |
| --- | --- |
| `POST /api/graphql` | GraphQL; `GET` opens Apollo Sandbox (not in production) or a `graphql-transport-ws` subscription |
| `/api/auth/*` | register, login, refresh, logout, logout-all, verify-email, resend-verification, forgot/reset/change-password, sessions, Google sign-in |
| `/api/files/*` | `upload`, `upload-many`, `download/*path` |
| `/api/sitemap.xml`, `/api/robots.txt` | crawler files |
| `/api/health` | database check (503 when it is down) |
| `/api/app/version` | client update check, same as the `appVersionStatus` query |
| `/socket.io/` namespace `/ws` | real-time notifications; authenticate with `auth: { token }` |

## Tests

```sh
set -a && . ./.env && set +a
cargo test
```

Every module has integration tests that run against a fresh database per test
(`#[sqlx::test]`). The Redis queue tests need the Redis from `docker compose`.

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, clippy with warnings
as errors and the tests against Postgres and Redis, then builds the Docker image.

## Docker

```sh
docker build -t rust-graphql-template .
docker run --env-file .env -p 3005:3005 rust-graphql-template
docker run --env-file .env rust-graphql-template seed
```

The image is a release build on Debian slim, about 200 MB, running as a
non-root user with `NODE_ENV=production`. For the API with its own Postgres and
Redis, set `POSTGRES_PASSWORD` and `REDIS_PASSWORD` in `.env`, then:

```sh
docker compose -f docker-compose.prod.yml up -d --build
docker compose -f docker-compose.prod.yml run --rm api seed
```

Uploads live in the `uploads` volume.

## Errors

Every error says what went wrong and how to fix it, in the caller's language
(`x-lang`, then `Accept-Language`; for a signed-in user their preferred locale wins):

```json
{
  "message": "You need the 'users.read' permission to do this.",
  "extensions": {
    "code": "FORBIDDEN",
    "status": 403,
    "messageKey": "errors.missing_permission",
    "details": { "requiredPermission": "users.read" },
    "requestId": "01a2…"
  }
}
```

Invalid input lists every bad field at once under `errors`, each with
`field`, `messages` and `messageKeys`. Outside production, `debug.causes`
carries the underlying failure. REST errors carry the same fields beside
NestJS's `statusCode`, `message` and `error`.

## Errors, logs and rate limits

The same settings as the NestJS template, from the same `.env`:

- **Sentry** (`SENTRY_DSN`): every `error` log line, 5xx and panic is
  reported, tagged with `request_id` and the user's uniqueId; 4xx too
  with `SENTRY_REPORT_CLIENT_ERRORS=true`. Each request is traced, continuing
  the caller's trace from `sentry-trace` headers. Request bodies, cookies,
  query strings and all headers but a short allowlist are never sent.
- **Logs** are JSON lines on stdout (pretty in development) with
  `requestId` and `userId`, plus one access line per request. `LOG_FILE`
  adds daily files.
- **Rate limits**: `strict` on login, register, the password and
  email-verification flows and refresh, per IP and per account; `list` on
  listing queries, per user or IP. REST and GraphQL count the same action
  together. Counters live in Redis; if Redis fails, requests go through and
  the failure is logged.

## Client update check

Clients call `appVersionStatus(platform, version)` or
`GET /api/app/version?platform=android&version=2.1.0` on launch. `hardUpdate` is
true below `APP_<PLATFORM>_MIN_VERSION` (block until updated) and `softUpdate`
below `APP_<PLATFORM>_LATEST_VERSION` (offer the update). Versions compare
numerically, so `2.10` is newer than `2.9`. A platform with nothing set asks nothing.

## Layout

| Module | Contents |
| --- | --- |
| `app` | state, router, security headers, CSRF guard |
| `rate_limit` | `strict` and `list` tiers, Redis counters |
| `observability` | Sentry setup and scrubbing, JSON log lines |
| `request` | request ids, request context, access log |
| `graphql` | schema, request context, error rendering, DataLoaders |
| `auth` | tokens, sessions, login lockout, password flows, Google, REST routes |
| `users`, `roles`, `permissions` | accounts and access control (60s permission cache) |
| `storage` | local or S3 files, upload allowlist |
| `mail` | Redis queue with retries, worker, SMTP/Resend transports, templates |
| `notifications`, `events` | stored notifications, Socket.IO rooms, GraphQL subscription |
| `newsletter`, `campaigns` | subscriptions, campaign fan-out and scheduling |
| `content`, `seo`, `visitors` | posts, redirects, sitemap, page views and daily stats |
| `jobs`, `retention` | the scheduled tasks (UTC) and data purges |
| `app_version` | client update check |

## Fixes found while porting

Porting turned up these bugs in the NestJS code. Both templates now have the
fixes (NestJS branch `fix/rust-parity`):

- Real-time notifications reach the user. NestJS put sockets in a room keyed by
  the token's `sub` (the uniqueId) but emitted to the internal numeric id.
- Socket payloads and the REST `verify-email` response no longer include internal ids.
- Soft-deleted posts and redirects are hidden everywhere.
- `trackPageView` records the signed-in user.
- Names in email templates are HTML-escaped.
- REST validation errors name each bad field instead of "Bad Request".
- Validation messages with a limit (minimum length and the like) show the number.
- Setting an avatar to the file it already is no longer deletes that file.
- A slug held by a deleted post counts as taken, instead of failing on the unique index.
- Renaming a post repoints older redirects at the new URL, so redirects never chain.
- Sending claims the campaign atomically, so concurrent sends never deliver it twice,
  and a fast delivery's SENT status is never reset to QUEUED.
- Campaign status errors are translated and say which statuses are allowed.
- Redirect status codes must be 301, 302, 307 or 308, and a path cannot redirect to itself.
- Retention also purges soft-deleted posts, redirects and notifications.

## Where it differs from the NestJS template

- No Swagger UI.
- The CSRF guard refuses cookie-only, state-changing REST calls outside
  `/auth/*` and GraphQL, instead of issuing double-submit tokens.
  Every such route already needs a bearer token.
- `onNotification` broadcasts whatever is published through `Events::publish`.
  As in NestJS, nothing publishes to it by default.
