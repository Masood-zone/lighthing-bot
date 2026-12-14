const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { EventEmitter } = require("node:events");

process.env.VISA_SECRET_KEY = "test-secret-for-shared-hunter";

const { SessionStore } = require("../src/store/sessionStore");
const { WorkerPool } = require("../src/queue/workerPool");
const { createHunterEventsRouter } = require("../src/routes/hunterEvents");
const { SharedHunterClient, readSharedHunterConfig } = require("../src/services/sharedHunterClient");
const {
  createHunterInbox,
  handleSharedHunterEvent,
  hunterRegistrationKey,
  applyHunterAuthRotation,
} = require("../main/api-worker");
const { VisaApiUnauthorizedError, VisaSlotConflictError } = require("../src/services/visaApi");

function fakeChild() {
  const child = new EventEmitter();
  child.sent = [];
  child.send = (msg, cb) => {
    child.sent.push(msg);
    cb?.(null);
    return true;
  };
  return child;
}

function makePool({ sharedHunter, hunterBookingTimeoutMs = 50 } = {}) {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), "lightingbot-hunter-"));
  const store = new SessionStore({ dataDir });
  const pool = new WorkerPool({
    store,
    maxConcurrent: 2,
    workerEntry: path.join(dataDir, "noop.js"),
    baseDir: dataDir,
    profilesDir: path.join(dataDir, "profiles"),
    sharedHunter,
    hunterBookingTimeoutMs,
  });
  pool._tick = () => {};
  return { pool, store };
}

const tick = () => new Promise((resolve) => setImmediate(resolve));

test("shared hunter is off unless VISA_SHARED_HUNTER is set", () => {
  assert.equal(readSharedHunterConfig({}).enabled, false);
  const cfg = readSharedHunterConfig({ VISA_SHARED_HUNTER: "1", HUNTER_URL: "http://h:1/", HUNTER_SHARED_SECRET: "s" });
  assert.deepEqual(cfg, { enabled: true, url: "http://h:1", secret: "s" });
});

test("hunter client sends the secret and surfaces errors", async () => {
  const calls = [];
  const client = new SharedHunterClient({
    url: "http://hunter",
    secret: "s3cret",
    fetchImpl: async (url, init) => {
      calls.push({ url, init });
      return url.endsWith("/bad")
        ? { ok: false, status: 400, text: async () => JSON.stringify({ error: "nope" }) }
        : { ok: true, status: 200, text: async () => JSON.stringify({ ok: true, state: "READY" }) };
    },
  });
  assert.deepEqual(await client.register("id 1", { a: 1 }), { ok: true, state: "READY" });
  assert.equal(calls[0].url, "http://hunter/internal/hunt/sessions/id%201");
  assert.equal(calls[0].init.method, "PUT");
  assert.equal(calls[0].init.headers["x-hunter-secret"], "s3cret");
  await assert.rejects(client._call("GET", "/bad"), /nope/);
});

test("pool forwards registration to the hunter and replies to the worker", async () => {
  const registered = [];
  const unregistered = [];
  const { pool } = makePool({
    sharedHunter: {
      register: async (id, reg) => {
        registered.push([id, reg]);
        return { ok: true, state: "READY" };
      },
      unregister: async (id) => unregistered.push(id),
    },
  });
  const child = fakeChild();
  pool.active.set("s1", child);
  pool._handleHunterMessage("s1", child, { type: "hunter_register", requestId: 7, registration: { mode: "pending" } });
  await tick();
  assert.deepEqual(registered, [["s1", { mode: "pending" }]]);
  assert.deepEqual(child.sent.at(-1), { type: "hunter_register_result", requestId: 7, ok: true, state: "READY" });
  assert.ok(pool.hunterRegistered.has("s1"));

  pool._handleHunterMessage("s1", child, { type: "hunter_unregister" });
  await tick();
  assert.deepEqual(unregistered, ["s1"]);
  assert.equal(pool.hunterRegistered.has("s1"), false);
});

