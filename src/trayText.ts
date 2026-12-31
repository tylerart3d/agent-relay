import type { FleetSnapshot, HostStatus } from "./fleet";

/** A profile's display name on its machine, falling back to its id. */
export function modelName(host: HostStatus | undefined, modelId: string): string {
  return host?.models.find((model) => model.id === modelId)?.display_name || modelId;
}

/** "Machine · Model" for a `host/model` id, in display names. */
export function qualifiedName(fleet: FleetSnapshot | null, qualified: string): string {
  const [hostId, ...rest] = qualified.split("/");
  const modelId = rest.join("/");
  const host = fleet?.hosts.find((h) => h.id === hostId);
  if (!modelId) return qualified;
  return `${host?.display_name ?? hostId} · ${modelName(host, modelId)}`;
}

/** Every model running on a machine, side models included, by display name. */
export function runningModels(host: HostStatus): string[] {
  const ids = host.loaded_models?.length ? host.loaded_models : host.loaded_model_id ? [host.loaded_model_id] : [];
  // The main model first, then side models.
  const ordered = [...ids].sort((a, b) => Number(b === host.loaded_model_id) - Number(a === host.loaded_model_id));
  return ordered.map((id) => modelName(host, id));
}

const GIB = 1024 ** 3;

/** "42 of 64 GB" while anything is loaded; nothing otherwise. */
export function hostMemory(host: HostStatus): string | null {
  if (host.connection === "offline" || runningModels(host).length === 0) return null;
  if (host.memory_used_bytes === null || host.memory_total_bytes === null) return null;
  return `${Math.round(host.memory_used_bytes / GIB)} of ${Math.round(host.memory_total_bytes / GIB)} GB`;
}

/** One plain line about what a machine is doing. */
export function hostSummary(host: HostStatus): string {
  if (host.connection === "offline") return "Offline";
  // A model loaded by hand can still sit here while Off.
  if (host.available === false) {
    const names = runningModels(host);
    return names.length ? `${names.join(" + ")} · off` : "Off";
  }
  if (host.gpu_activity?.busy && Date.now() - host.gpu_activity.sampled_at_ms <= 90_000) {
    return "GPU busy with another app · Auto uses other machines";
  }
  if (host.reclaim?.target) {
    return `Switching models · finishing ${host.reclaim.active_requests} request${host.reclaim.active_requests === 1 ? "" : "s"}`;
  }
  const running = runningModels(host);
  const pin = host.pinned_model_id;
  if (running.length === 0) return pin ? `Idle · pinned to ${modelName(host, pin)}` : "Idle";
  const parts = [running.join(" + ")];
  if (pin) parts.push(host.loaded_model_id === pin ? "pinned" : `pinned to ${modelName(host, pin)}`);
  if (host.reclaim?.held_until_ms) {
    const until = new Date(host.reclaim.held_until_ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    parts.push(`held until ${until}`);
  }
  const throughput =
    host.throughput_concurrency > 1 && host.aggregate_tokens_per_second !== null
      ? `${host.aggregate_tokens_per_second.toFixed(1)} tok/s total`
      : host.tokens_per_second === null
        ? null
        : `${host.tokens_per_second.toFixed(1)} tok/s`;
  if (throughput) parts.push(throughput);
  return parts.join(" · ");
}

export type Health = { level: "good" | "warning" | "error"; text: string };

/** One word on the whole fleet for the tray header. */
export function fleetHealth(fleet: FleetSnapshot | null, snapshotError: string | null): Health {
  if (snapshotError) return { level: "error", text: "Relay not responding" };
  if (!fleet) return { level: "warning", text: "Starting…" };
  const local = fleet.hosts.find((h) => h.id === fleet.local_host_id);
  if (local && local.llama_swap?.state === "error") return { level: "error", text: "Model service error" };
  if (local && local.llama_swap?.state === "stopped") return { level: "warning", text: "Model service stopped" };
  const offline = fleet.hosts.filter((h) => h.connection === "offline").length;
  if (offline) return { level: "warning", text: `${offline} machine${offline === 1 ? "" : "s"} offline` };
  return { level: "good", text: "All good" };
}
