// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { testFleet, testModel, testSettings } from "./uiTestFixtures";


const testHarnessStatuses = [
  {
    id: "hermes",
    label: "Hermes",
    state: "configured",
    selected_model: "m1-pro/m1-running",
  },
  {
    id: "pi",
    label: "Pi",
    state: "detected",
  },
  {
    id: "vscode",
    label: "VS Code",
    state: "not_installed",
  },
];

const tauri = vi.hoisted(() => ({
  emit: vi.fn(),
  invoke: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => unknown>(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: tauri.invoke }));
vi.mock("@tauri-apps/api/event", () => ({
  emit: tauri.emit,
  listen: vi.fn(async (event: string, handler: (event: { payload: unknown }) => void) => {
    tauri.listeners.set(event, handler);
    return () => {
      if (tauri.listeners.get(event) === handler) tauri.listeners.delete(event);
    };
  }),
}));

import { hostSummary, TrayMenu } from "./TrayMenu";
import { fleetHealth } from "./trayText";

it("shows automatic GPU avoidance without flipping the operator switch", async () => {
  const previous = tauri.invoke.getMockImplementation()!;
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "get_fleet_snapshot") {
      const fleet = testFleet();
      fleet.hosts.find((h) => h.id === "workstation")!.gpu_activity = {
        busy: true, external_percent: 85, sampled_at_ms: Date.now(),
      };
      return fleet;
    }
    return previous(command, args);
  });
  render(<TrayMenu />);
  expect(await screen.findByText("GPU busy with another app · Auto uses other machines")).toBeTruthy();
  expect(screen.getByRole("switch", {name:"WORKSTATION used by Auto"}).getAttribute("aria-checked")).toBe("true");
  expect(tauri.invoke.mock.calls.some(([command]) => command === "set_host_availability")).toBe(false);
});

const noticeShown = (text: string | RegExp) => tauri.invoke.mock.calls.some(([command, args]) =>
  command === "set_notice" && typeof (args as { message?: unknown })?.message === "string"
    && (typeof text === "string" ? (args as { message: string }).message === text : text.test((args as { message: string }).message)));

it("turns a machine off remotely without unloading it and reports failure in a notice", async () => {
  const user = userEvent.setup();
  const fleet = testFleet();
  const previous = tauri.invoke.getMockImplementation()!;
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "get_fleet_snapshot") return structuredClone(fleet);
    if (command === "set_host_availability") {
      fleet.hosts.find((h) => h.id === "m1-pro")!.available = false;
      return;
    }
    return previous(command, args);
  });
  render(<TrayMenu />);
  const toggle = await screen.findByRole("switch", { name: "M1 Pro used by Auto" });
  await user.click(toggle);
  await waitFor(() => expect(toggle.getAttribute("aria-checked")).toBe("false"));
  expect(tauri.invoke).toHaveBeenCalledWith("set_host_availability", {hostId:"m1-pro", available:false});
  expect(tauri.invoke.mock.calls.some(([command]) => command === "unload_host")).toBe(false);
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "set_host_availability") throw new Error("Peer unreachable");
    if (command === "get_fleet_snapshot") return structuredClone(fleet);
    return previous(command, args);
  });
  await user.click(toggle);
  // The error goes to the separate notice window, not into the popup.
  await waitFor(() => expect(noticeShown("Error: Peer unreachable")).toBe(true));
  expect(screen.queryByText("Error: Peer unreachable")).toBeNull();
  expect(toggle.getAttribute("aria-checked")).toBe("false");
});

function openTrayMenu(menuEpoch = 7) {
  const listener = tauri.listeners.get("tray-menu-opened");
  if (!listener) throw new Error("tray-menu-opened listener was not registered");
  act(() => listener({ payload: { origin: "top-right", menu_epoch: menuEpoch } }));
}

