import { AutoRoutingSettings } from "./AutoRoutingSettings";
import { effortLabel } from "./inference";
import { canonicalClient, useRouting } from "./routing";
import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import "./App.css";
import type { ControlOutcome, FleetSnapshot, HarnessStatus } from "./fleet";
import { measureMenuHeight } from "./menuSizing";
import { useNotice } from "./notices";
import { layoutOffsetTop } from "./modelMenuState";
import { fleetHealth, hostMemory, hostSummary, qualifiedName } from "./trayText";
import {
  applyTheme,
  type AppSettings,
  type HarnessId,
  type HarnessSetupStatus,
  type ThemePreference,
  useAppSettings,
} from "./settings";

export { hostSummary } from "./trayText";

type CliClient = "opencode_cli" | "hermes_cli" | "codex" | "claude_code" | "pi" | "copilot";
type RouteClient = "opencode" | "hermes" | "openbot" | "vscode";

const HARNESS_LABELS: Array<{ id: HarnessId; label: string }> = [
  { id: "opencode", label: "OpenCode" },
  { id: "opencode_cli", label: "OpenCode CLI" },
  { id: "codex", label: "Codex CLI" },
  { id: "openbot", label: "OpenBot" },
  { id: "claude_code", label: "Claude Code" },
  { id: "copilot", label: "Copilot" },
  { id: "vscode", label: "VS Code" },
  { id: "pi", label: "Pi" },
  { id: "hermes", label: "Hermes" },
  { id: "hermes_cli", label: "Hermes CLI" },
];

const ROUTES: Array<{ client: RouteClient; label: string }> = [
  { client: "opencode", label: "OpenCode" },
  { client: "hermes", label: "Hermes" },
  { client: "openbot", label: "OpenBot" },
  { client: "vscode", label: "VS Code" },
];

const LAUNCHERS: Array<{ client: CliClient; label: string; state: keyof FleetSnapshot }> = [
  { client: "opencode_cli", label: "OpenCode CLI", state: "opencode" },
  { client: "hermes_cli", label: "Hermes CLI", state: "hermes_cli" },
  { client: "codex", label: "Codex CLI", state: "codex" },
  { client: "claude_code", label: "Claude Code", state: "claude_code" },
  { client: "copilot", label: "Copilot CLI", state: "copilot" },
  { client: "pi", label: "Pi CLI", state: "pi" },
];

