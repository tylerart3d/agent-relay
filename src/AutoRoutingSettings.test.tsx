// @vitest-environment jsdom
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, expect, it, vi } from "vitest";
import { AutoRoutingSettings } from "./AutoRoutingSettings";
import type { RoutingConfig } from "./routing";
import { testFleet } from "./uiTestFixtures";
afterEach(cleanup);

// Mirrors useRouting: a successful save becomes the new saved routing.
function Harness({ initial, save }: { initial: RoutingConfig; save: (next: RoutingConfig) => Promise<void> }) {
  const [routing, setRouting] = useState(initial);
  return <AutoRoutingSettings fleet={testFleet()} routing={routing}
    save={async (next) => { await save(next); setRouting(next); }} />;
}

it("saves each change immediately without changing other clients", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {} }} save={save} />);
  expect(screen.queryByRole("button", { name: "Save routing" })).toBeNull();
  await user.selectOptions(screen.getByLabelText("Add approved model"), "m1-pro/m1-running");
  await user.click(screen.getByLabelText("Tools tested"));
  await user.selectOptions(screen.getByLabelText("Routing policy"), "hermes");
  await user.selectOptions(screen.getByLabelText("Auto minimum context"), "131072");
  expect(save).toHaveBeenLastCalledWith({ models: [{model: "m1-pro/m1-running", tools: true}], clients: {
    hermes: { mode: "pinned", models: null, minimum_context: 131072 },
  }});
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  await user.click(screen.getByLabelText("Use shared approved models"));
  await user.click(screen.getByRole("button", { name: "Remove m1-pro/m1-running" }));
  expect(save.mock.lastCall?.[0].clients.hermes.minimum_context).toBe(131072);
  expect(save.mock.lastCall?.[0].clients.openbot.models).toEqual([]);
  expect(save.mock.lastCall?.[0].models).toEqual([{model: "m1-pro/m1-running", tools: true}]);
});

it("shows a harness's mode but leaves switching it to the harness row", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  const initial: RoutingConfig = { models: [], clients: { openbot: { mode: "auto", models: null, minimum_context: 65536 } } };
  render(<Harness initial={initial} save={save} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  expect(screen.getByText(/This harness uses Auto\./)).toBeTruthy();
  expect(screen.queryByLabelText("Routing mode")).toBeNull();
  expect(save).not.toHaveBeenCalled();
});

it("saves preferred order for one client only", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {} }} save={save} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  await user.click(screen.getByLabelText("Prefer listed order"));
  expect(save.mock.lastCall?.[0].clients).toEqual({
    openbot: { mode: "pinned", models: null, minimum_context: 65536, prefer_order: true },
  });
});

it("adds a model name with its own list and removes it", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {} }} save={save} />);
  const add = screen.getByRole("button", { name: "Add name" }) as HTMLButtonElement;
  await user.type(screen.getByLabelText("New model name"), "Bad Name");
  expect(add.disabled).toBe(true);
  await user.clear(screen.getByLabelText("New model name"));
  await user.type(screen.getByLabelText("New model name"), "coder");
  await user.click(add);
  await user.selectOptions(screen.getByLabelText("Add approved model"), "m1-pro/m1-running");
  expect(save).toHaveBeenLastCalledWith({ models: [], clients: {},
    model_groups: { coder: [{ model: "m1-pro/m1-running", tools: false }] } });
  await user.click(screen.getByRole("button", { name: "Remove name coder" }));
  expect(save.mock.lastCall?.[0].model_groups).toEqual({});
});

it("lets one client ignore pins and changes the pin order", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {} }} save={save} />);
  await user.click(screen.getByLabelText("Pinned machines first"));
  expect(save.mock.lastCall?.[0].pins_first).toBe(false);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  await user.click(screen.getByLabelText("Follow machine pins"));
  expect(save.mock.lastCall?.[0].clients.openbot.follow_pins).toBe(false);
});

it("limits one client to one request at a time and can clear the limit", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {} }} save={save} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  await user.click(screen.getByLabelText("One request at a time"));
  expect(save.mock.lastCall?.[0].clients.openbot.max_concurrent).toBe(1);
  await user.click(screen.getByLabelText("One request at a time"));
  expect(save.mock.lastCall?.[0].clients.openbot.max_concurrent).toBeNull();
});