beforeEach(() => {
  localStorage.clear();
  tauri.emit.mockReset().mockResolvedValue(undefined);
  tauri.invoke.mockReset().mockImplementation(async (command: string, args?: unknown) => {
    if (command === "get_app_settings") return structuredClone(testSettings);
    if (command === "get_fleet_snapshot") return testFleet();
    if (command === "get_harness_setup_statuses") return structuredClone(testHarnessStatuses);
    if (command === "configure_fleet_harness") return structuredClone(testHarnessStatuses[1]);
    if (command === "set_theme") return { ...structuredClone(testSettings), theme: "light" };
    if (command === "set_run_on_startup") return true;
    if (command === "set_harness_visible") {
      const { harness, visible } = args as { harness: keyof typeof testSettings.harness_visibility; visible: boolean };
      const next = structuredClone(testSettings);
      next.harness_visibility[harness] = visible;
      return next;
    }
    return undefined;
  });
  tauri.listeners.clear();
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: vi.fn(() => ({
      matches: false,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })),
  });
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      disconnect() {}
    },
  );
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("TrayMenu controls", () => {
  it("refreshes after a profile change without prompting or restarting llama-swap", async () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const alert = vi.spyOn(window, "alert").mockImplementation(() => undefined);
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "get_app_settings") return structuredClone(testSettings);
      if (command === "get_fleet_snapshot") return testFleet();
      if (command === "get_channel_routes") return [];
      if (command === "get_channel_adapters") return [];
      return undefined;
    });
    render(<TrayMenu />);
    await waitFor(() => expect(tauri.listeners.has("llama-swap-config-changed")).toBe(true));
    const snapshots = () => tauri.invoke.mock.calls.filter(([command]) => command === "get_fleet_snapshot").length;
    const before = snapshots();
    const listener = tauri.listeners.get("llama-swap-config-changed")!;
    await act(async () => {
      await listener({ payload: { path: "llama-swap.yaml" } });
    });

    // llama-swap reloads its own profiles (--watch-config); the menu only redraws.
    await waitFor(() => expect(snapshots()).toBeGreaterThan(before));
    expect(tauri.invoke.mock.calls.some(([command]) => command === "restart_local_llama_swap")).toBe(false);
    expect(confirm).not.toHaveBeenCalled();
    expect(alert).not.toHaveBeenCalled();
  });

  it("opens the launch menu from a launch row instead of launching", async () => {
    const fleet = testFleet();
    fleet.codex.selected_model = "m1-pro/m1-running";
    tauri.invoke.mockImplementation(async (command: string) => {
      if (command === "get_app_settings") return structuredClone(testSettings);
      if (command === "get_fleet_snapshot") return fleet;
      return undefined;
    });
    const user = userEvent.setup();
    render(<TrayMenu />);
    await screen.findByText("WORKSTATION");
    await waitFor(() => expect(tauri.listeners.has("tray-menu-opened")).toBe(true));
    openTrayMenu();

    // There is no separate play button; the row opens the launch menu.
    expect(screen.queryByRole("button", { name: "Launch Codex CLI" })).toBeNull();
    expect(screen.queryByText("▶")).toBeNull();
    await user.click(screen.getByRole("button", { name: /^Launch Codex CLI:/ }));
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith(
        "show_model_menu",
        expect.objectContaining({ hostId: "connector:codex" }),
      ),
    );
    expect(tauri.invoke).not.toHaveBeenCalledWith("launch_cli", expect.anything());
  });

  it("configures detected harnesses on the selected fleet machine", async () => {
    const user = userEvent.setup();
    render(<TrayMenu />);
    await screen.findByText("WORKSTATION");

    await user.click(screen.getByLabelText("Settings"));
    const setupToggle = screen.getByRole("button", { name: /Configure harnesses/ });
    expect(setupToggle.getAttribute("aria-expanded")).toBe("false");
    await user.click(setupToggle);

    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("get_harness_setup_statuses", {
        hostId: "m1-pro",
      }),
    );
    const machine = screen.getByLabelText("Harness setup machine");
    await user.selectOptions(machine, "workstation");
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("get_harness_setup_statuses", {
        hostId: "workstation",
      }),
    );

    await user.click(screen.getByRole("button", { name: "Configure" }));
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("configure_fleet_harness", {
        hostId: "workstation",
        harness: "pi",
      }),
    );
    expect(
      (screen.getByRole("button", { name: "Not installed" }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });

  it("routes close, status, and quit controls", async () => {
    const user = userEvent.setup();
    render(<TrayMenu />);
    await screen.findByText("WORKSTATION");

    await user.click(screen.getByRole("button", { name: "Agent Relay status" }));
    await waitFor(() => expect(tauri.invoke).toHaveBeenCalledWith("show_status_window"));
    await user.click(screen.getByLabelText("Close menu"));
    await waitFor(() => expect(tauri.invoke).toHaveBeenCalledWith("hide_tray_menus"));
    await user.click(screen.getByRole("button", { name: "Quit" }));
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("quit_app", { force: false }),
    );
  });

  it("requires confirmation before quitting with active requests and closes from Escape", async () => {
    tauri.invoke.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "get_app_settings") return structuredClone(testSettings);
      if (command === "get_fleet_snapshot") return testFleet();
      if (command === "quit_app" && !(args as { force?: boolean })?.force) {
        return {
          state: "conflict",
          host_id: "workstation",
          active_requests: 2,
          loaded_model_id: "workstation-1",
          message: "busy",
        };
      }
      return undefined;
    });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const user = userEvent.setup();
    render(<TrayMenu />);
    await screen.findByText("WORKSTATION");

    await user.click(screen.getByRole("button", { name: "Quit" }));
    expect(confirm).toHaveBeenCalledOnce();
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("quit_app", { force: true }),
    );
    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(tauri.invoke).toHaveBeenCalledWith("hide_tray_menus"));
  });
});

  it("opens every host and connector submenu with the current tray epoch", async () => {
    const user = userEvent.setup();
    render(<TrayMenu />);
    expect(await screen.findByText(/^\d+\.\d+\.\d+$/)).toBeTruthy();
    await screen.findByText("WORKSTATION");
    await waitFor(() => expect(tauri.listeners.has("tray-menu-opened")).toBe(true));
    openTrayMenu(19);

    const controls: Array<[HTMLElement, string]> = [
      [screen.getByText("M1 Pro").closest("button")!, "m1-pro"],
      [screen.getByText("WORKSTATION").closest("button")!, "workstation"],
      [screen.getByText("Air-M4").closest("button")!, "air-m4"],
      [screen.getByRole("button", { name: /^OpenCode:/ }), "connector:opencode"],
      [screen.getByRole("button", { name: /^Launch OpenCode CLI:/ }), "connector:opencode_cli"],
      [screen.getByRole("button", { name: /^Launch Codex CLI:/ }), "connector:codex"],
      [screen.getByRole("button", { name: /^Launch Claude Code:/ }), "connector:claude_code"],
      [screen.getByRole("button", { name: /^Launch Copilot CLI:/ }), "connector:copilot"],
      [screen.getByRole("button", { name: /^VS Code:/ }), "connector:vscode"],
      [screen.getByRole("button", { name: /^Launch Pi CLI:/ }), "connector:pi"],
      [screen.getByRole("button", { name: /^Hermes:/ }), "connector:hermes"],
      [screen.getByRole("button", { name: /^OpenBot:/ }), "connector:openbot"],
      [screen.getByRole("button", { name: /^Launch Hermes CLI:/ }), "connector:hermes_cli"],
    ];

    for (const [control, hostId] of controls) {
      await user.click(control);
      await waitFor(() =>
        expect(tauri.invoke).toHaveBeenCalledWith(
          "show_model_menu",
          expect.objectContaining({ hostId, menuEpoch: 19 }),
        ),
      );
    }
  });
  it("routes global actions and settings controls", async () => {
    const user = userEvent.setup();
    render(<TrayMenu />);
    await screen.findByText("WORKSTATION");

    await user.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => expect(tauri.emit).toHaveBeenCalledWith("tray-action", "refresh"));
    expect(tauri.invoke).toHaveBeenCalledWith("hide_tray_menus");
    await user.click(screen.getByRole("button", { name: "Unload all" }));
    await waitFor(() => expect(tauri.emit).toHaveBeenCalledWith("tray-action", "unload_all"));

    await user.click(screen.getByLabelText("Settings"));
    const appearance = screen.getByRole("group", { name: "Appearance" });
    await user.click(within(appearance).getByRole("button", { name: "Light" }));
    await waitFor(() => expect(tauri.invoke).toHaveBeenCalledWith("set_theme", { theme: "light" }));

    await user.click(screen.getByRole("button", { name: /Run on startup/ }));
    await waitFor(() =>
      expect(tauri.invoke).toHaveBeenCalledWith("set_run_on_startup", { enabled: true }),
    );

  });


