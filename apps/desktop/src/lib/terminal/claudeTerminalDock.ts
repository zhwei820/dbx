import { reactive, readonly } from "vue";
import { safeLocalStorageGet, safeLocalStorageSet } from "@/lib/backend/safeStorage";

export const CLAUDE_DOCK_MIN_HEIGHT_PX = 160;
export const CLAUDE_DOCK_MAX_VIEWPORT_RATIO = 0.8;
const HEIGHT_STORAGE_KEY = "dbx.claudeTerminalDock.height";

export interface ClaudeTerminalSession {
  /** Query tab id; also the PTY session id and the context directory name. */
  tabId: string;
  /** Bumped by restart so the view remounts with a fresh PTY. */
  generation: number;
}

const state = reactive({
  visible: false,
  maximized: false,
  sessions: [] as ClaudeTerminalSession[],
});

export function useClaudeTerminalDock() {
  return readonly(state);
}

export function restoreClaudeDockHeight(viewportHeight: number): number {
  const stored = Number(safeLocalStorageGet(HEIGHT_STORAGE_KEY));
  const fallback = Math.round(viewportHeight * 0.35);
  const height = Number.isFinite(stored) && stored > 0 ? stored : fallback;
  return Math.min(Math.max(height, CLAUDE_DOCK_MIN_HEIGHT_PX), Math.floor(viewportHeight * CLAUDE_DOCK_MAX_VIEWPORT_RATIO));
}

export function persistClaudeDockHeight(height: number) {
  safeLocalStorageSet(HEIGHT_STORAGE_KEY, String(Math.round(height)));
}

export function hasClaudeTerminalSession(tabId: string): boolean {
  return state.sessions.some((session) => session.tabId === tabId);
}

/** Shows the dock on the tab's terminal, starting one if the tab has none. */
export function openClaudeTerminal(tabId: string) {
  if (!hasClaudeTerminalSession(tabId)) state.sessions.push({ tabId, generation: 0 });
  state.visible = true;
}

export function toggleClaudeTerminal(tabId: string) {
  if (state.visible && hasClaudeTerminalSession(tabId)) state.visible = false;
  else openClaudeTerminal(tabId);
}

export function restartClaudeTerminal(tabId: string) {
  const session = state.sessions.find((candidate) => candidate.tabId === tabId);
  if (session) session.generation += 1;
}

export function closeClaudeTerminal(tabId: string) {
  state.sessions = state.sessions.filter((session) => session.tabId !== tabId);
}

export function setClaudeDockVisible(visible: boolean) {
  state.visible = visible;
}

export function setClaudeDockMaximized(maximized: boolean) {
  state.maximized = maximized;
}
