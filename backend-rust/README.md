# lightning-bot-api (Rust)

Two things live here:

1. **The shared date hunter** (`src/hunter/`), used in production alongside the
   Node backend. Node keeps the browsers, sign-in and admin API; every
   signed-in user's session is registered here, and one scan loop looks for
   dates for all of them and books each matching user with their own
   credentials. See "Shared hunter (Rust)" in `../docs/backend/api-flow.md`.
2. A scaffold of the Node admin API routes for benchmarking (`src/routes/`).
   Apart from `/api/health` these still return `501 Not Implemented`.

## Shared hunter

| Module | Ported from |
|---|---|
| `hunter/client.rs` | `visaApi/visaApiClient.js` (per-user token, cookies, proxy) |
| `hunter/dates.rs` | `visaApi/dateSelector.js` and the date ordering in `main/api-worker.js` |
| `hunter/slots.rs` | `slotSelector.js`, `payloadBuilder.js`, `bookingVerifier.js` |
| `hunter/scheduler.rs` | `visaApi/scanScheduler.js` |
| `hunter/mod.rs` | the scan loop, fan-out booking and slot allocator |
| `hunter/routes.rs` | internal API for the Node backend |

Internal API (all requests need `X-Hunter-Secret: $HUNTER_SHARED_SECRET`):

| Method | Path | Purpose |
|---|---|---|
| PUT | /internal/hunt/sessions/:id | Register or refresh a signed-in user's session |
| DELETE | /internal/hunt/sessions/:id | Remove a user (stopped, or hourly window ended) |
| GET | /internal/hunt/status | Users, their state, last scan and dates found |

Events and booking requests are POSTed to `HUNTER_CALLBACK_URL`.

```bash
cargo test            # unit tests + mock-portal integration tests (tests/hunter.rs)
cp .env.example .env  # set HUNTER_SHARED_SECRET and HUNTER_CALLBACK_URL
```

Start the hunter and the Node backend together:

```bash
cd backend
pnpm start:all
```

(Windows: double-click `start-app.cmd`.)

`start:all` starts the prebuilt `bin/lightning-bot-api.exe` (falling back to
`cargo run --release` when there is no binary and Rust is installed), waits
for `/api/health`, then starts the Node backend. Output is prefixed
`[rust]` / `[node]` and Ctrl+C stops both. If the hunter cannot start, Node
runs on its own. `HUNTER_FROM_SOURCE=1` forces `cargo run`.

### Shipping the hunter to clients

Clients do not need Rust. After changing anything in `src/`, rebuild the
binary on a machine with Rust and commit it:

```bash
cd backend
pnpm build:hunter   # cargo build --release, copies to backend-rust/bin/
git add ../backend-rust/bin/lightning-bot-api.exe
```

Clients get it with `pull-main.cmd`. On Windows the C runtime is linked
statically (`.cargo/config.toml`), so the exe needs no VC++ redistributable.
Building needs Rust and the Microsoft C++ Build Tools ("Desktop development
with C++"); running the exe needs neither.
The Node backend needs `VISA_SHARED_HUNTER=1` and the same
`HUNTER_SHARED_SECRET` (and `HUNTER_URL` if the hunter is not on
`http://127.0.0.1:3101`).

## Stack

| Concern | Crate |
|---|---|
| HTTP framework | [Axum 0.7](https://docs.rs/axum) |
| Async runtime | Tokio |
| Serialization | Serde / serde_json |
| Auth / JWT | jsonwebtoken |
| Password hashing | bcrypt |
| HTTP client | reqwest |
| Logging | tracing + tracing-subscriber |

## Admin API scaffold routes (mirroring the Node backend)

| Method | Path | Status |
|---|---|---|
| GET | /api/health | ✅ done |
| POST | /api/auth/login | 🔧 scaffold |
| POST | /api/auth/logout | 🔧 scaffold |
| POST | /api/auth/refresh | 🔧 scaffold |
| GET/POST | /api/users | 🔧 scaffold |
| GET/PUT/DELETE | /api/users/:id | 🔧 scaffold |
| GET/POST | /api/administrators | 🔧 scaffold |
| GET/PUT/DELETE | /api/administrators/:id | 🔧 scaffold |
| GET | /api/analytics | 🔧 scaffold |
| GET | /api/analytics/summary | 🔧 scaffold |
| GET/POST | /api/notifications | 🔧 scaffold |
| GET/POST/DELETE | /api/queue | 🔧 scaffold |
| GET/POST/DELETE | /api/sessions | 🔧 scaffold |

## Running

```bash
cp .env.example .env
cargo run
# or for release (benchmark mode):
cargo run --release
```

## Benchmarking

Run both servers on different ports and use `wrk` or `hyperfine`:

```bash
# Node backend (port 3001)
cd ../backend && PORT=3001 node src/server.js

# Rust backend (port 3101)
cd ../backend-rust && cargo run --release

# Benchmark
wrk -t4 -c100 -d10s http://localhost:3001/api/health
wrk -t4 -c100 -d10s http://localhost:3101/api/health
```
