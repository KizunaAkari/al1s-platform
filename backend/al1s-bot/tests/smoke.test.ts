import { expect, it } from "vitest";
import { HealthState } from "../src/health/state.js";

it("reports a ready Discord gateway to the platform", () => {
  const health = new HealthState();
  health.setDiscordReady(true, 25);
  const snapshot = health.platformSnapshot();
  expect(snapshot.status).toBe("healthy");
  expect(snapshot.diagnostics.discord_ready).toBe(true);
  expect(snapshot.diagnostics.gateway_ping_ms).toBe(25);
});
