import { actions } from "./store";

export async function sendControl(path: string, label: string, report = actions.setControlError) {
  report(null);
  try {
    const response = await fetch(path, { method: "POST" });
    if (!response.ok || (await response.json()).ok !== true) {
      report(`Supervisor rejected: ${label}. Check logs for details.`);
    }
  } catch {
    report(`Could not confirm: ${label}. Check process status before retrying.`);
  }
}