it("builds each change from the latest saved routing, not a stale copy", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  const { rerender } = render(<AutoRoutingSettings fleet={testFleet()} routing={{ models: [], clients: {} }} save={save} />);
  // Another window pins OpenBot; the open panel then edits Hermes.
  rerender(<AutoRoutingSettings fleet={testFleet()} save={save}
    routing={{ models: [], clients: { openbot: { mode: "pinned", models: null, minimum_context: 65536 } } }} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "hermes");
  await user.selectOptions(screen.getByLabelText("Auto minimum context"), "131072");
  expect(save.mock.lastCall?.[0].clients.openbot.mode).toBe("pinned");
});

it("reports a rejected save instead of claiming the policy changed", async () => {
  const save = vi.fn().mockRejectedValue(new Error("Unable to save settings"));
  const user = userEvent.setup();
  render(<AutoRoutingSettings fleet={testFleet()} routing={{models:[],clients:{}}} save={save} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "openbot");
  await user.selectOptions(screen.getByLabelText("Auto minimum context"), "131072");
  expect((await screen.findByRole("status")).textContent).toContain("Unable to save settings");
});

it("makes reclamation opt-in and edits only local profiles without changing client routes", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{models: [], clients: {}, reclaimable_models: ["m1-pro/old-background"]}} save={save} />);
  expect(screen.queryByLabelText("Allow reclaim workstation/workstation-1")).toBeNull();
  const checks = screen.getAllByRole("checkbox", {name: /^Allow reclaim/});
  expect(checks.length).toBeGreaterThan(0);
  await user.click(checks[0]);
  expect(save.mock.lastCall?.[0].reclaimable_models).toHaveLength(2);
  expect(save.mock.lastCall?.[0].clients).toEqual({});
  await waitFor(() => expect((checks[0] as HTMLInputElement).disabled).toBe(false));
  await user.click(checks[0]);
  expect(save.mock.lastCall?.[0].reclaimable_models).toEqual(["m1-pro/old-background"]);
});

it("lists clients defined in fleet.json after the built-in harnesses", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {
    recall_ocr: { mode: "auto", models: [{ model: "m1-pro/m1-running", tools: false }], minimum_context: 65536 },
  } }} save={save} />);
  const options = Array.from((screen.getByLabelText("Routing policy") as HTMLSelectElement).options).map((o) => o.value);
  expect(options[options.length - 1]).toBe("recall_ocr");
  expect(options.indexOf("vscode")).toBeLessThan(options.indexOf("recall_ocr"));
  await user.selectOptions(screen.getByLabelText("Routing policy"), "recall_ocr");
  expect(screen.getByRole("option", { name: "recall ocr (fleet.json)" })).toBeTruthy();
  await user.selectOptions(screen.getByLabelText("Auto minimum context"), "131072");
  expect(save.mock.lastCall?.[0].clients.recall_ocr).toEqual({
    mode: "auto", models: [{ model: "m1-pro/m1-running", tools: false }], minimum_context: 131072,
  });
});

it("saves a list's request-temperature switch and default", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const user = userEvent.setup();
  render(<Harness initial={{ models: [], clients: {
    recall_text: { mode: "auto", models: [], minimum_context: 65536 },
  } }} save={save} />);
  await user.selectOptions(screen.getByLabelText("Routing policy"), "recall_text");
  expect(screen.queryByLabelText("Default temperature")).toBeNull();
  await user.click(screen.getByLabelText("Allow request temperature"));
  expect(save.mock.lastCall?.[0].clients.recall_text.allow_request_temperature).toBe(true);
  const field = screen.getByLabelText("Default temperature");
  await user.type(field, "0.2");
  await user.tab();
  await waitFor(() => expect(save.mock.lastCall?.[0].clients.recall_text.temperature).toBe(0.2));
  expect(save.mock.lastCall?.[0].clients.recall_text.allow_request_temperature).toBe(true);
});
