import { useState } from "react";
import type { FleetSnapshot } from "./fleet";
import { defaultPolicy, type ApprovedModel, type RoutingConfig } from "./routing";

const builtInClients = ["hermes", "hermes_cli", "opencode", "openbot", "codex", "claude_code", "pi", "copilot", "vscode"];

// Clients added under routing.clients in fleet.json follow the built-in harnesses.
export function routingClients(routing: RoutingConfig): string[] {
  const configured = Object.keys(routing.clients)
    .filter((id) => !builtInClients.includes(id) && id !== "opencode_cli")
    .sort();
  return [...builtInClients, ...configured];
}

// Every control saves immediately from the latest saved routing. A local draft would
// silently drop unsaved edits and could overwrite changes made from another window.
export function AutoRoutingSettings({ fleet, routing, save }: {
  fleet: FleetSnapshot | null; routing: RoutingConfig; save: (next: RoutingConfig) => Promise<void>;
}) {
  const [scope, setScope] = useState("shared");
  const [newName, setNewName] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const policy = routing.clients[scope] ?? defaultPolicy;
  const shared = scope === "shared";
  const groups = routing.model_groups ?? {};
  const group = scope.startsWith("name:") ? scope.slice(5) : null;
  const inherited = !shared && group === null && policy.models === null;
  const models = group !== null ? groups[group] ?? [] : shared || inherited ? routing.models : policy.models ?? [];
  const commit = async (next: RoutingConfig) => {
    setBusy(true);
    try { await save(next); setMessage("Routing saved"); } catch (e) { setMessage(String(e)); } finally { setBusy(false); }
  };
  const updateModels = (models: ApprovedModel[]) => commit(group !== null
    ? { ...routing, model_groups: { ...groups, [group]: models } }
    : shared
    ? { ...routing, models }
    : { ...routing, clients: { ...routing.clients, [scope]: { ...policy, models } } });
  const updatePolicy = (updates: Partial<typeof policy>) => commit({ ...routing,
    clients: { ...routing.clients, [scope]: { ...policy, ...updates } },
  });
  const validName = /^[a-z][a-z0-9._-]{0,63}$/.test(newName) && newName !== "agentrelay";
  const catalog = fleet?.hosts.flatMap((host) => host.models.filter((m) => m.kind === "text" && m.capabilities.some((c) => ["chat", "responses", "completions", "anthropic_messages"].includes(c)))
    .map((model) => ({ id: `${host.id}/${model.id}`, label: `${host.display_name} · ${model.display_name}` }))) ?? [];
  const available = catalog.filter((m) => !models.some((entry) => entry.model === m.id));
  const reclaimable = routing.reclaimable_models ?? [];
  return <section className="auto-routing-settings" aria-label="Auto routing settings">
    <p>Use approved loaded models first. Cold starts use idle machines, or drain explicitly reclaimable background models. Auto avoids Windows machines busy with other GPU apps. Switching never interrupts a reply. Changes save immediately.</p>
    <label>Routing policy<select aria-label="Routing policy" value={scope} onChange={(e) => setScope(e.target.value)}>
      <option value="shared">Shared approved models</option>
      {routingClients(routing).map((id) => <option key={id} value={id}>{id.replace(/_/g, " ")}{id === "opencode" ? " (GUI + CLI)" : ""}{builtInClients.includes(id) ? "" : " (fleet.json)"}</option>)}
      {Object.keys(groups).map((name) => <option key={`name:${name}`} value={`name:${name}`}>Model name: {name}</option>)}
    </select></label>
    {shared && <>
      <label><input type="checkbox" aria-label="Pinned machines first" disabled={busy} checked={routing.pins_first ?? true} onChange={(e) => commit({ ...routing, pins_first: e.target.checked })} />Try pinned machines first (otherwise they keep their place in the list)</label>
      <label>Add a model name<input type="text" aria-label="New model name" value={newName} placeholder="for example coder" disabled={busy} onChange={(e) => setNewName(e.target.value)} /></label>
      <button disabled={busy || !validName || newName in groups} onClick={async () => {
        await commit({ ...routing, model_groups: { ...groups, [newName]: [] } });
        setScope(`name:${newName}`); setNewName("");
      }}>Add name</button>
      <small>An app can ask for this name instead of agentrelay. Relay sends the request to a machine that is On and has one of the models you list under it. Use lowercase letters, digits, dots and dashes.</small>
    </>}
    {group !== null && <>
      <small>Apps that ask for {group} get one of these models, on a machine that is On.</small>
      <button disabled={busy} onClick={async () => {
        const { [group]: _removed, ...rest } = groups;
        await commit({ ...routing, model_groups: rest }); setScope("shared");
      }}>Remove name {group}</button>
    </>}
    {!shared && group === null && <>
      <small>{policy.mode === "auto" ? "This harness uses Auto." : "This harness is pinned to one model."} Switch between Auto and a model from its row in the main menu.</small>
      <label>Minimum context<select aria-label="Auto minimum context" disabled={busy} value={policy.minimum_context} onChange={(e) => updatePolicy({ minimum_context: Number(e.target.value) })}>
        {[16384,32768,65536,131072,262144,524288,1048576].map((n) => <option key={n} value={n}>{n/1024}K</option>)}
      </select></label>
      <label><input type="checkbox" disabled={busy} checked={inherited} onChange={(e) => updatePolicy({ models: e.target.checked ? null : [...routing.models] })} />Use shared approved models</label>
      <label><input type="checkbox" aria-label="Prefer listed order" disabled={busy} checked={policy.prefer_order ?? false} onChange={(e) => updatePolicy({ prefer_order: e.target.checked })} />Prefer listed order (return to the first eligible model instead of staying on a loaded one)</label>
      <label><input type="checkbox" aria-label="Allow request temperature" disabled={busy} checked={policy.allow_request_temperature ?? false} onChange={(e) => updatePolicy({ allow_request_temperature: e.target.checked })} />Allow request temperature (otherwise each model's default is used)</label>
      <label><input type="checkbox" aria-label="Follow machine pins" disabled={busy} checked={policy.follow_pins ?? true} onChange={(e) => updatePolicy({ follow_pins: e.target.checked })} />Follow machine pins (off: always use the models listed here)</label>
      {policy.allow_request_temperature && <label>Default temperature<input type="number" aria-label="Default temperature" min={0} max={2} step={0.05} disabled={busy}
        defaultValue={policy.temperature ?? ""} placeholder="model default" key={`${scope}-${policy.temperature ?? ""}`}
        onBlur={(e) => { const raw = e.target.value.trim(); const value = raw === "" ? null : Math.min(2, Math.max(0, Number(raw)));
          if (value === null || Number.isFinite(value)) { if (value !== (policy.temperature ?? null)) void updatePolicy({ temperature: value }); } }} /></label>}
      <label><input type="checkbox" aria-label="One request at a time" disabled={busy} checked={policy.max_concurrent === 1} onChange={(e) => updatePolicy({ max_concurrent: e.target.checked ? 1 : null })} />One request at a time (later requests wait for the running one, up to 10 minutes)</label>
    </>}
    <ol className="auto-approved-list">
      {models.map((entry, index) => <li key={entry.model}>
        <span>{catalog.find((m) => m.id === entry.model)?.label ?? entry.model}</span>
        <div>
          <label><input type="checkbox" checked={entry.tools} disabled={busy || inherited} onChange={(e) => updateModels(models.map((m, i) => i === index ? { ...m, tools: e.target.checked } : m))} />Tools tested</label>
          <button aria-label={`Move ${entry.model} up`} disabled={busy || inherited || index === 0} onClick={() => { const copy = [...models]; [copy[index-1],copy[index]] = [copy[index],copy[index-1]]; void updateModels(copy); }}>↑</button>
          <button aria-label={`Remove ${entry.model}`} disabled={busy || inherited} onClick={() => updateModels(models.filter((_, i) => i !== index))}>Remove</button>
        </div>
      </li>)}
    </ol>
    {!models.length && <p>No models approved. Auto will return a clear unavailable error.</p>}
    <label>Add approved model<select aria-label="Add approved model" value="" disabled={busy || inherited} onChange={(e) => { if (e.target.value) void updateModels([...models, { model: e.target.value, tools: false }]); }}>
      <option value="">Choose machine and model…</option>{available.map((m) => <option key={m.id} value={m.id}>{m.label}</option>)}
    </select></label>
    <small>Approve tools only for models you have tested. Unknown context sizes are excluded. Set the minimum context at least as high as your harness context setting.</small>
    {fleet?.hosts.find((h) => h.id === fleet.local_host_id)?.models.some((m) => m.priority === "background") &&
      <p>Profiles marked priority: background in runtime metadata also yield automatically. Edit their source metadata to remove that designation.</p>}
    <fieldset><legend>Reclaimable background models on this machine</legend>
      <small>Interactive Auto requests allow 90 seconds to drain, then cancel remaining background work. Background requests receive 503 until the foreground model unloads. An idle foreground model is released after background work has waited 3 minutes. Configure each serving machine separately.</small>
      {catalog.filter((m) => m.id.startsWith(`${fleet?.local_host_id}/`)).map((m) => <label key={m.id}>
        <input type="checkbox" aria-label={`Allow reclaim ${m.id}`} disabled={busy} checked={reclaimable.includes(m.id)}
          onChange={(e) => commit({ ...routing, reclaimable_models: e.target.checked
            ? [...reclaimable, m.id] : reclaimable.filter((id) => id !== m.id) })} />{m.label}
      </label>)}
    </fieldset>
    {message && <p role="status">{message}</p>}
  </section>;
}
