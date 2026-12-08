# rust-graphql-template

A backend template in Rust: a GraphQL API with REST routes for auth and files,
real-time notifications over Socket.IO, users with roles and permissions, mail,
newsletters and campaigns, posts with SEO redirects and a sitemap, and visitor
stats. Clone it, run one script, and it is your project.

Built with axum, async-graphql, sqlx (PostgreSQL), Redis, socketioxide and lettre.

You need Rust 1.85 or newer (the crate uses edition 2024) and Docker for the
local Postgres and Redis.

## Starting a new project

```sh
git clone https://github.com/JayrousJr/rust-graphql-template.git my-shop
cd my-shop
./scripts/init.sh my-shop             # add -y to skip the question
```

The name may hold lowercase letters, digits and dashes, and must start with a
letter. `init.sh` then:

- renames the crate, binaries, Docker image and database (`my-shop`, `my_shop`, `my_shop_db`);
- writes `.env` from `.env.example` with two new JWT secrets and the first free
  ports from 3005 (API), 5432 (Postgres) and 6379 (Redis);
- sets `COMPOSE_PROJECT_NAME=my-shop`, so the project gets its own containers and
  volumes and never reads another checkout's data;
- asks, then deletes the template's git history and remote and starts a new
  repository on `main` with one commit. Add your own remote afterwards.

It leaves an existing `.env` alone and refuses to run a second time. Ports are
checked when the script runs, so a project whose containers are stopped can
later claim the same port; if that happens, change it in `.env`.

## Running it

```sh
docker compose up -d                  # PostgreSQL and Redis
cargo run --bin seed                  # permissions, USER/ADMIN roles, demo accounts
cargo run                             # the API, at http://localhost:<PORT>/api
```

If you skipped `init.sh`, first copy `.env.example` to `.env` and put a random
value of 32 characters or more in `JWT_ACCESS_SECRET` and `JWT_REFRESH_SECRET`
(`openssl rand -base64 64` works).

Migrations run when the API or the seeder starts. Outside production the seeder
also creates `admin@example.com` and `user@example.com`, both with the password
`Password123!`. Running the seeder again is safe.

`GET /api` answers with a short text, which is a quick way to see the server is up.
`GET /api/health` also checks the database.

## Trying the API

### GraphQL

Open `http://localhost:<PORT>/api/graphql` in a browser. Outside production it
serves Apollo Sandbox, where you can browse the schema and run queries. Sandbox
loads from Apollo's CDN, so it needs an internet connection. In production the
page returns 404.

Logging in happens over REST (see below). Take the `accessToken` it returns and
add it to the Sandbox headers as `Authorization: Bearer <token>`. Subscriptions
use the same path over WebSocket (`graphql-transport-ws`).

### REST

Open `http://localhost:<PORT>/api/docs` for Swagger UI. It lists every REST
route with its request body, responses and errors, and lets you call them:

1. Run `POST /auth/login` with `{"email":"admin@example.com","password":"Password123!"}`.
2. Copy the `accessToken` from the response.
3. Press **Authorize**, paste the token and confirm. Routes with a lock icon now
   send it.

The refresh token is set as a cookie, so `POST /auth/refresh` works from Swagger
too. The raw OpenAPI 3.1 document is at `/api/docs/openapi.json`; Postman,
Bruno and Insomnia can import it.

Swagger UI is on outside production. Set `SWAGGER_ENABLED=true` to turn it on in
production, or `false` to turn it off everywhere. Its files are built into the
binary, so it works offline.

The same calls with curl. Request and response bodies are camelCase JSON, and
unknown fields in a body are rejected.

```sh
API=http://localhost:3005/api

# log in; the refresh token comes back as an HttpOnly cookie, saved to cookies.txt
curl -s -c cookies.txt -X POST $API/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"email":"admin@example.com","password":"Password123!"}'
# {"accessToken":"eyJ..."}

TOKEN=eyJ...

# routes behind a login take the access token
curl -s $API/auth/sessions -H "Authorization: Bearer $TOKEN"

# a new access token from the refresh cookie
curl -s -b cookies.txt -c cookies.txt -X POST $API/auth/refresh

# upload one file (field "file") or up to 10 (field "files"), 10 MB each,
# with an optional "folder" field
curl -s -X POST $API/files/upload -H "Authorization: Bearer $TOKEN" -F file=@photo.jpg
```

Uploads accept JPEG, PNG, GIF, WebP, PDF, CSV, DOCX and XLSX. Anything else gets
400 with the allowed list in `details`.

Outside `/auth/*` and GraphQL, a request that changes something needs the bearer
token; a cookie alone gets 403.

### Real-time notifications

Connect a Socket.IO client to the `/ws` namespace and pass the access token:

```js
io("http://localhost:3005/ws", { auth: { token: accessToken } })
```

Each user joins their own room and receives their notifications as they are created.

The GraphQL subscription `onNotification` sends whatever goes through
`Events::publish`. Nothing in the template publishes to it yet; call it where
your own features need live updates.

