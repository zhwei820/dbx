<script setup lang="ts">
import { nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { useQueryStore } from "@/stores/queryStore";
import { useConnectionStore } from "@/stores/connectionStore";
import { buildClaudeContextFiles, CLAUDE_CONTEXT_FILE, CLAUDE_MCP_FILE, collectClaudeTabContext } from "@/lib/terminal/claudeTabContext";
import { killTerminal, resizeTerminal, spawnTerminal, writeTerminal, writeTerminalContext } from "@/lib/terminal/terminalBackend";

const props = defineProps<{ tabId: string; active: boolean }>();
const emit = defineEmits<{ contextDir: [dir: string] }>();

const { t } = useI18n();
const queryStore = useQueryStore();
const connectionStore = useConnectionStore();
const container = ref<HTMLElement | null>(null);
// Unique per mount: the previous PTY's reader thread may still be winding
// down under the old id when a restart spawns the next one.
const ptyId = `claude-${props.tabId}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
let term: Terminal | null = null;
let fit: FitAddon | null = null;
let resizeObserver: ResizeObserver | null = null;
let running = false;
let disposed = false;

function cssVar(name: string, fallback: string): string {
  const value = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  return value || fallback;
}

// Tokens use CSS Color 4 syntax (`rgb(19 20 22)`); a canvas round-trip turns
// them into a form xterm's color parser accepts.
function cssColor(name: string, fallback: string): string {
  const context = document.createElement("canvas").getContext("2d");
  if (!context) return fallback;
  context.fillStyle = fallback;
  context.fillStyle = cssVar(name, fallback);
  return context.fillStyle;
}

function theme() {
  return {
    background: cssColor("--background", "#141416"),
    foreground: cssColor("--foreground", "#d7d7db"),
    cursor: cssColor("--foreground", "#d7d7db"),
    selectionBackground: "rgba(128, 128, 128, 0.35)",
  };
}

function decodeBase64(data: string): Uint8Array {
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

function fitToContainer() {
  const element = container.value;
  if (!term || !fit || !element || element.clientWidth === 0 || element.clientHeight === 0) return;
  fit.fit();
  if (running) void resizeTerminal(ptyId, term.cols, term.rows).catch(() => {});
}

async function writeContext(): Promise<{ dir: string; hasMcp: boolean }> {
  const tab = queryStore.tabs.find((candidate) => candidate.id === props.tabId);
  if (!tab) throw new Error(t("claudeTerminal.tabMissing"));
  const connection = connectionStore.getConfig(tab.connectionId);
  if (!connection) throw new Error(t("claudeTerminal.connectionMissing"));
  const data = await collectClaudeTabContext(tab, connection);
  const dir = await writeTerminalContext(props.tabId, buildClaudeContextFiles(data));
  emit("contextDir", dir);
  return { dir, hasMcp: Boolean(data.mcp) };
}

async function start() {
  if (!term) return;
  term.writeln(`\x1b[2m${t("claudeTerminal.collecting")}\x1b[0m`);
  try {
    const { dir, hasMcp } = await writeContext();
    if (disposed) return;
    term.writeln(`\x1b[2m${t("claudeTerminal.contextWritten", { dir })}\x1b[0m`);
    const claudeCommand = hasMcp ? `claude --mcp-config ${CLAUDE_MCP_FILE}` : "claude";
    await spawnTerminal({
      sessionId: ptyId,
      cwd: dir,
      cols: term.cols,
      rows: term.rows,
      initialInput: `${claudeCommand}\r`,
      onEvent: (event) => {
        if (event.kind === "output") term?.write(decodeBase64(event.data));
        else {
          running = false;
          term?.writeln(`\r\n\x1b[2m${t("claudeTerminal.exited", { code: event.code ?? "?" })}\x1b[0m`);
        }
      },
    });
    running = !disposed;
    if (disposed) void killTerminal(ptyId);
  } catch (error) {
    term?.writeln(`\x1b[31m${error instanceof Error ? error.message : String(error)}\x1b[0m`);
  }
}

async function refreshContext() {
  await writeContext();
  // Typed but not submitted, so a half-written prompt is never sent for the user.
  if (running) await writeTerminal(ptyId, t("claudeTerminal.refreshPrompt", { file: CLAUDE_CONTEXT_FILE }));
  term?.focus();
}

defineExpose({ refreshContext, focus: () => term?.focus() });

onMounted(() => {
  if (!container.value) return;
  term = new Terminal({
    fontFamily: cssVar("--font-mono", "Menlo, monospace"),
    fontSize: 12,
    cursorBlink: true,
    scrollback: 10_000,
    theme: theme(),
  });
  fit = new FitAddon();
  term.loadAddon(fit);
  term.open(container.value);
  term.onData((data) => {
    if (running) void writeTerminal(ptyId, data).catch(() => {});
  });
  resizeObserver = new ResizeObserver(() => fitToContainer());
  resizeObserver.observe(container.value);
  fitToContainer();
  void start();
});

watch(
  () => props.active,
  async (active) => {
    if (!active) return;
    await nextTick();
    fitToContainer();
    term?.focus();
  },
  { immediate: true },
);

onBeforeUnmount(() => {
  disposed = true;
  resizeObserver?.disconnect();
  if (running) void killTerminal(ptyId).catch(() => {});
  running = false;
  term?.dispose();
  term = null;
});
</script>

<template>
  <div ref="container" class="h-full w-full overflow-hidden px-2 pt-1" data-claude-terminal-view />
</template>
