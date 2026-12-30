/**
 * UMR Gateway provider for Pi — dynamic model discovery.
 *
 * Registers the `umr-gateway` provider and refreshes its model list from the
 * UMR inference gateway's `GET /v1/models` (default loopback port 8765), so Pi
 * discovers enabled UMR models automatically instead of relying on a static
 * list in `~/.pi/agent/models.json`.
 *
 * Install: copy/symlink this file to `~/.pi/agent/extensions/umr-gateway.ts`
 * (auto-discovered on start; `/reload` picks it up in a running session).
 */

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const UMR_GATEWAY_BASE_URL = "http://127.0.0.1:8765/v1";
const UMR_GATEWAY_MODELS_URL = `${UMR_GATEWAY_BASE_URL}/models`;

interface GatewayModel {
  id?: unknown;
}

function chatModel(id: string) {
  return {
    type: "chat" as const,
    id,
    name: id,
    reasoning: true,
    input: ["text"] as ("text" | "image")[],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow: 131072,
    maxTokens: 32768,
  };
}

export default function (pi: ExtensionAPI) {
  pi.registerProvider("umr-gateway", {
    name: "UMR Gateway",
    baseUrl: UMR_GATEWAY_BASE_URL,
    apiKey: "local", // loopback gateway; no auth required
    api: "openai-completions",
    models: [],
    refreshModels: async (context) => {
      const res = await fetch(UMR_GATEWAY_MODELS_URL, { signal: context.signal });
      if (!res.ok) {
        throw new Error(`UMR gateway /v1/models returned HTTP ${res.status}`);
      }
      const data = (await res.json()) as { data?: GatewayModel[] };
      const ids = (data.data ?? [])
        .map((m) => (typeof m.id === "string" ? m.id : ""))
        .filter((id) => id.length > 0);
      return ids.map(chatModel);
    },
  });
}
