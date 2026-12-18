import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type { Plugin } from "vite";
import type { AppStatusSnapshot, ProcessInfo, ProcessStatus } from "../src/types";
import { lookupEnv, resolveBinaryPath, supervisorChildEnv } from "./resolve-plan.mjs";

type ProcessAction = "start" | "stop" | "restart";

interface ActionResult {
  ok: boolean;
  error?: string | null;
}

export interface DeploymentPlan {
  schemaVersion: number;
  runtimeConfig: string;
  profile?: string;
  supervisorAddr: string;
  supervisorOrigin: string;
  gatewayHttpTarget?: string;
  gatewayWsTarget?: string;
  scope: { instance_id: string; session_id: string };
}

export function supervisorPlugin(plan: DeploymentPlan): Plugin {
  let supervisor: ChildProcess | null = null;
  let cleanedUp = false;

  return {
    name: "kaguya-supervisor",
    configureServer(server) {
      supervisor = startRustSupervisor(plan);

      const cleanup = () => {
        if (cleanedUp) return;
        cleanedUp = true;
        stopRustSupervisor(supervisor);
        supervisor = null;
      };
      const exit = () => {
        cleanup();
        process.exit(0);
      };

      server.httpServer?.once("close", cleanup);
      server.watcher.once("close", cleanup);
      process.once("SIGINT", exit);
      process.once("SIGTERM", exit);
      process.once("SIGHUP", exit);
      process.once("exit", cleanup);

      server.middlewares.use((req, res, next) => {
        if (!req.url?.startsWith("/api/")) return next();
        void handleApi(req, res, plan.supervisorOrigin).catch((error: unknown) => {
          if (res.headersSent) {
            res.end();
            return;
          }
          json(
            res,
            {
              ok: false,
              error: error instanceof Error ? error.message : String(error),
            },
            503,
          );
        });
      });
    },
  };
}

async function handleApi(
  req: http.IncomingMessage,
  res: http.ServerResponse,
  supervisorOrigin: string,
): Promise<void> {
  const url = new URL(req.url ?? "/", supervisorOrigin);

  if (url.pathname === "/api/app/status" && req.method === "GET") {
    const app = await fetchSupervisorStatus(supervisorOrigin);
    json(res, composeConsoleStatus(app));
    return;
  }

  if (url.pathname === "/api/process/status" && req.method === "GET") {
    const app = await fetchSupervisorStatus(supervisorOrigin);
    json(res, composeConsoleStatus(app).processes);
    return;
  }

  const processAction = /^\/api\/process\/([^/]+)\/(start|stop|restart)$/.exec(
    url.pathname,
  );
  const action = processAction?.[2];
  if (
    processAction &&
    req.method === "POST" &&
    (action === "start" || action === "stop" || action === "restart")
  ) {
    const name = processAction[1];
    if (name === "kaguya_app") {
      await handleAppProcessAction(action, res, supervisorOrigin);
      return;
    }
    proxyToSupervisor(req, res, supervisorOrigin);
    return;
  }

  proxyToSupervisor(req, res, supervisorOrigin);
}

function buildSupervisorSpawnSpec(
  plan: DeploymentPlan,
  env: NodeJS.ProcessEnv = process.env,
  cwd: string = process.cwd(),
  platform: string = process.platform,
  supervisorDir?: string,
): { command: string; args: string[]; cwd: string } {
  const resolvedSupervisorDir =
    supervisorDir ??
    fileURLToPath(new URL("../../supervisor/", import.meta.url));
  const supervisorBin = lookupEnv(env, "KAGUYA_SUPERVISOR_BIN", platform);
  const useDirectBin =
    typeof supervisorBin === "string" && supervisorBin.trim().length > 0;
  const cargoToml = path.join(resolvedSupervisorDir, "Cargo.toml");
  const runArgs = [
    "run",
    "--runtime-config",
    plan.runtimeConfig,
    ...(plan.profile ? ["--profile", plan.profile] : []),
  ];
  const command = useDirectBin ? resolveBinaryPath(supervisorBin, cwd) : "cargo";
  const args = useDirectBin
    ? runArgs
    : ["run", "--manifest-path", cargoToml, "--", ...runArgs];
  return { command, args, cwd: resolvedSupervisorDir };
}

