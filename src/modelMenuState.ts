import type { HostStatus, ModelProfile } from "./fleet";

export interface ModelOptionState {
  loaded: boolean;
  cachedLoaded: boolean;
  /** This is the machine's manual-mode model. */
  selected: boolean;
  disabled: boolean;
}

export function getModelOptionState(
  online: boolean,
  modelId: string,
  loadedModelId: string | null,
  selectedModelId: string | null | undefined,
): ModelOptionState {
  const matchesLoadedModel = loadedModelId === modelId;
  return {
    loaded: online && matchesLoadedModel,
    cachedLoaded: !online && matchesLoadedModel,
    selected: selectedModelId === modelId,
    disabled: !online,
  };
}

/**
 * The model a Manual harness gets on this machine: its pin, then its selection, or,
 * when the machine reports none, the harness's saved profile on that machine.
 * Mirrors the proxy's resolution so the menu shows what requests will use.
 */
export function machineModel(
  host: HostStatus,
  savedRoute: string | null,
  usable: (model: ModelProfile) => boolean = () => true,
): ModelProfile | null {
  const find = (id: string | null | undefined) =>
    host.models.find((model) => model.id === id && usable(model)) ?? null;
  const [savedHost, savedModel] = savedRoute?.split("/", 2) ?? [];
  return find(host.pinned_model_id) ?? find(host.selected_model_id) ?? (savedHost === host.id ? find(savedModel) : null);
}

/** First peer protocol level that saves a pinned model. */
const PIN_ROUTING_VERSION = 8;

/** The chat models a machine can be pinned to; empty when it cannot save a pin. */
export function pinnableModels(host: HostStatus): ModelProfile[] {
  if ((host.routing_version ?? 0) < PIN_ROUTING_VERSION) return [];
  const pool = (model: ModelProfile) => model.resource_pool || "default";
  return host.models.filter((model) =>
    model.kind === "text" && model.capabilities.includes("chat") && pool(model) === "default" &&
    !host.reclaim?.models.includes(model.id));
}

/** Other Manual harnesses whose route names this machine. */
export function manualSharers(
  machineId: string,
  harnesses: { name: string; savedRoute: string | null; auto: boolean }[],
): string[] {
  return harnesses
    .filter((harness) => !harness.auto && harness.savedRoute?.startsWith(`${machineId}/`))
    .map((harness) => harness.name);
}

interface OffsetNode {
  offsetParent: unknown;
  offsetTop: number;
  parentElement?: unknown;
}

function isOffsetNode(value: unknown): value is OffsetNode {
  return Boolean(
    value &&
      typeof value === "object" &&
      "offsetTop" in value &&
      typeof value.offsetTop === "number" &&
      "offsetParent" in value,
  );
}

/** Returns layout Y without CSS transforms applied by the opening animation. */
export function layoutOffsetTop(element: OffsetNode): number {
  let top = 0;
  let current: unknown = element;
  while (isOffsetNode(current)) {
    top += current.offsetTop;
    current = current.offsetParent;
  }
  current = element.parentElement;
  while (current && typeof current === "object") {
    if ("scrollTop" in current && typeof current.scrollTop === "number") {
      top -= current.scrollTop;
    }
    current = "parentElement" in current ? current.parentElement : null;
  }
  return top;
}

export async function dispatchTrayAction(
  action: string,
  emitAction: (action: string) => Promise<void>,
  hideMenus: () => Promise<void>,
): Promise<void> {
  await emitAction(action);
  await hideMenus();
}
