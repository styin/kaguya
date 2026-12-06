import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import {
  lookupEnv,
  parseLauncherArgs,
  resolveBinaryPath,
  resolveDeploymentPlan,
  supervisorChildEnv,
} from "./resolve-plan.mjs";

test("parseLauncherArgs extracts --runtime-config and --profile before Vite args", () => {
  const parsed = parseLauncherArgs([
    "--runtime-config",
    "../config/my local.toml",
    "--profile=dev_standalone",
    "--port",
    "3000",
    "--",
    "--host",
  ]);
  assert.deepEqual(parsed.options, {
    runtimeConfig: "../config/my local.toml",
    profile: "dev_standalone",
  });
  assert.deepEqual(parsed.viteArgs, ["--port", "3000", "--host"]);
});

test("resolveDeploymentPlan invokes kaguya-supervisor resolve-plan without shell and parses targets", () => {
  let captured;
  const plan = resolveDeploymentPlan(
    { runtimeConfig: "/tmp/runtime with spaces.toml", profile: "dev_standalone" },
    { KAGUYA_SUPERVISOR_BIN: "/opt/kaguya-supervisor" },
    (cmd, args, opts) => {
      captured = { cmd, args, opts };
      return {
        status: 0,
        stdout: JSON.stringify({
          schema_version: 1,
          supervisor_addr: "127.0.0.1:3999",
          supervisor_origin: "http://127.0.0.1:3999",
          gateway_http_target: "http://127.0.0.1:8888",
          gateway_ws_target: "ws://127.0.0.1:8888",
          scope: {
            instance_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            session_id: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
          },
          services: { gateway: { schema_version: 1 } },
          diagnostics: {
            selection: {
              runtime_config: "/tmp/runtime with spaces.toml",
              profile: "dev_standalone",
            },
          },
        }),
        stderr: "",
      };
    },
  );

  assert.equal(captured.cmd, "/opt/kaguya-supervisor");
  assert.deepEqual(captured.args, [
    "resolve-plan",
    "--runtime-config",
    "/tmp/runtime with spaces.toml",
    "--profile",
    "dev_standalone",
  ]);
  assert.equal(captured.opts.shell, false);
  assert.equal(plan.supervisorOrigin, "http://127.0.0.1:3999");
  assert.equal(plan.gatewayHttpTarget, "http://127.0.0.1:8888");
  assert.equal(plan.gatewayWsTarget, "ws://127.0.0.1:8888");

  const childEnv = supervisorChildEnv(plan, {
    KAGUYA_INSTANCE_ID: "stale",
    kaguya_session_id: "stale",
    PATH: "/usr/bin",
  });
  assert.equal(childEnv.KAGUYA_RUNTIME_CONFIG, "/tmp/runtime with spaces.toml");
  assert.equal(childEnv.KAGUYA_RUNTIME_PROFILE, "dev_standalone");
  assert.equal(childEnv.KAGUYA_SUPERVISOR_AUTOSTART, "false");
  assert.equal(childEnv.KAGUYA_INSTANCE_ID, undefined);
  assert.equal(childEnv.kaguya_session_id, undefined);
  assert.equal(childEnv.PATH, "/usr/bin");
});

test("resolveDeploymentPlan fails closed when supervisor fails or returns invalid schema", () => {
  assert.throws(
    () =>
      resolveDeploymentPlan({}, {}, () => ({
        status: 1,
        stdout: "",
        stderr: "no instance selected",
      })),
    /no instance selected/,
  );

  assert.throws(
    () =>
      resolveDeploymentPlan({}, {}, () => ({
        status: 0,
        stdout: JSON.stringify({ schema_version: 2 }),
        stderr: "",
      })),
    /unsupported schema_version/,
  );
});

test("lookupEnv is case-insensitive on win32 and case-sensitive on Unix", () => {
  const env = { kaguya_supervisor_bin: "./bin/sup" };
  assert.equal(lookupEnv(env, "KAGUYA_SUPERVISOR_BIN", "win32"), "./bin/sup");
  assert.equal(lookupEnv(env, "KAGUYA_SUPERVISOR_BIN", "linux"), undefined);
  assert.equal(lookupEnv(env, "KAGUYA_SUPERVISOR_BIN", "darwin"), undefined);
});

test("resolveBinaryPath resolves relative paths against cwd and keeps bare names", () => {
  const cwd = path.resolve("console");
  assert.equal(resolveBinaryPath("kaguya-supervisor", cwd), "kaguya-supervisor");
  assert.equal(
    resolveBinaryPath("../target/debug/kaguya-supervisor", cwd),
    path.resolve(cwd, "../target/debug/kaguya-supervisor"),
  );
});