test("registration failure tells the worker to scan on its own", async () => {
  const { pool } = makePool({
    sharedHunter: { register: async () => { throw new Error("ECONNREFUSED"); }, unregister: async () => {} },
  });
  const child = fakeChild();
  pool.active.set("s1", child);
  pool._handleHunterMessage("s1", child, { type: "hunter_register", requestId: 1, registration: {} });
  await tick();
  await tick();
  assert.equal(child.sent.at(-1).ok, false);

  const { pool: disabled } = makePool({ sharedHunter: null });
  const other = fakeChild();
  disabled.active.set("s2", other);
  disabled._handleHunterMessage("s2", other, { type: "hunter_register", requestId: 2, registration: {} });
  assert.equal(other.sent.at(-1).ok, false);
});

test("booking requests reach the right worker and return its outcome", async () => {
  const { pool } = makePool({ sharedHunter: { register: async () => ({}), unregister: async () => {} } });
  const child = fakeChild();
  pool.active.set("s1", child);
  pool.hunterRegistered.add("s1");

  const pending = pool.requestHunterBooking({ type: "BOOK_REQUEST", sessionId: "s1", selectedDate: "2026-12-16" });
  const forwarded = child.sent.at(-1);
  assert.equal(forwarded.type, "hunter_event");
  assert.equal(forwarded.event.type, "BOOK_REQUEST");
  // A reply from a different worker is ignored.
  pool._handleHunterMessage("s2", fakeChild(), { type: "hunter_book_result", requestId: forwarded.event.requestId, result: {} });
  pool._handleHunterMessage("s1", child, {
    type: "hunter_book_result",
    requestId: forwarded.event.requestId,
    result: { outcome: "confirmed" },
  });
  assert.deepEqual(await pending, { body: { outcome: "confirmed" } });

  // Unknown or unregistered workers: nothing was sent, so it is safe to retry later.
  assert.equal((await pool.requestHunterBooking({ sessionId: "nobody" })).body.outcome, "failed");
});

test("a silent or exiting worker is reported for manual verification", async () => {
  const { pool } = makePool({ sharedHunter: { register: async () => ({}), unregister: async () => {} }, hunterBookingTimeoutMs: 20 });
  const child = fakeChild();
  pool.active.set("s1", child);
  pool.hunterRegistered.add("s1");
  assert.equal((await pool.requestHunterBooking({ sessionId: "s1" })).body.outcome, "manual");

  const pending = pool.requestHunterBooking({ sessionId: "s1" });
  pool._settleHunterBookings("s1", { outcome: "manual", message: "worker exited" });
  assert.equal((await pending).body.message, "worker exited");
});

test("events go only to registered workers; heartbeats fan out", () => {
  const { pool } = makePool({ sharedHunter: { register: async () => ({}), unregister: async () => {} } });
  const a = fakeChild();
  const b = fakeChild();
  pool.active.set("a", a);
  pool.active.set("b", b);
  pool.hunterRegistered.add("a");
  pool.hunterRegistered.add("b");
  assert.equal(pool.handleHunterEvent({ type: "REAUTH_REQUIRED", sessionId: "a" }), 1);
  assert.equal(a.sent.length, 1);
  assert.equal(b.sent.length, 0);
  assert.equal(
    pool.handleHunterEvent({ type: "SCAN_HEARTBEAT", sessions: [{ sessionId: "a" }, { sessionId: "b" }, { sessionId: "gone" }] }),
    2,
  );
  pool.hunterRegistered.delete("b");
  assert.equal(pool.handleHunterEvent({ type: "AUTH_UPDATED", sessionId: "b" }), 0);
});

test("hunter events route checks the shared secret", async () => {
  const handled = [];
  const router = createHunterEventsRouter({
    secret: "s3cret",
    pool: {
      handleHunterEvent: (e) => { handled.push(e); return 1; },
      requestHunterBooking: async () => ({ body: { outcome: "conflict" } }),
    },
  });
  const express = require("express");
  const app = express();
  app.use(express.json());
  app.use("/hook", router);
  const server = app.listen(0);
  const url = `http://127.0.0.1:${server.address().port}/hook`;
  try {
    const post = (secret, body) =>
      fetch(url, { method: "POST", headers: { "content-type": "application/json", "x-hunter-secret": secret }, body: JSON.stringify(body) });
    assert.equal((await post("wrong", { type: "X" })).status, 401);
    const ok = await post("s3cret", { type: "AUTH_UPDATED", sessionId: "a" });
    assert.deepEqual(await ok.json(), { ok: true, delivered: 1 });
    const book = await post("s3cret", { type: "BOOK_REQUEST", sessionId: "a" });
    assert.deepEqual(await book.json(), { outcome: "conflict" });
    assert.equal(handled.length, 1);
  } finally {
    server.close();
  }
});