/** One line per harness: the row opens its model menu; ▶ launches with the current choice. */
function HarnessRow({
  chip,
  error,
  label,
  launches,
  state,
  unavailable,
  onChoose,
}: {
  chip: string;
  error?: string | null;
  label: string;
  launches: boolean;
  state: string;
  unavailable: boolean;
  onChoose: (anchor: HTMLElement) => void;
}) {
  return (
    <div className={`tray-harness ${state} ${unavailable ? "unavailable" : ""}`} title={error ?? undefined}>
      <button
        aria-label={launches ? `Launch ${label}: ${chip}` : `${label}: ${chip}`}
        className="tray-harness-open"
        onClick={(event) => onChoose(event.currentTarget)}
      >
        <span>{label}</span>
        <small className="tray-chip">{chip}</small>
        <span className="chevron" aria-hidden="true">›</span>
      </button>
    </div>
  );
}
export function TrayMenu() {
  const autoRouting = useRouting();
  const [routingOpen, setRoutingOpen] = useState(false);
  const [availabilityBusy, setAvailabilityBusy] = useState<string | null>(null);
  const { settings, setSettings, settingsLoadError } = useAppSettings();
  const [fleet, setFleet] = useState<FleetSnapshot | null>(null);
  const [snapshotError, setSnapshotError] = useState<string | null>(null);
  const [selectedHost, setSelectedHost] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsBusy, setSettingsBusy] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);
  const [harnessSetupOpen, setHarnessSetupOpen] = useState(false);
  const [harnessSetupHost, setHarnessSetupHost] = useState<string | null>(null);
  const [harnessSetupStatuses, setHarnessSetupStatuses] = useState<HarnessSetupStatus[]>([]);
  const [harnessSetupBusy, setHarnessSetupBusy] = useState<string | null>(null);
  const [harnessSetupError, setHarnessSetupError] = useState<string | null>(null);
  const [launchError, setLaunchError] = useState<string | null>(null);
  // Errors open beside the popup in their own window instead of reflowing it.
  useNotice("fleet-status", "Fleet status", snapshotError);
  useNotice("tray.settings-load", "Settings unavailable; retrying", settingsLoadError);
  useNotice("tray.settings", "Settings", settingsError);
  useNotice("tray.harness-setup", "Harness setup", harnessSetupError);
  useNotice("tray.routing", "Auto routing", autoRouting.error);
  useNotice("tray.launch", "Action failed", launchError);
  const [menuPhase, setMenuPhase] = useState<"open" | "opening" | "closing">("open");
  const [menuOrigin, setMenuOrigin] = useState<"top-right" | "bottom-right">(
    "bottom-right",
  );
  const shellRef = useRef<HTMLElement>(null);
  const lastHeight = useRef(0);
  const animationTimer = useRef<number | null>(null);
  const snapshotRequest = useRef(0);
  const snapshotMounted = useRef(true);
  const submenuRequest = useRef(Date.now());
  const menuEpoch = useRef<number | null>(null);

  const readSnapshot = useCallback(async () => {
    const request = ++snapshotRequest.current;
    try {
      const next = await invoke<FleetSnapshot>("get_fleet_snapshot");
      if (snapshotMounted.current && request === snapshotRequest.current) {
        setFleet(next);
        setSnapshotError(null);
      }
      return next;
    } catch (reason) {
      if (snapshotMounted.current && request === snapshotRequest.current) {
        setSnapshotError(String(reason));
      }
      return null;
    }
  }, []);



  const readHarnessSetupStatuses = useCallback(async (hostId: string) => {
    setHarnessSetupBusy("refresh");
    try {
      const statuses = await invoke<HarnessSetupStatus[]>("get_harness_setup_statuses", {
        hostId,
      });
      setHarnessSetupStatuses(statuses);
      setHarnessSetupError(null);
    } catch (reason) {
      setHarnessSetupStatuses([]);
      setHarnessSetupError(String(reason));
    } finally {
      setHarnessSetupBusy(null);
    }
  }, []);

  const configureHarness = useCallback(
    async (harness: HarnessId) => {
      if (!harnessSetupHost || harnessSetupBusy) return;
      setHarnessSetupBusy(harness);
      try {
        await invoke<HarnessSetupStatus>("configure_fleet_harness", {
          hostId: harnessSetupHost,
          harness,
        });
        await readHarnessSetupStatuses(harnessSetupHost);
        await readSnapshot();
        setHarnessSetupError(null);
      } catch (reason) {
        setHarnessSetupError(String(reason));
      } finally {
        setHarnessSetupBusy(null);
      }
    },
    [harnessSetupBusy, harnessSetupHost, readHarnessSetupStatuses, readSnapshot],
  );

  useEffect(() => {
    if (!fleet || harnessSetupHost) return;
    setHarnessSetupHost(fleet.local_host_id);
  }, [fleet, harnessSetupHost]);

  useEffect(() => {
    if (settingsOpen && harnessSetupOpen && harnessSetupHost) {
      void readHarnessSetupStatuses(harnessSetupHost);
    }
  }, [harnessSetupHost, harnessSetupOpen, readHarnessSetupStatuses, settingsOpen]);

  useEffect(() => {
    if (!settings) return;
  }, [settings]);

  const dispatch = useCallback(async (action: string) => {
    await emit("tray-action", action);
    await invoke("hide_tray_menus");
  }, []);

  const openStatus = useCallback(async () => {
    await invoke("hide_tray_menus");
    await invoke("show_status_window");
  }, []);

  const quit = useCallback(async () => {
    try {
      const outcome = await invoke<ControlOutcome | null>("quit_app", { force: false });
      if (outcome?.state !== "conflict") return;
      const accepted = window.confirm(
        `Agent Relay has ${outcome.active_requests} active request(s). ` +
          "Cancel them, stop the local service, and quit?",
      );
      if (!accepted) return;
      try {
        await invoke("quit_app", { force: true });
      } catch {
        // A successful forced exit can close the IPC channel before it replies.
      }
    } catch (reason) {
      setLaunchError(`Unable to quit Agent Relay: ${String(reason)}`);
    }
  }, []);

  const selectTheme = useCallback(
    async (theme: ThemePreference) => {
      if (!settings || settingsBusy || settings.theme === theme) return;
      applyTheme(theme);
      setSettings((current) => (current ? { ...current, theme } : current));
      setSettingsBusy(true);
      try {
        setSettings(await invoke<AppSettings>("set_theme", { theme }));
        setSettingsError(null);
      } catch (reason) {
        setSettingsError(String(reason));
        applyTheme(settings.theme);
        setSettings(settings);
      } finally {
        setSettingsBusy(false);
      }
    },
    [setSettings, settings, settingsBusy],
  );

  const toggleStartup = useCallback(async () => {
    if (!settings || settingsBusy) return;
    const enabled = !settings.run_on_startup;
    setSettingsBusy(true);
    try {
      const actual = await invoke<boolean>("set_run_on_startup", { enabled });
      setSettings((current) =>
        current ? { ...current, run_on_startup: actual } : current,
      );
      setSettingsError(null);
    } catch (reason) {
      setSettingsError(String(reason));
    } finally {
      setSettingsBusy(false);
    }
  }, [setSettings, settings, settingsBusy]);

  const toggleHarness = useCallback(
    async (harness: HarnessId) => {
      if (!settings || settingsBusy) return;
      const visible = !settings.harness_visibility[harness];
      setSettingsBusy(true);
      try {
        setSettings(
          await invoke<AppSettings>("set_harness_visible", { harness, visible }),
        );
        setSettingsError(null);
      } catch (reason) {
        setSettingsError(String(reason));
      } finally {
        setSettingsBusy(false);
      }
    },
    [setSettings, settings, settingsBusy],
  );

  const openConnector = useCallback(
    (
      client:
        | "hermes"
        | "hermes_cli"
        | "opencode"
        | "opencode_cli"
        | "openbot"
        | "codex"
        | "claude_code"
        | "pi"
        | "copilot"
        | "vscode",
      anchor: HTMLElement,
    ) => {
      setSelectedHost(null);
      const epoch = menuEpoch.current;
      if (epoch === null) return;
      const requestId = ++submenuRequest.current;
      void invoke("show_model_menu", {
        hostId: `connector:${client}`,
        anchorY: layoutOffsetTop(anchor),
        requestId,
        menuEpoch: epoch,
      }).catch((reason) => setLaunchError(String(reason)));
    },
    [],
  );
  useEffect(() => {
    snapshotMounted.current = true;
    void readSnapshot();
    let timer: number | undefined;
    const stopPolling = () => {
      if (timer !== undefined) window.clearInterval(timer);
      timer = undefined;
    };
    const startPolling = () => {
      stopPolling();
      timer = window.setInterval(() => {
        void readSnapshot();
      }, 2_000);
    };
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let unlistenClose: (() => void) | undefined;
    listen<{ origin: string; menu_epoch: number }>("tray-menu-opened", ({ payload }) => {
      if (animationTimer.current !== null) window.clearTimeout(animationTimer.current);
      menuEpoch.current = payload.menu_epoch;
      setMenuOrigin(payload.origin === "top-right" ? "top-right" : "bottom-right");
      setMenuPhase("opening");
      animationTimer.current = window.setTimeout(() => setMenuPhase("open"), 175);
      setSelectedHost(null);
      setSettingsOpen(false);
      setLaunchError(null);
      void readSnapshot();
      startPolling();
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    });
    listen("tray-menus-closing", stopPolling).then((cleanup) => {
      if (disposed) cleanup();
      else unlistenClose = cleanup;
    });
    return () => {
      disposed = true;
      snapshotMounted.current = false;
      snapshotRequest.current += 1;
      stopPolling();
      unlisten?.();
      unlistenClose?.();
    };
  }, [readSnapshot]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listen("tray-menus-closing", () => {
      if (animationTimer.current !== null) window.clearTimeout(animationTimer.current);
      menuEpoch.current = null;
      setMenuPhase("closing");
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    });
    return () => {
      disposed = true;
      if (animationTimer.current !== null) window.clearTimeout(animationTimer.current);
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    // llama-swap reloads changed profiles itself (--watch-config); Relay has
    // already refreshed its inventory, so just redraw. Never prompt.
    listen("llama-swap-config-changed", () => {
      void readSnapshot();
    }).then((cleanup) => {
      if (disposed) cleanup();
      else unlisten = cleanup;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [readSnapshot]);

  useEffect(() => {
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") void invoke("hide_tray_menus");
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, []);

  useLayoutEffect(() => {
    const shell = shellRef.current;
    if (!shell) return;
    const measure = () => {
      const height = measureMenuHeight(shell);
      if (height === lastHeight.current) return;
      lastHeight.current = height;
      void invoke("resize_tray_menu", { height });
    };
    const observer = new MutationObserver(measure);
    observer.observe(shell, {
      childList: true,
      characterData: true,
      subtree: true,
    });
    measure();
    return () => observer.disconnect();
  }, []);

  const anyLoaded = useMemo(
    () =>
      fleet?.hosts.some(
        (host) => host.connection !== "offline" && host.loaded_model_id !== null,
      ) ?? false,
    [fleet],
  );
  const runningModels = useMemo(() => {
    const models = new Set<string>();
    for (const host of fleet?.hosts ?? []) {
      if (host.connection === "offline" || !host.loaded_model_id) continue;
      const profile = host.models.find((model) => model.id === host.loaded_model_id);
      const servesText =
        profile?.kind === "text" &&
        profile.capabilities.some((capability) =>
          ["chat", "completions", "responses", "anthropic_messages"].includes(capability),
        );
      if (servesText) models.add(`${host.id}/${host.loaded_model_id}`);
    }
    return models;
  }, [fleet]);
  const selectedAvailable = useCallback(
    (selectedModel: string | null | undefined) =>
      !selectedModel || runningModels.has(selectedModel),
    [runningModels],
  );
  const isAuto = useCallback(
    (client: string) => autoRouting.routing.clients[canonicalClient(client)]?.mode === "auto",
    [autoRouting.routing],
  );
  // Auto status lives on the harness row instead of separate status lines.
  const routeChip = useCallback(
    (client: string, selectedModel: string | null | undefined) => {
      const routingClient = canonicalClient(client);
      // A saved thinking level is the harness's default, shown on its chip.
      const effort = autoRouting.routing.clients[routingClient]?.reasoning_effort;
      const withEffort = (chip: string) => (effort ? `${chip} · ${effortLabel(effort).toLowerCase()}` : chip);
      if (isAuto(client)) {
        const queued = autoRouting.waiting[routingClient];
        const last = autoRouting.choices[routingClient];
        return withEffort(
          queued ? `Auto · ${queued} queued` : last ? `Auto · ${qualifiedName(fleet, last)}` : "Auto",
        );
      }
      if (!selectedModel) return "Not set";
      const name = qualifiedName(fleet, selectedModel);
      return withEffort(selectedAvailable(selectedModel) ? name : `${name} · not loaded`);
    },
    [autoRouting.choices, autoRouting.routing.clients, autoRouting.waiting, fleet, isAuto, selectedAvailable],
  );
  const health = fleetHealth(fleet, snapshotError);
  // Clients defined only in fleet.json (bots, agents) beside the built-in routes.
  const configClients = Object.keys(autoRouting.routing.clients)
    .filter((id) => !ROUTES.some((r) => r.client === id) && !LAUNCHERS.some((l) => l.client === id)
      && !["opencode", "hermes", "openbot", "vscode", "codex", "claude_code", "pi", "copilot", "hermes_cli", "opencode_cli"].includes(id))
    .sort();
  const visibleRoutes = ROUTES.filter(({ client }) => settings?.harness_visibility[client] !== false);
  const visibleLaunchers = LAUNCHERS.filter(({ client }) => settings?.harness_visibility[client] !== false);
  return (
    <main
      className={`tray-shell menu-${menuPhase} origin-${menuOrigin}`}
      ref={shellRef}
    >
      <header className="tray-header">
        <div className="tray-brand">
          <span className="tray-mark" aria-hidden="true" />
          <div>
            <strong>Agent Relay <small className="tray-version">{__APP_VERSION__}</small></strong>
            <span className={`tray-health ${health.level}`} role="status">{health.text}</span>
          </div>
        </div>
        <div className="tray-header-actions">
          <button className="icon-button" aria-label="Refresh" title="Refresh" onClick={() => dispatch("refresh")}>
            ↻
          </button>
          <button
            className={`icon-button settings-button ${settingsOpen ? "active" : ""}`}
            aria-label="Settings"
            aria-expanded={settingsOpen}
            onClick={() => setSettingsOpen((open) => !open)}
          >
            ⚙
          </button>
          <button
            className="icon-button"
            aria-label="Close menu"
            onClick={() => invoke("hide_tray_menus")}
          >
            ×
          </button>
        </div>
      </header>

      {settingsOpen && (
        <section className="tray-settings" aria-label="Settings">
          <div className="setting-row theme-setting">
            <div>
              <strong>Appearance</strong>
              <span>Choose a theme for every Agent Relay window.</span>
            </div>
            <div className="theme-options" role="group" aria-label="Appearance">
              {(["system", "light", "dark"] as ThemePreference[]).map((theme) => (
                <button
                  className={settings?.theme === theme ? "active" : ""}
                  disabled={!settings || settingsBusy}
                  key={theme}
                  onClick={() => selectTheme(theme)}
                >
                  {theme[0].toUpperCase() + theme.slice(1)}
                </button>
              ))}
            </div>
          </div>
          <button
            className="setting-row startup-setting"
            disabled={!settings || settingsBusy}
            onClick={toggleStartup}
          >
            <span>
              <strong>Run on startup</strong>
              <small>Start Agent Relay and llama-swap idle when you sign in.</small>
            </span>
            <span
              className={`switch ${settings?.run_on_startup ? "on" : ""}`}
              role="switch"
              aria-checked={settings?.run_on_startup ?? false}
              aria-label="Run on startup"
            >
              <span />
            </span>
          </button>
          <div className="harness-visibility-setting">
            <div>
              <strong>Show harnesses</strong>
              <span>Choose which clients appear in the main menu.</span>
            </div>
            <div className="harness-visibility-options" role="group" aria-label="Visible harnesses">
              {HARNESS_LABELS.map(({ id, label }) => (
                <button
                  aria-pressed={settings?.harness_visibility[id] ?? true}
                  className={settings?.harness_visibility[id] === false ? "" : "active"}
                  disabled={!settings || settingsBusy}
                  key={id}
                  onClick={() => toggleHarness(id)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>
          <div className="harness-setup-setting">
            <button
              aria-expanded={harnessSetupOpen}
              className="harness-setup-toggle"
              onClick={() => setHarnessSetupOpen((open) => !open)}
            >
              <span>
                <strong>Configure harnesses</strong>
                <small>Detect and connect clients on any online machine.</small>
              </span>
              <span aria-hidden="true">{harnessSetupOpen ? "⌃" : "⌄"}</span>
            </button>
            {harnessSetupOpen && (
              <div className="harness-setup-panel">
                <label>
                  Machine
                  <select
                    aria-label="Harness setup machine"
                    disabled={!fleet || harnessSetupBusy !== null}
                    value={harnessSetupHost ?? ""}
                    onChange={(event) => setHarnessSetupHost(event.target.value)}
                  >
                    {fleet?.hosts.map((host) => (
                      <option
                        disabled={host.connection === "offline"}
                        key={host.id}
                        value={host.id}
                      >
                        {host.display_name}{host.id === fleet.local_host_id ? " (Local)" : ""}
                        {host.connection === "offline" ? " — Offline" : ""}
                      </option>
                    ))}
                  </select>
                </label>
                <div className="harness-setup-list" aria-busy={harnessSetupBusy !== null}>
                  {harnessSetupStatuses.map((status) => (
                    <div className="harness-setup-row" key={status.id} title={status.error ?? undefined}>
                      <span>
                        <strong>{status.label}</strong>
                        <small>{status.state.replace("_", " ")}</small>
                      </span>
                      <button
                        disabled={
                          status.state === "not_installed" || harnessSetupBusy !== null
                        }
                        onClick={() => configureHarness(status.id)}
                      >
                        {harnessSetupBusy === status.id
                          ? "Working…"
                          : status.state === "configured"
                            ? "Reconfigure"
                            : status.state === "needs_repair"
                              ? "Repair"
                              : status.state === "not_installed"
                                ? "Not installed"
                                : "Configure"}
                      </button>
                    </div>
                  ))}
                  {harnessSetupBusy === "refresh" && (
                    <p className="harness-setup-loading">Checking this machine…</p>
                  )}
                </div>
              </div>
            )}
          </div>
          <div className="harness-setup-setting advanced-routing-setting">
            <button
              aria-expanded={routingOpen}
              className="harness-setup-toggle"
              disabled={!autoRouting.loaded}
              onClick={() => setRoutingOpen((v) => !v)}
            >
              <span>
                <strong>Advanced routing</strong>
                <small>Approved models per client, context minimums, reclaimable models.</small>
              </span>
              <span aria-hidden="true">{routingOpen ? "⌃" : "⌄"}</span>
            </button>
            {routingOpen && <AutoRoutingSettings fleet={fleet} routing={autoRouting.routing} save={autoRouting.save} />}
          </div>
        </section>
      )}

      <section className="tray-section" aria-label="Machines">
        <h2 className="tray-section-title">
          <span>Machines</span>
          <button disabled={!anyLoaded} onClick={() => dispatch("unload_all")}>Unload all</button>
        </h2>
      <div className="tray-host-list" aria-busy={!fleet}>
        {!fleet && <p className="tray-loading">{snapshotError ? "Fleet status unavailable" : "Reading fleet…"}</p>}
        {fleet?.hosts.map((host) => {
          const localHost = host.id === fleet.local_host_id;
          return (
            <section
              className={`tray-host ${selectedHost === host.id ? "submenu-open" : ""}`}
              key={host.id}
            >
              <button
                className="tray-host-toggle"
                aria-haspopup="menu"
                aria-expanded={selectedHost === host.id}
                onClick={(event) => {
                  setSelectedHost(host.id);
                  const epoch = menuEpoch.current;
                  if (epoch === null) return;
                  const requestId = ++submenuRequest.current;
                  void invoke("show_model_menu", {
                    hostId: host.id,
                    anchorY: layoutOffsetTop(event.currentTarget),
                    requestId,
                    menuEpoch: epoch,
                  }).catch((reason) => setLaunchError(String(reason)));
                }}
              >
                <span className={`indicator ${host.connection}`} aria-hidden="true" />
                <span className="tray-host-copy">
                  <strong>
                    {host.display_name}
                    {localHost && <small>Local</small>}
                  </strong>
                  <span>{hostSummary(host)}</span>
                  {hostMemory(host) && <span className="tray-host-memory">{hostMemory(host)}</span>}
                </span>
                <span className="chevron" aria-hidden="true">
                  ›
                </span>
              </button>
              <button className="host-availability" role="switch" aria-label={`${host.display_name} serves requests`}
                aria-checked={host.available !== false}
                disabled={host.connection === "offline" || availabilityBusy !== null || (host.routing_version ?? 0) < 2}
                title="Off: this machine takes no requests, even for a pinned model. You can still load a model by hand."
                onClick={async () => {
                  setAvailabilityBusy(host.id);
                  try {
                    await invoke("set_host_availability", { hostId: host.id, available: host.available === false });
                    setFleet(await invoke<FleetSnapshot>("get_fleet_snapshot"));
                    setLaunchError(null);
                  } catch (e) { setLaunchError(String(e)); } finally { setAvailabilityBusy(null); }
                }}>{availabilityBusy === host.id ? "…" : host.available === false ? "Off" : "On"}</button>
            </section>
          );
        })}
      </div>
      </section>

      {(visibleRoutes.length > 0 || configClients.length > 0) && (
        <section className="tray-section" aria-label="Clients">
          <h2 className="tray-section-title"><span>Clients</span></h2>
          {visibleRoutes.map(({ client, label }) => {
            const status = fleet?.[client];
            return (
              <HarnessRow
                chip={routeChip(client, status?.selected_model)}
                error={status?.error}
                key={client}
                label={label}
                launches={false}
                state={status?.state ?? "pending"}
                unavailable={!isAuto(client) && Boolean(status?.selected_model) && !selectedAvailable(status?.selected_model)}
                onChoose={(anchor) => openConnector(client, anchor)}
              />
            );
          })}
          {configClients.map((client) => (
            <div className="tray-harness tray-config-client" key={client}>
              <div className="tray-harness-open" aria-label={`${client}: ${routeChip(client, null)}`}>
                <span>{client.replace(/_/g, " ")}</span>
                <small className="tray-chip">{autoRouting.choices[client] ? routeChip(client, null) : "Auto · no requests yet"}</small>
                <span aria-hidden="true" />
              </div>
            </div>
          ))}
        </section>
      )}

      {visibleLaunchers.length > 0 && (
        <section className="tray-section" aria-label="Launch">
          <h2 className="tray-section-title"><span>Launch</span></h2>
          {visibleLaunchers.map(({ client, label, state }) => {
            const status = fleet?.[state] as HarnessStatus | undefined;
            return (
              <HarnessRow
                chip={routeChip(client, status?.selected_model)}
                error={status?.error}
                key={client}
                label={label}
                launches
                state={status?.state ?? "disabled"}
                unavailable={!isAuto(client) && Boolean(status?.selected_model) && !selectedAvailable(status?.selected_model)}
                onChoose={(anchor) => openConnector(client, anchor)}
              />
            );
          })}
        </section>
      )}

      <footer className="tray-footer">
        <button onClick={openStatus}>Agent Relay status</button>
        <button className="quit-button" onClick={quit}>
          Quit
        </button>
      </footer>
    </main>
  );
}

export default TrayMenu;