## Endpoints

| Path | What |
| --- | --- |
| `POST /api/graphql` | GraphQL. `GET` opens Apollo Sandbox (not in production) or a `graphql-transport-ws` subscription |
| `GET /api/docs` | Swagger UI for the REST routes, `/api/docs/openapi.json` for the document |
| `POST /api/auth/register`, `login`, `refresh`, `logout`, `logout-all` | accounts and tokens |
| `POST /api/auth/verify-email`, `resend-verification` | email verification |
| `POST /api/auth/forgot-password`, `reset-password`, `change-password` | passwords |
| `GET /api/auth/sessions`, `DELETE /api/auth/sessions/{uniqueId}` | a user's signed-in devices |
| `GET /api/auth/google`, `google/callback` | Google sign-in, when configured |
| `POST /api/files/upload`, `upload-many`, `GET /api/files/download/{path}` | files |
| `GET /api/sitemap.xml`, `/api/robots.txt` | crawler files |
| `GET /api/health` | database check, 503 when it is down |
| `GET /api/app/version` | client update check, same as the `appVersionStatus` query |
| `/socket.io/`, namespace `/ws` | real-time notifications |

## Configuration

Everything comes from `.env`; `.env.example` lists every variable with a comment.
The ones you are most likely to touch:

| Variable | Meaning |
| --- | --- |
| `PORT`, `API_PREFIX` | where the API listens (default 3005, prefix `api`) |
| `DATABASE_URL` | Postgres connection |
| `POSTGRES_PORT`, `REDIS_PORT` | host ports for `docker compose`; `REDIS_PORT` is also where the API connects |
| `JWT_ACCESS_SECRET`, `JWT_REFRESH_SECRET` | 32 characters or more |
| `CORS_ORIGINS`, `FRONTEND_URL` | the frontend's address |
| `MAIL_MAILER`, `SMTP_*`, `RESEND_API_KEY` | mail; with none set, emails are logged and skipped |
| `STORAGE_DRIVER`, `AWS_*` | `local` (the `uploads` folder) or `s3` |
| `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` | Google sign-in, off unless both are set |
| `NODE_ENV` | `production` turns off Sandbox, Swagger, demo accounts and debug details in errors |
| `SWAGGER_ENABLED` | `true` or `false` to override the default for Swagger UI |

## Database and migrations

The schema lives in `migrations/`, one SQL file per change, and is applied in
order when the API or seeder starts.

Never edit a migration that has already run anywhere. sqlx stores a checksum of
each applied file and refuses to start if the file changes later (even a
comment), with `VersionMismatch(<version>)`. Make a new file instead, named with
a later timestamp: `migrations/20261210120000_add_orders.sql`.

To throw away the local data and start over:

```sh
docker compose down -v                # deletes the Postgres and Redis volumes
docker compose up -d
cargo run --bin seed
```

## Tests

```sh
set -a && . ./.env && set +a          # sqlx tests read DATABASE_URL from the environment
cargo test
```

Every module has integration tests, and each test gets a fresh database
(`#[sqlx::test]`). Postgres and Redis from `docker compose` must be running.

`tests/contract.rs` compares the GraphQL schema with `contract/schema.graphql`
and fails on any difference in types, fields or arguments, so the API can't
change by accident. When you change it on purpose, update `schema.graphql` in
the same commit. If your project has no other backend or client that depends on
the exact schema, you can delete the test and the `contract/` folder.

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, clippy with warnings as
errors and the tests against Postgres and Redis, then builds the Docker image.
Run the same checks before pushing:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

## Docker

```sh
docker build -t rust-graphql-template .
docker run --env-file .env -p 3005:3005 rust-graphql-template
docker run --env-file .env rust-graphql-template seed
```

The image is a release build on Debian slim, about 200 MB. It runs as a non-root
user with `NODE_ENV=production`. To run the API with its own Postgres and Redis,
set `POSTGRES_PASSWORD` and `REDIS_PASSWORD` in `.env`, then:

```sh
docker compose -f docker-compose.prod.yml up -d --build
docker compose -f docker-compose.prod.yml run --rm api seed
```

Uploads live in the `uploads` volume.

## Errors

Every error says what went wrong and how to fix it, in the caller's language:
`x-lang` first, then `Accept-Language`. A signed-in user's preferred locale
beats both.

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

Invalid input lists every bad field at once under `errors`, each with `field`,
`messages` and `messageKeys`. Outside production, `debug.causes` carries the
underlying failure.

REST errors carry the same fields at the top level, plus `statusCode` and
`error` (the HTTP reason):

```json
{
  "statusCode": 400,
  "message": "Unsupported file type",
  "error": "Bad Request",
  "code": "BAD_USER_INPUT",
  "messageKey": "errors.unsupported_file_type",
  "details": { "mimeType": "text/plain", "allowed": ["image/jpeg", "…"] },
  "requestId": "01a2…"
}
```

## Logs, Sentry and rate limits