it("shows truthful Auto queue counts without changing a selected route", async () => {
  const previous = tauri.invoke.getMockImplementation()!;
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "get_routing_config") return { models:[], clients:{hermes:{mode:"auto",models:null,minimum_context:65536}} };
    if (command === "get_routing_waiting") return {hermes:2};
    return previous(command, args);
  });
  render(<TrayMenu />);
  expect(await screen.findByText("Auto · 2 queued")).toBeTruthy();
  expect(tauri.invoke.mock.calls.some(([command]) => command === "set_routing_config")).toBe(false);
});

it("shows a harness's saved thinking level on its chip", async () => {
  const previous = tauri.invoke.getMockImplementation()!;
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "get_routing_config") {
      return { models:[], clients:{hermes:{mode:"auto",models:null,minimum_context:65536,reasoning_effort:"medium"}} };
    }
    if (command === "get_routing_waiting") return {hermes:2};
    return previous(command, args);
  });
  render(<TrayMenu />);
  expect(await screen.findByText("Auto · 2 queued · medium")).toBeTruthy();
});

describe("hostSummary", () => {
  it("names every running model, side models too, and the hold time", () => {
    const host = testFleet().hosts[1];
    const held = { ...host, reclaim: { models: ["ocr"], target: null, active_requests: 0, reserved: true, held_until_ms: Date.now() + 600_000 } };
    const name = host.models.find((m) => m.id === host.loaded_model_id)!.display_name;
    expect(hostSummary(held)).toMatch(new RegExp(`^${name} · held until `));
    // Reserved for interactive work is not a state worth showing: the model is.
    const released = { ...held, reclaim: { ...held.reclaim, held_until_ms: undefined } };
    expect(hostSummary(released)).toBe(name);
    const side = { ...released, models: [...host.models, testModel("docling", "Granite Docling")], loaded_models: [host.loaded_model_id!, "docling"] };
    expect(hostSummary(side)).toBe(`${name} + Granite Docling`);
    expect(hostSummary({ ...side, available: false })).toBe(`${name} + Granite Docling · off for Auto`);
    expect(hostSummary({ ...side, available: false, loaded_models: [], loaded_model_id: null })).toBe("Off for Auto");
  });
});

