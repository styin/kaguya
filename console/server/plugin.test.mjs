import assert from "node:assert/strict";
import fs from "node:fs/promises";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const sourcePath = fileURLToPath(new URL("./plugin.ts", import.meta.url));
// Expose internal boundaries in the test bundle without widening the production API.
const compiled = await build({
  stdin: {
    contents: `${await fs.readFile(sourcePath, "utf8")}\nexport { buildSupervisorSpawnSpec, composeConsoleStatus, fetchSupervisorStatus, handleApi };`,
    resolveDir: path.dirname(sourcePath),
    loader: "ts",
  },
  bundle: true,
  write: false,
  format: "esm",
  platform: "node",
});
const plugin = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString("base64")}`
);

test("Supervisor HTTP errors and invalid JSON propagate instead of fabricating status", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", async () => new Response("busy", { status: 503 }));
  await assert.rejects(plugin.fetchSupervisorStatus("http://127.0.0.1:4001"), /unavailable \(503\)/);
  fetch.mock.mockImplementation(async () => new Response("not json"));
  await assert.rejects(plugin.fetchSupervisorStatus("http://127.0.0.1:4001"), SyntaxError);
  fetch.mock.mockImplementation(async () => Response.json({ state: "unknown", processes: [] }));
  await assert.rejects(plugin.fetchSupervisorStatus("http://127.0.0.1:4001"), /invalid app status/);
});

test("composeConsoleStatus keeps kaguya_app card alongside Supervisor per-process cards in snake_case", () => {
  const composed = plugin.composeConsoleStatus({
    state: "running",
    processes: [
      {
        name: "gateway",
        label: "Gateway",
        managed: true,
        status: "running",
        pid: 4242,
        exit_code: 0,
      },
      {
        name: "voice_stack",
        label: "Voice Stack",
        managed: true,
        status: "stopped",
      },
    ],
  });
  assert.equal(composed.processes.length, 3);
  const appCard = composed.processes[0];
  assert.equal(appCard.name, "kaguya_app");
  assert.deepEqual(appCard.blocked_by, []);
  assert.equal("blockedBy" in appCard, false);
  assert.equal(appCard.children[0].exit_code, 0);
  assert.equal("exitCode" in appCard.children[0], false);
  assert.equal(composed.processes[1].name, "gateway");
  assert.equal(composed.processes[2].name, "voice_stack");
});

test("handleApi routes kaguya_app actions to supervisorOrigin", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    calls.push({ url: String(url), method: init?.method });
    return Response.json({ ok: true });
  });
  let body = "";
  const res = {
    writeHead() {},
    end(chunk) {
      body = chunk;
    },
  };
  await plugin.handleApi(
    { url: "/api/process/kaguya_app/start", method: "POST" },
    res,
    "http://127.0.0.1:4321",
  );
  assert.deepEqual(calls, [{ url: "http://127.0.0.1:4321/api/app/start", method: "POST" }]);
  assert.deepEqual(JSON.parse(body), { ok: true });
});

test("buildSupervisorSpawnSpec resolves relative KAGUYA_SUPERVISOR_BIN and passes CLI flags in both modes", () => {
  const plan = {
    schemaVersion: 1,
    runtimeConfig: "/abs/kaguya.local.toml",
    profile: "dev_standalone",
    supervisorAddr: "127.0.0.1:3001",
    supervisorOrigin: "http://127.0.0.1:3001",
    scope: { instance_id: "a", session_id: "b" },
  };
  const callerCwd = path.resolve("console");
  const supervisorDir = path.resolve("supervisor");

  const direct = plugin.buildSupervisorSpawnSpec(
    plan,
    { kaguya_supervisor_bin: "../target/debug/kaguya-supervisor" },
    callerCwd,
    "win32",
    supervisorDir,
  );
  assert.equal(direct.command, path.resolve(callerCwd, "../target/debug/kaguya-supervisor"));
  assert.deepEqual(direct.args, [
    "run",
    "--runtime-config",
    "/abs/kaguya.local.toml",
    "--profile",
    "dev_standalone",
  ]);

  const viaCargo = plugin.buildSupervisorSpawnSpec(
    plan,
    {},
    callerCwd,
    "linux",
    supervisorDir,
  );
  assert.equal(viaCargo.command, "cargo");
  assert.deepEqual(viaCargo.args.slice(-6), [
    "--",
    "run",
    "--runtime-config",
    "/abs/kaguya.local.toml",
    "--profile",
    "dev_standalone",
  ]);
});