Logs are JSON lines on stdout (readable text in development), each with
`requestId` and `userId`. Every request also gets one access line, and its level
follows the status: 5xx is ERROR, 4xx is WARN, the rest is INFO. `LOG_LEVEL` sets
the level, `RUST_LOG` overrides it with a tracing filter
(`rust_graphql_template=debug,sqlx=warn`), and `LOG_FILE` adds daily files.

Sentry is on when `SENTRY_DSN` is set. It receives every ERROR log line, every
5xx and every panic, tagged with the request id and the user's uniqueId, and 4xx
too with `SENTRY_REPORT_CLIENT_ERRORS=true`. Each request is traced and continues
the caller's trace from the `sentry-trace` header. Request bodies, cookies, query
strings and all headers outside a short allowlist are never sent.

Rate limits come in three tiers. `strict` covers login, register and the
password and email-verification flows: 5 per 10 minutes, counted per IP and per
account. `refresh` covers `POST /auth/refresh`: 60 per 10 minutes per IP, looser
because clients call it on every page load and a refresh token can't be guessed.
`list` covers listing queries: 60 a minute, per user or per IP when signed out.
Each tier has `RATE_LIMIT_<TIER>_LIMIT` and `RATE_LIMIT_<TIER>_WINDOW_SECONDS` in
`.env`. REST and GraphQL count the same action together. Counters live in Redis; if Redis fails, requests go
through and the failure is logged. Other endpoints have no limit.

## Client update check

Clients call `appVersionStatus(platform, version)` or
`GET /api/app/version?platform=android&version=2.1.0` on launch. `hardUpdate` is
true below `APP_<PLATFORM>_MIN_VERSION` (block the app until it updates) and
`softUpdate` below `APP_<PLATFORM>_LATEST_VERSION` (offer the update). Versions
compare numerically, so `2.10` is newer than `2.9`. A platform with nothing set
never asks for an update.

## Troubleshooting

`Error: VersionMismatch(20261204000000)` on start or seed: a migration file
changed after it ran against this database. Undo the change and add a new
migration instead. If the local data doesn't matter, reset it with
`docker compose down -v`.

`cargo run` prints nothing and the API doesn't answer: Postgres or Redis is not
running. sqlx keeps retrying for 30 seconds before it gives up, so there is no
error at first. Check `docker compose ps` and start them with `docker compose up -d`.
This happens after a reboot, or when the volumes were removed.

`cargo run` says it could not determine which binary to run: your checkout is
older than the `default-run` line in `Cargo.toml`. Use `cargo run --bin
rust-graphql-template`, or pull.

Address already in use: another program has the port. Change `PORT`,
`POSTGRES_PORT` or `REDIS_PORT` in `.env`, and keep `DATABASE_URL` in step with
`POSTGRES_PORT`.

`429 Too many requests` while developing: you used up a limit, usually `strict` by
logging in over and over. It clears after `retryAfterSeconds`. To clear it now:
`docker compose exec redis sh -c "redis-cli --scan --pattern 'ratelimit:*' | xargs -r redis-cli del"`.
To stop hitting it locally, raise `RATE_LIMIT_STRICT_LIMIT` in your `.env` or set
`RATE_LIMIT_ENABLED=false`; keep the defaults in production.

`Unknown field "id"` from GraphQL: no type exposes the internal numeric id. Ask
for `uniqueId` instead, and for links between records use the `…UniqueId`
fields, such as `userUniqueId`.

`GET /favicon.ico 404` at WARN after opening the API in a browser: the browser
asks every site for a tab icon and this API has none. It is harmless.

The Sandbox page is blank: it loads from Apollo's CDN, so check the internet
connection, and check that `NODE_ENV` is not `production`.

## Layout

| Module | Contents |
| --- | --- |
| `app` | state, router, security headers, CSRF guard |
| `rate_limit` | `strict` and `list` tiers, Redis counters |
| `observability` | Sentry setup and scrubbing, JSON log lines |
| `request` | request ids, request context, access log |
| `graphql` | schema, request context, error rendering, DataLoaders, Apollo Sandbox |
| `openapi` | the OpenAPI document and Swagger UI |
| `auth` | tokens, sessions, login lockout, password flows, Google, REST routes |
| `users`, `roles`, `permissions` | accounts and access control (60s permission cache) |
| `storage` | local or S3 files, upload allowlist |
| `mail` | Redis queue with retries, worker, SMTP/Resend transports, templates |
| `notifications`, `events` | stored notifications, Socket.IO rooms, GraphQL subscription |
| `newsletter`, `campaigns` | subscriptions, campaign fan-out and scheduling |
| `content`, `seo`, `visitors` | posts, redirects, sitemap, page views and daily stats |
| `jobs`, `retention` | the scheduled tasks (UTC) and data purges |
| `app_version` | client update check |

`src/bin/seed.rs` is the seeder, `scripts/init.sh` the project setup, and `contract/schema.graphql` the schema the
contract test checks against.