describe("fleetHealth", () => {
  it("says All good, names offline machines, or reports Relay itself", () => {
    const fleet = testFleet();
    expect(fleetHealth(null, "boom").text).toBe("Relay not responding");
    const healthy = { ...fleet, hosts: fleet.hosts.map((h) => ({ ...h, connection: "online" as const })) };
    expect(fleetHealth(healthy, null)).toEqual({ level: "good", text: "All good" });
    const one = { ...healthy, hosts: healthy.hosts.map((h, i) => (i === 0 ? { ...h, connection: "offline" as const } : h)) };
    expect(fleetHealth(one, null).text).toBe("1 machine offline");
  });
});

it("lists clients defined in fleet.json with where Auto last sent them, by name", async () => {
  const previous = tauri.invoke.getMockImplementation()!;
  tauri.invoke.mockImplementation(async (command, args) => {
    if (command === "get_routing_config") {
      return { models: [], clients: { recall_docling: { mode: "auto", models: [], minimum_context: 32768 } } };
    }
    if (command === "get_route_choices") return { recall_docling: "m1-pro/m1-running" };
    return previous(command, args);
  });
  render(<TrayMenu />);
  expect(await screen.findByText("recall docling")).toBeTruthy();
  const host = testFleet().hosts.find((h) => h.id === "m1-pro")!;
  const model = host.models.find((m) => m.id === "m1-running")!;
  expect(await screen.findByText(`Auto · ${host.display_name} · ${model.display_name}`)).toBeTruthy();
});