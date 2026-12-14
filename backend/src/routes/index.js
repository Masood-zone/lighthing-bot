const express = require("express");

const { createHealthRouter } = require("./health");
const { createAuthRouter } = require("./auth");
const { createQueueRouter } = require("./queue");
const { createSessionsRouter } = require("./sessions");
const { createUsersRouter } = require("./users");
const { createAnalyticsRouter } = require("./analytics");
const { createAdministratorsRouter } = require("./administrators");
const { createNotificationsRouter } = require("./notifications");
const { createHunterEventsRouter } = require("./hunterEvents");

function createRoutes(deps) {
  const root = express.Router();

  // Public
  root.use(createHealthRouter());

  // Auth
  root.use("/api/auth", createAuthRouter(deps));

  // Rust shared hunter callbacks (shared-secret protected, not admin login)
  root.use("/api/internal/hunter-events", createHunterEventsRouter(deps));

  // Protected APIs
  root.use("/api", deps.requireAuthMiddleware);
  root.use("/api/analytics", createAnalyticsRouter(deps));
  root.use("/api/queue", createQueueRouter(deps));
  root.use("/api/administrators", createAdministratorsRouter(deps));
  root.use("/api/notifications", createNotificationsRouter(deps));
  root.use("/api/users", createUsersRouter(deps));
  root.use("/api/sessions", createSessionsRouter(deps));

  return root;
}

module.exports = { createRoutes };
