# Visa API endpoint and booking flow

## Runtime selection

`src/workerEntry.js` defaults to `VISA_EXECUTION_MODE=api` and loads
`main/api-worker.js`. `main/index.js` is the Playwright DOM fallback and
`main/visa-bot.js` is the Selenium fallback.

## US Visa endpoints used by API mode

| Phase               | Method | Endpoint                                                               | Purpose                                                                                                                                                 |
| ------------------- | ------ | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Identity            | GET    | `/visauserapi/portal/getuser`                                          | Validate the captured bearer session and obtain authenticated user/application fields.                                                                  |
| Context fallback    | GET    | `/visaworkflowprocessor/workflow/getUserHistoryApplicantPaymentStatus` | Used only when DevTools traffic plus `getuser` cannot resolve the application/appointment. It is non-critical, single-attempt, and capped at 3 seconds. |
| Appointment context | POST   | `/visaappointmentapi/appointments/search`                              | Capture or retrieve the complete `NEW`/`SCHEDULED` appointment record; also verify an ambiguous final mutation without replaying it.                    |
| First availability  | POST   | `/visaadministrationapi/v1/modifyslot/getFirstAvailableMonth`          | Return the first month containing availability.                                                                                                         |
| Date availability   | POST   | `/visaadministrationapi/v1/modifyslot/getSlotDates`                    | Return available dates inside the selected month/range.                                                                                                 |
| Time availability   | POST   | `/visaadministrationapi/v1/modifyslot/getSlotTime`                     | Return slot records for a selected date.                                                                                                                |
| Pending booking     | PUT    | `/visaappointmentapi/appointments/schedule/group`                      | Schedule a new/pending appointment.                                                                                                                     |
| Reschedule          | PUT    | `/visaappointmentapi/appointments/reschedule`                          | Replace an existing scheduled appointment.                                                                                                              |

The following endpoints are not called directly by the API worker because their
output is not required for the active booking path:

- `GET /visaadministrationapi/v1/postconfiguration/get/:postUserId`
- `GET /visaworkflowprocessor/workflow/getTransformData/:applicationId`

The network bridge first consumes browser-generated appointment-search
responses. If none exist, it briefly opens the Pending Appointment or My
Appointments surface and captures the platform's request. A direct read-only
search by `applicationId` is the final fallback.

## Request payloads

Availability context shared by the three `modifyslot` calls:

```json
{
  "postUserId": "483",
  "applicantId": "<captured>",
  "applicationId": "<captured>",
  "locationType": "POST",
  "visaClass": "<captured>",
  "visaType": "<captured>"
}
```

`getSlotDates` adds `fromDate` and `toDate`. `getSlotTime` adds `fromDate`,
`toDate`, and `slotDate`.

The final POST/PUT sends one appointment object:

```json
{
  "applicantId": "<captured>",
  "applicantUUID": "<captured-or-null>",
  "applicationId": "<captured>",
  "appointmentDt": "YYYY-MM-DDT00:00:00.000+00:00",
  "appointmentId": "<captured>",
  "appointmentLocationType": "POST",
  "appointmentStatus": "SCHEDULED",
  "appointmentTime": "10:00 AM",
  "postUserId": "483",
  "slotId": "<selected-slot>"
}
```

## Fast-path sequence

1. The user signs in and completes CAPTCHA in Playwright.
2. Request/response listeners have already captured authorization, refresh/CSRF
   headers, correlation key, cookies, and relevant response bodies.
3. Dashboard detection is polled every 100 ms.
4. `sessionStorage.authToken`, cookies, browser headers, and DevTools state are
   promoted into the backend-only API session.
5. `GET /visauserapi/portal/getuser` validates the session.
6. Context is resolved from captured traffic and `getuser`; history is tried
   once, then the relevant appointment surface is opened to capture the
   platform-generated appointment search. Direct search is the final fallback.
7. First month → dates → times are queried in order.
8. The earliest date allowed by administrator preferences and earliest usable
   time are selected.
9. Pending uses PUT `schedule/group`; reschedule uses PUT `appointments/reschedule`.
10. The worker emits `COMPLETED` only when the returned appointment matches the
    submitted applicant, application, appointment, date, time, slot, and
    `SCHEDULED` status.

## Failure policy

- Read-only availability calls retry up to three times with 0.5s and 1.5s
  backoff, then the outer hunt continues without closing Chrome.