test("worker inbox delivers queued and awaited events, and times out", async () => {
  const channel = new EventEmitter();
  const inbox = createHunterInbox(channel);
  channel.emit("message", { type: "hunter_event", event: { type: "A" } });
  channel.emit("message", { type: "other" });
  assert.deepEqual(await inbox.next(10), { type: "A" });
  const waiting = inbox.next(1000);
  channel.emit("message", { type: "hunter_event", event: { type: "B" } });
  assert.deepEqual(await waiting, { type: "B" });
  assert.equal(await inbox.next(5), null);
  inbox.close();
  assert.equal(channel.listenerCount("message"), 0);
});

test("rotated tokens from the hunter update the worker's session", async () => {
  const client = { auth: { authorizationHeader: "Bearer old", platformAuthToken: "old" }, page: null };
  const before = hunterRegistrationKey(client.auth);
  await applyHunterAuthRotation(client, { authorization: "Bearer new", refreshToken: "r2", tokenExpiresAt: 4102444800000 });
  assert.equal(client.auth.platformAuthToken, "new");
  assert.equal(client.auth.refreshToken, "r2");
  assert.equal(client.auth.tokenExpiresAt, "2100-01-01T00:00:00.000Z");
  assert.notEqual(hunterRegistrationKey(client.auth), before);
});

function withCapturedProcessSend(fn) {
  const original = process.send;
  const sent = [];
  process.send = (msg) => { sent.push(msg); return true; };
  return Promise.resolve(fn(sent)).finally(() => {
    if (original) process.send = original;
    else delete process.send;
  });
}

const resolvedContext = {
  appointment: {
    applicantId: "a",
    applicationId: "app",
    appointmentId: "appt",
    appointmentLocationType: "POST",
    postUserId: "483",
  },
};
const bookRequest = {
  type: "BOOK_REQUEST",
  requestId: "hb-1",
  selectedDate: "2026-12-16",
  selectedSlot: { slotId: "S1", slotStatus: "UNBOOKED", status: "A", startTime: "2026-12-16T09:30:00.000Z" },
};

test("worker books from its own session when the hunter asks, and reports back", async () => {
  await withCapturedProcessSend(async (sent) => {
    const submitted = [];
    const client = {
      submitPendingAppointment: async (payload) => {
        submitted.push(payload);
        return [{ ...payload, appointmentStatus: "SCHEDULED" }];
      },
      searchCurrentAppointments: async () => [],
    };
    const done = await handleSharedHunterEvent({ client, resolvedContext, event: bookRequest, shared: {} });
    assert.equal(done, true);
    assert.equal(submitted.length, 1);
    assert.equal(submitted[0].slotId, "S1");
    assert.equal(submitted[0].appointmentTime, "9:30 AM");
    const reply = sent.find((m) => m.type === "hunter_book_result");
    assert.equal(reply.requestId, "hb-1");
    assert.equal(reply.result.outcome, "confirmed");
    assert.ok(sent.some((m) => m.type === "status" && m.state === "COMPLETED"));
  });
});

test("worker reports conflicts and sign-in problems to the hunter", async () => {
  await withCapturedProcessSend(async (sent) => {
    const conflictClient = {
      submitPendingAppointment: async () => { throw new VisaSlotConflictError("taken", { status: 409 }); },
    };
    assert.equal(await handleSharedHunterEvent({ client: conflictClient, resolvedContext, event: bookRequest, shared: {} }), false);
    assert.equal(sent.filter((m) => m.type === "hunter_book_result").at(-1).result.outcome, "conflict");

    const shared = { registeredKey: "k" };
    await assert.rejects(
      handleSharedHunterEvent({ client: {}, resolvedContext, event: { type: "REAUTH_REQUIRED", reason: "scan_401" }, shared }),
      VisaApiUnauthorizedError,
    );
    assert.equal(shared.registeredKey, null, "a fresh sign-in re-registers with the hunter");
  });
});
