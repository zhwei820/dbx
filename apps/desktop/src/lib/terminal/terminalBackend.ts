import { Channel, invoke } from "@tauri-apps/api/core";

export type TerminalEvent = { kind: "output"; data: string } | { kind: "exit"; code: number | null };

export interface TerminalContextFile {
  name: string;
  content: string;
}

export function writeTerminalContext(sessionId: string, files: TerminalContextFile[]): Promise<string> {
  return invoke("terminal_write_context", { sessionId, files });
}

export function spawnTerminal(options: { sessionId: string; cwd?: string; cols: number; rows: number; initialInput?: string; onEvent: (event: TerminalEvent) => void }): Promise<void> {
  const channel = new Channel<TerminalEvent>();
  channel.onmessage = options.onEvent;
  return invoke("terminal_spawn", {
    sessionId: options.sessionId,
    cwd: options.cwd ?? null,
    cols: options.cols,
    rows: options.rows,
    env: null,
    initialInput: options.initialInput ?? null,
    onEvent: channel,
  });
}

export function writeTerminal(sessionId: string, data: string): Promise<void> {
  return invoke("terminal_write", { sessionId, data });
}

export function resizeTerminal(sessionId: string, cols: number, rows: number): Promise<void> {
  return invoke("terminal_resize", { sessionId, cols, rows });
}

export function killTerminal(sessionId: string): Promise<void> {
  return invoke("terminal_kill", { sessionId });
}
