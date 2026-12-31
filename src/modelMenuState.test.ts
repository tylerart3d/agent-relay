import { describe, expect, it } from "vitest";
import {
  dispatchTrayAction,
  getModelOptionState,
  layoutOffsetTop,
  machineModel,
  manualSharers,
} from "./modelMenuState";
import type { HostStatus, ModelProfile } from "./fleet";

const profile = (id: string, extra: Partial<ModelProfile> = {}) =>
  ({ id, display_name: id, kind: "text", capabilities: ["chat"], ...extra }) as ModelProfile;
const machine = (selected: string | null, ids = ["qwen", "chandra"]) =>
  ({ id: "workstation", models: ids.map((id) => profile(id)), selected_model_id: selected }) as HostStatus;

describe("machineModel", () => {
  it("uses the machine's selection over the harness's saved profile", () => {
    expect(machineModel(machine("chandra"), "workstation/qwen")?.id).toBe("chandra");
  });

  it("uses the machine's pin over its selection", () => {
    expect(machineModel({ ...machine("chandra"), pinned_model_id: "qwen" }, null)?.id).toBe("qwen");
  });

  it("falls back to the saved profile when the machine reports no selection", () => {
    expect(machineModel(machine(null), "workstation/qwen")?.id).toBe("qwen");
    expect(machineModel(machine(null), "m1-pro/qwen")).toBeNull();
  });

  it("ignores a selection the harness cannot use or the machine no longer has", () => {
    const chatOnly = (model: ModelProfile) => model.id !== "chandra";
    expect(machineModel(machine("chandra"), "workstation/qwen", chatOnly)?.id).toBe("qwen");
    expect(machineModel(machine("renamed"), null)).toBeNull();
  });
});

describe("manualSharers", () => {
  it("lists only other Manual harnesses on the same machine", () => {
    expect(
      manualSharers("workstation", [
        { name: "Hermes", savedRoute: "workstation/qwen", auto: false },
        { name: "OpenBot", savedRoute: "workstation/qwen", auto: true },
        { name: "Pi", savedRoute: "m1-pro/qwen", auto: false },
        { name: "Codex", savedRoute: null, auto: false },
      ]),
    ).toEqual(["Hermes"]);
  });
});

describe("getModelOptionState", () => {
  it("marks the machine's selected model independently from the running model", () => {
    expect(getModelOptionState(true, "qwen", "chandra", "qwen")).toEqual({
      loaded: false,
      cachedLoaded: false,
      selected: true,
      disabled: false,
    });
  });

  it("disables every model on an offline host", () => {
    expect(getModelOptionState(false, "qwen", "qwen", null)).toEqual({
      loaded: false,
      cachedLoaded: true,
      selected: false,
      disabled: true,
    });
  });

  it("measures an anchor from layout offsets instead of transformed bounds", () => {
    const root = { offsetTop: 4, offsetParent: null };
    const scrollPane = { parentElement: null, scrollTop: 20 };
    const section = { offsetTop: 42, offsetParent: root, parentElement: scrollPane };
    const button = { offsetTop: 7, offsetParent: section, parentElement: section };

    expect(layoutOffsetTop(button)).toBe(33);
  });

  it("emits the action before hiding the submenu webview", async () => {
    const calls: string[] = [];

    await dispatchTrayAction(
      "load_model::workstation::qwen",
      async (action) => {
        calls.push(`emit:${action}`);
      },
      async () => {
        calls.push("hide");
      },
    );

    expect(calls).toEqual(["emit:load_model::workstation::qwen", "hide"]);
  });
});
