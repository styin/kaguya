import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { supervisorPlugin } from "./server/plugin";
import { resolveDeploymentPlan } from "./server/resolve-plan.mjs";
import pkg from "./package.json" with { type: "json" };

export default defineConfig(({ command }) => {
  if (command !== "serve") {
    return {
      define: {
        __APP_VERSION__: JSON.stringify(pkg.version),
      },
      plugins: [react()],
    };
  }

  const plan = resolveDeploymentPlan();
  const proxy: Record<string, { target: string; ws?: boolean }> = {};
  if (plan.gatewayWsTarget) {
    proxy["/ws"] = {
      target: plan.gatewayWsTarget,
      ws: true,
    };
  }
  if (plan.gatewayHttpTarget) {
    proxy["/health"] = {
      target: plan.gatewayHttpTarget,
    };
  }

  return {
    define: {
      __APP_VERSION__: JSON.stringify(pkg.version),
    },
    plugins: [react(), supervisorPlugin(plan)],
    server: {
      port: 3000,
      proxy,
    },
  };
});
