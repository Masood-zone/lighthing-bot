// Client for the Rust shared hunter's internal API (backend-rust/src/hunter).
//
// Signed-in API workers hand their captured session to the hunter, which then
// runs one shared availability scan for every registered user and books for
// each user whose dates show up, with that user's own credentials.

const DEFAULT_URL = "http://127.0.0.1:3101";

function readSharedHunterConfig(env = process.env) {
  const enabled = ["1", "true", "yes", "on"].includes(
    String(env.VISA_SHARED_HUNTER || "").trim().toLowerCase(),
  );
  return {
    enabled,
    url: String(env.HUNTER_URL || DEFAULT_URL).replace(/\/+$/, ""),
    secret: String(env.HUNTER_SHARED_SECRET || ""),
  };
}

class SharedHunterClient {
  constructor({ url, secret, fetchImpl = globalThis.fetch, timeoutMs = 5000 } = {}) {
    this.url = String(url || DEFAULT_URL).replace(/\/+$/, "");
    this.secret = String(secret || "");
    this.fetchImpl = fetchImpl;
    this.timeoutMs = timeoutMs;
  }

  async _call(method, path, body) {
    const response = await this.fetchImpl(`${this.url}${path}`, {
      method,
      headers: {
        "content-type": "application/json",
        "x-hunter-secret": this.secret,
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(this.timeoutMs),
    });
    const text = await response.text();
    let parsed = null;
    try {
      parsed = text ? JSON.parse(text) : null;
    } catch {
      parsed = null;
    }
    if (!response.ok) {
      const reason = parsed?.error || `HTTP ${response.status}`;
      throw new Error(`Shared hunter ${method} ${path} failed: ${reason}`);
    }
    return parsed;
  }

  register(sessionId, registration) {
    return this._call(
      "PUT",
      `/internal/hunt/sessions/${encodeURIComponent(sessionId)}`,
      registration,
    );
  }

  unregister(sessionId) {
    return this._call(
      "DELETE",
      `/internal/hunt/sessions/${encodeURIComponent(sessionId)}`,
    );
  }

  status() {
    return this._call("GET", "/internal/hunt/status");
  }
}

function secretMatches(provided, expected) {
  const a = Buffer.from(String(provided || ""));
  const b = Buffer.from(String(expected || ""));
  if (!b.length || a.length !== b.length) return false;
  // eslint-disable-next-line global-require
  return require("node:crypto").timingSafeEqual(a, b);
}

module.exports = { SharedHunterClient, readSharedHunterConfig, secretMatches };