- A 500 from optional history is ignored after one short attempt.
- Missing/incomplete context reports sanitized missing-field/source counts,
  retains Chrome, and retries acquisition after 30 seconds without repeatedly
  calling the same bootstrap APIs.
- Missing token capture or failed reauthentication retries the browser-to-API
  session bridge in the same Chrome session instead of reaching cleanup.
- The final POST/PUT is never automatically replayed after an ambiguous failure.
  One read-only appointment search verifies the outcome; otherwise the worker
  pauses for manual verification.
- 401 triggers reauthentication, 429 respects retry timing, and 403 remains a
  blocked/manual-review state.

## LightingBot APIs that start and monitor this flow

| Method | Endpoint                     | Purpose                                              |
| ------ | ---------------------------- | ---------------------------------------------------- |
| POST   | `/api/users`                 | Store encrypted applicant credentials/configuration. |
| PUT    | `/api/users/:id`             | Update a stopped applicant configuration.            |
| POST   | `/api/sessions/:id/start`    | Queue and fork the selected API worker.              |
| POST   | `/api/sessions/:id/stop`     | Stop the worker explicitly.                          |
| GET    | `/api/users/:id/logs?tail=N` | Read worker state/API retry logs.                    |
| GET    | `/api/queue`                 | Read queued and active worker state.                 |
| GET    | `/api/analytics`             | Read aggregate session state.                        |
| GET    | `/api/analytics/stream`      | Stream aggregate state over SSE.                     |

## Booking speed settings

The API worker scans on a start-to-start cadence and backs off only when the
platform pushes back. All values are environment variables with these defaults:

| Variable | Default | Purpose |
| --- | --- | --- |
| `VISA_FIRST_MONTH_POLL_MS` | 750 | Target time between scan starts |
| `VISA_SCAN_JITTER_MS` | 100 | Random jitter added to each scan |
| `VISA_SCAN_TIMEOUT_MS` | 4000 | Timeout for scan and lookup reads |
| `VISA_HEARTBEAT_MS` | 10000 | Interval of the `AVAILABILITY_SCAN_HEARTBEAT` status |
| `VISA_API_MAX_MONTHS` | 12 | Maximum months checked per scan |
| `VISA_DATE_LOOKUP_CONCURRENCY` | 3 | Months fetched with `getSlotDates` in parallel |
| `VISA_SLOT_LOOKUP_CONCURRENCY` | 2 | Dates fetched with `getSlotTime` in parallel |
| `VISA_CONFLICT_FALLBACK_LIMIT` | 2 | Different slots tried immediately after a 409 |
| `VISA_READ_TRANSPORT` | `auto` | `fetch`, `playwright`, or `auto` (fetch unless a proxy is set) |
| `VISA_TOKEN_REFRESH_LEAD_MS` | 120000 | Start background token refresh this long before expiry |
| `VISA_SLOW_CONNECTION_MS` | 1200 | Heartbeat flags a slow connection above this average latency |

Backoff: network errors and 5xx wait 1, 2, 4, 8, then 15 s. A 429 honors
`Retry-After`, otherwise 5, 10, 20, 40, then 60 s. Any 2xx clears both.
The final booking request is still sent once per slot and never replayed.
Set `VISA_PERF_TRACE=1` to log per-step timings, including
`availability_seen_to_booking_sent`.

## Shared hunter (Rust, `VISA_SHARED_HUNTER=1`)

Without the shared hunter, every signed-in user runs their own scan loop, so
three signed-in users means three scans every ~750 ms. With it, the Rust
service in `backend-rust/` runs **one** scan loop for everyone:

1. Each API worker still opens its own Chrome, signs in, captures the token and
   resolves the appointment context, exactly as before.
2. The worker then registers its session (token, cookies, proxy, context, date
   rules) with the hunter through the worker pool instead of scanning itself.
3. The hunter scans `getFirstAvailableMonth` + `getSlotDates`, taking turns on
   whose token makes the request. A user whose token gets a 401 is skipped
   and asked to sign in again; scanning continues with the others.
4. When dates appear, every registered user whose date window matches gets
   their own `getSlotTime` lookup with **their** token, claims a slot no other
   user is submitting, and is booked in parallel.
