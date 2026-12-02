import { spawnSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

/** Consume deployment flags before Vite parses its own arguments. */
export function parseLauncherArgs(args) {
  const options = {};
  const viteArgs = [];
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (arg === "--") {
      viteArgs.push(...args.slice(index + 1));
      break;
    }
    const match = /^(--runtime-config|--profile)(?:=(.*))?$/.exec(arg);
    if (!match) {
      viteArgs.push(arg);
      continue;
    }
    const key = match[1] === "--runtime-config" ? "runtimeConfig" : "profile";
    if (options[key] !== undefined) throw new Error(`${match[1]} was supplied twice`);
    const value = match[2] ?? args[++index];
    if (value === undefined || value.startsWith("--") || !value.trim()) {
      throw new Error(`${match[1]} requires a nonempty value`);
    }
    options[key] = value;
  }
  return { options, viteArgs };
}

/**
 * Case-insensitive environment lookup on Windows, exact match on Unix.
 * @param {NodeJS.ProcessEnv | Record<string, string | undefined>} env
 * @param {string} name
 * @param {string} [platform]
 * @returns {string | undefined}
 */
export function lookupEnv(env, name, platform = process.platform) {
  if (Object.prototype.hasOwnProperty.call(env, name)) return env[name];
  if (platform !== "win32") return undefined;
  const upper = name.toUpperCase();
  for (const [key, value] of Object.entries(env)) {
    if (key.toUpperCase() === upper) return value;
  }
  return undefined;
}

/**
 * Resolve relative path-containing binary overrides against the caller's cwd
 * while leaving bare PATH binary names untouched.
 * @param {string} bin
 * @param {string} [cwd]
 * @returns {string}
 */
export function resolveBinaryPath(bin, cwd = process.cwd()) {
  const trimmed = bin.trim();
  const hasSeparator = trimmed.includes("/") || trimmed.includes("\\");
  if ((hasSeparator || trimmed.startsWith(".")) && !path.isAbsolute(trimmed)) {
    return path.resolve(cwd, trimmed);
  }
  return trimmed;
}

function requireNonempty(value, label) {
  if (typeof value !== "string" || !value.trim()) {
    throw new Error(`${label} must be a nonempty string`);
  }
  return value;
}

/**
 * Ask `kaguya-supervisor resolve-plan` to resolve deployment configuration,
 * endpoints, and startup payloads. Console does not parse TOML directly.
 */
export function resolveDeploymentPlan(
  options = {},
  env = process.env,
  execute = spawnSync,
  cwd = process.cwd(),
  platform = process.platform,
) {
  const supervisorDir = fileURLToPath(new URL("../../supervisor/", import.meta.url));
  const args = ["resolve-plan"];
  const explicitConfig = options.runtimeConfig ?? lookupEnv(env, "KAGUYA_RUNTIME_CONFIG", platform);
  if (explicitConfig !== undefined) {
    requireNonempty(explicitConfig, "runtime configuration path");
    args.push("--runtime-config", explicitConfig);
  }
  const explicitProfile = options.profile ?? lookupEnv(env, "KAGUYA_RUNTIME_PROFILE", platform);
  if (explicitProfile !== undefined) {
    requireNonempty(explicitProfile, "runtime profile");
    args.push("--profile", explicitProfile);
  }

  const supervisorBin = lookupEnv(env, "KAGUYA_SUPERVISOR_BIN", platform);
  const useDirectBin = typeof supervisorBin === "string" && supervisorBin.trim().length > 0;
  const command = useDirectBin ? resolveBinaryPath(supervisorBin, cwd) : "cargo";
  const commandArgs = useDirectBin
    ? args
    : ["run", "--quiet", "--manifest-path", path.join(supervisorDir, "Cargo.toml"), "--", ...args];

  const result = execute(command, commandArgs, {
    cwd: supervisorDir,
    env,
    encoding: "utf8",
    shell: false,
    windowsHide: true,
  });

  if (result.error || result.status !== 0) {
    const detail = (result.stderr ?? "").trim();
    const message = detail
      ? `kaguya-supervisor resolve-plan failed: ${detail}`
      : "kaguya-supervisor resolve-plan failed";
    throw new Error(message, { cause: result.error });
  }

  let plan;
  try {
    plan = JSON.parse(result.stdout);
  } catch {
    throw new Error("kaguya-supervisor resolve-plan returned invalid JSON");
  }

  if (plan?.schema_version !== 1) {
    throw new Error("kaguya-supervisor resolve-plan returned unsupported schema_version");
  }
  requireNonempty(plan.supervisor_origin, "resolve-plan supervisor_origin");
  requireNonempty(plan.diagnostics?.selection?.runtime_config, "resolve-plan runtime_config");
  requireNonempty(plan.scope?.instance_id, "resolve-plan scope.instance_id");
  requireNonempty(plan.scope?.session_id, "resolve-plan scope.session_id");

  if (plan.services?.gateway) {
    requireNonempty(plan.gateway_http_target, "resolve-plan gateway_http_target");
    requireNonempty(plan.gateway_ws_target, "resolve-plan gateway_ws_target");
  }

  return Object.freeze({
    schemaVersion: plan.schema_version,
    runtimeConfig: plan.diagnostics.selection.runtime_config,
    profile: plan.diagnostics.selection.profile ?? undefined,
    supervisorAddr: plan.supervisor_addr,
    supervisorOrigin: plan.supervisor_origin,
    gatewayHttpTarget: plan.gateway_http_target ?? undefined,
    gatewayWsTarget: plan.gateway_ws_target ?? undefined,
    scope: Object.freeze({ ...plan.scope }),
    processes: plan.processes ?? {},
    services: plan.services ?? {},
    diagnostics: plan.diagnostics,
  });
}

/**
 * @param {{ runtimeConfig: string, profile?: string }} plan
 * @param {NodeJS.ProcessEnv} [inheritedEnv]
 * @returns {Record<string, string | undefined>}
 */
export function supervisorChildEnv(plan, inheritedEnv = process.env) {
  /** @type {Record<string, string | undefined>} */
  const env = {};
  for (const [key, value] of Object.entries(inheritedEnv)) {
    if (key.toUpperCase().startsWith("KAGUYA_")) continue;
    env[key] = value;
  }
  env.KAGUYA_RUNTIME_CONFIG = plan.runtimeConfig;
  if (plan.profile !== undefined) {
    env.KAGUYA_RUNTIME_PROFILE = plan.profile;
  }
  env.KAGUYA_SUPERVISOR_AUTOSTART = "false";
  env.RUST_LOG = inheritedEnv.RUST_LOG ?? "kaguya_supervisor=info";
  return env;
}
