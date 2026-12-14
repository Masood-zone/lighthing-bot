const express = require("express");
const { secretMatches } = require("../services/sharedHunterClient");

// Receives events and booking requests from the Rust shared hunter. Protected
// by the shared secret instead of an admin login, because the caller is a
// service, not a person.
function createHunterEventsRouter({ pool, secret = process.env.HUNTER_SHARED_SECRET }) {
  const router = express.Router();

  router.post("/", async (req, res) => {
    if (!secretMatches(req.get("x-hunter-secret"), secret)) {
      return res.status(401).json({ error: "unauthorized" });
    }
    const event = req.body;
    if (!event || typeof event.type !== "string") {
      return res.status(400).json({ error: "event type is required" });
    }
    try {
      if (event.type === "BOOK_REQUEST") {
        const result = await pool.requestHunterBooking(event);
        return res.status(result.httpStatus || 200).json(result.body);
      }
      const delivered = pool.handleHunterEvent(event);
      return res.json({ ok: true, delivered });
    } catch (error) {
      return res.status(500).json({ error: String(error?.message || error) });
    }
  });

  return router;
}

module.exports = { createHunterEventsRouter };