5. The final request goes back to that user's worker (`HUNTER_SUBMIT_VIA=worker`,
   default), which sends it from its signed-in browser page with the existing
   `submitAndVerify`. With `HUNTER_SUBMIT_VIA=direct` Rust submits it with the
   user's token. Either way the final request is sent once and never replayed;
   409 tries another unclaimed slot, and an unclear outcome pauses that user
   for manual verification.
6. The one-hour window and hourly sign-in are unchanged: the worker leaves the
   hunter when its window ends and registers again after the next sign-in.

If the hunter cannot be reached, the worker logs `SHARED_HUNTER_UNAVAILABLE`
and scans on its own until its next sign-in.

Start both services with one command:

```bash
cd backend
pnpm start:all
```

(Windows: double-click `start-app.cmd`.)

It starts the prebuilt Rust hunter (`backend-rust/bin/lightning-bot-api.exe`,
made by `pnpm build:hunter`; clients need no Rust), waits for its
`/api/health`, then starts Node. Without the binary it builds from source with
`cargo` if Rust is installed. Output is prefixed `[rust]` / `[node]`; Ctrl+C
stops both, and if either exits the other is stopped. If the hunter cannot
start, Node runs alone. See `backend-rust/README.md` for shipping the binary.

| Variable (Node) | Default | Purpose |
| --- | --- | --- |
| `VISA_SHARED_HUNTER` | off | `1` hands signed-in sessions to the shared hunter |
| `HUNTER_URL` | `http://127.0.0.1:3101` | Rust hunter address |
| `HUNTER_SHARED_SECRET` | none | Must match the Rust service; protects both directions |
| `HUNTER_WORKER_BOOKING_TIMEOUT_MS` | 110000 | How long the pool waits for a worker's booking outcome |

| Variable (Rust) | Default | Purpose |
| --- | --- | --- |
| `HOST` / `PORT` | `127.0.0.1` / `3101` | Bind address |
| `HUNTER_SHARED_SECRET` | none | Required; requests without it are refused |
| `HUNTER_CALLBACK_URL` | none | Node route, e.g. `http://127.0.0.1:3001/api/internal/hunter-events` |
| `HUNTER_SUBMIT_VIA` | `worker` | `worker` or `direct` |
| `HUNTER_DRY_RUN` | off | `1` finds dates and slots and builds payloads but never submits |
| `HUNTER_BOOKING_TIMEOUT_MS` | 120000 | Wait for a worker's booking reply before pausing for manual check |

The Rust hunter also honours `VISA_FIRST_MONTH_POLL_MS`, `VISA_SCAN_JITTER_MS`,
`VISA_SCAN_TIMEOUT_MS`, `VISA_HEARTBEAT_MS`, `VISA_API_MAX_MONTHS`,
`VISA_DATE_LOOKUP_CONCURRENCY`, `VISA_SLOT_LOOKUP_CONCURRENCY` and
`VISA_CONFLICT_FALLBACK_LIMIT` with the same meaning and defaults as above.

Hunter events seen in worker statuses: `HUNTING_SHARED`, `BOOKING_SUBMITTED`
(`SUBMITTING_BOOKING`), `SLOT_CONFLICT`, `DRY_RUN_BOOKING`,
`SHARED_BOOKING_FAILED`, `AVAILABILITY_SCAN_HEARTBEAT` (prefixed `shared`).

## Faster sign-in

The worker opens Chrome, fills in the applicant's email and password, and
clicks Sign In. If the portal shows a CAPTCHA, the worker waits for a person to
solve it before clicking; it never solves or bypasses one.

| Setting | Default | Effect |
| --- | --- | --- |
| `VISA_AUTO_SUBMIT_LOGIN` | on (`0` disables) | Clicks Sign In once after filling credentials (after the CAPTCHA, if one is shown) |
| `VISA_RESTORE_SESSION` | on (`0` disables) | Reuses a saved, still-valid portal session so a restart skips login |
| `VISA_DEBUG_HTTP` | off (`1` enables) | Logs the request and response body of failed platform calls (local debugging only) |

After a successful login, and after each background token refresh, the worker
saves the portal's sessionStorage and auth headers to `portal-session.json` in
the user's Chrome profile directory. The file is encrypted with
`VISA_SECRET_KEY`. On the next start the token is checked with a read-only
`getuser` call; if it has expired, is rejected, or the dashboard redirects to
login, the file is deleted and the normal login runs.