function startRustSupervisor(plan: DeploymentPlan): ChildProcess {
  const { command, args, cwd } = buildSupervisorSpawnSpec(plan);

  const child = spawn(command, args, {
    cwd,
    env: supervisorChildEnv(plan) as unknown as NodeJS.ProcessEnv,
    shell: false,
    stdio: ["ignore", "inherit", "inherit"] as const,
    windowsHide: true,
  });

  child.on("exit", (code, signal) => {
    console.error(`[supervisor] exited code=${code} signal=${signal}`);
  });
  child.on("error", (err) => {
    console.error(`[supervisor] spawn error: ${err.message}`);
  });

  return child;
}

function stopRustSupervisor(child: ChildProcess | null): void {
  if (
    !child ||
    child.killed ||
    child.exitCode !== null ||
    child.signalCode !== null
  ) {
    return;
  }
  if (process.platform === "win32" && child.pid !== undefined) {
    spawnSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
      stdio: "ignore",
      windowsHide: true,
    });
    return;
  }
  child.kill("SIGTERM");
}

function proxyToSupervisor(
  req: http.IncomingMessage,
  res: http.ServerResponse,
  supervisorOrigin: string,
): void {
  const target = new URL(req.url ?? "/", supervisorOrigin);
  const proxyReq = http.request(
    target,
    {
      method: req.method,
      headers: {
        ...req.headers,
        host: target.host,
      },
    },
    (proxyRes) => {
      res.writeHead(proxyRes.statusCode ?? 502, proxyRes.headers);
      proxyRes.pipe(res);
    },
  );

  proxyReq.on("error", (err) => {
    if (res.headersSent) {
      res.end();
      return;
    }
    res.writeHead(503, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ ok: false, error: err.message }));
  });

  // Propagate browser disconnects so reconnects do not leak SSE listeners.
  res.once("close", () => proxyReq.destroy());
  req.pipe(proxyReq);
}

async function fetchSupervisorStatus(
  supervisorOrigin: string,
): Promise<AppStatusSnapshot> {
  const res = await fetch(`${supervisorOrigin}/api/app/status`, {
    signal: AbortSignal.timeout(1000),
  });
  if (!res.ok) throw new Error(`supervisor status unavailable (${res.status})`);
  const status = (await res.json()) as AppStatusSnapshot;
  if (
    !status ||
    !["stopped", "running", "degraded", "stopping"].includes(status.state) ||
    !Array.isArray(status.processes)
  ) {
    throw new Error("supervisor returned invalid app status");
  }
  return status;
}

function composeConsoleStatus(app: AppStatusSnapshot): AppStatusSnapshot {
  const appActive = isAppActive(app);
  const appCard: ProcessInfo = {
    name: "kaguya_app",
    label: "Kaguya App",
    managed: true,
    status: appStatusToProcessStatus(app),
    group: "app",
    blocked_by: [],
    children: appActive
      ? app.processes.map((process) => ({
          name: process.name,
          label: process.label,
          kind: "process",
          status: process.status,
          pid: process.pid ?? null,
          exit_code: process.exit_code ?? null,
        }))
      : [],
  };

  return {
    ...app,
    processes: [appCard, ...app.processes],
  };
}

function isAppActive(app: AppStatusSnapshot): boolean {
  return (
    app.state === "running" ||
    app.state === "degraded" ||
    app.state === "stopping" ||
    app.processes.some(
      (process) =>
        process.managed &&
        ["running", "starting", "errored"].includes(process.status),
    )
  );
}

function appStatusToProcessStatus(app: AppStatusSnapshot): ProcessStatus {
  if (app.state === "running") return "running";
  if (app.state === "degraded") return "errored";
  if (app.state === "stopping") return "starting";
  return "stopped";
}

async function handleAppProcessAction(
  action: ProcessAction,
  res: http.ServerResponse,
  supervisorOrigin: string,
): Promise<void> {
  if (action === "stop") {
    json(res, await supervisorAction(supervisorOrigin, "/api/app/shutdown"));
    return;
  }

  if (action === "restart") {
    const stopped = await supervisorAction(supervisorOrigin, "/api/app/shutdown");
    if (!stopped.ok) {
      json(res, stopped);
      return;
    }
  }
  json(res, await supervisorAction(supervisorOrigin, "/api/app/start"));
}

async function supervisorAction(
  supervisorOrigin: string,
  pathname: string,
): Promise<ActionResult> {
  try {
    const res = await fetch(`${supervisorOrigin}${pathname}`, {
      method: "POST",
      signal: AbortSignal.timeout(30_000),
    });
    return (await res.json()) as ActionResult;
  } catch (err) {
    return {
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

function json(res: http.ServerResponse, payload: unknown, status = 200): void {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(payload));
}
