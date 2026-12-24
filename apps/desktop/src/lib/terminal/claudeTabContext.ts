import * as api from "@/lib/backend/api";
import type { HistoryEntry } from "@/lib/backend/tauri";
import { buildMcpJsonConfig, mcpLaunchConfigFromStatus, type McpLaunchConfig } from "@/lib/mcp/mcpConfigTemplates";
import { resolveSqlDialectId } from "@/lib/sql/semantic/dialect";
import type { ConnectionConfig, QueryResult, QueryTab } from "@/types/database";
import type { TerminalContextFile } from "./terminalBackend";

const MAX_SQL_CHARS = 20_000;
const MAX_PRIMARY_TABLES = 10;
const MAX_RELATED_TABLES = 10;
const MAX_HISTORY_ENTRIES = 30;
const MAX_HISTORY_SQL_CHARS = 2_000;
const MAX_RESULT_ROWS = 200;
const MAX_CELL_CHARS = 1_000;
const MCP_STATUS_TIMEOUT_MS = 4_000;

export const CLAUDE_CONTEXT_FILE = "CLAUDE.md";
export const CLAUDE_RESULT_FILE = "result.csv";
export const CLAUDE_MCP_FILE = "dbx-mcp.json";

export interface TableRef {
  name: string;
  schema?: string;
}

export interface TableDefinition extends TableRef {
  ddl?: string;
  error?: string;
  /** Set for tables pulled in through a foreign key rather than named in the SQL. */
  via?: string;
}

export interface ClaudeTabContextData {
  generatedAt: string;
  connection: Pick<ConnectionConfig, "id" | "name" | "db_type" | "driver_label" | "host" | "port">;
  database: string;
  schema?: string;
  catalog?: string;
  sql: string;
  lastExecutedSql?: string;
  tables: TableDefinition[];
  relatedTables: TableDefinition[];
  result?: { columns: string[]; rows: unknown[][]; totalRows: number; affectedRows?: number };
  history: Pick<HistoryEntry, "sql" | "executed_at" | "success" | "error" | "execution_time_ms">[];
  mcp?: McpLaunchConfig;
}

function truncate(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max)}\n… (truncated, ${text.length - max} more chars)` : text;
}

function fence(text: string, lang = ""): string {
  const longest = Math.max(2, ...Array.from(text.matchAll(/`+/g), (match) => match[0].length));
  const ticks = "`".repeat(longest + 1);
  return `${ticks}${lang}\n${text}\n${ticks}`;
}

function tableLabel(table: TableRef): string {
  return table.schema ? `${table.schema}.${table.name}` : table.name;
}

function tableKey(table: TableRef): string {
  return `${(table.schema ?? "").toLowerCase()}\u0000${table.name.toLowerCase()}`;
}

function cellText(value: unknown): string {
  if (value === null || value === undefined) return "";
  const text = typeof value === "object" ? JSON.stringify(value) : String(value);
  return text.length > MAX_CELL_CHARS ? `${text.slice(0, MAX_CELL_CHARS)}…` : text;
}

function csvField(value: string): string {
  return /[",\r\n]/.test(value) ? `"${value.replace(/"/g, '""')}"` : value;
}

export function renderResultCsv(columns: string[], rows: unknown[][]): string {
  const lines = [columns.map(csvField).join(",")];
  for (const row of rows) lines.push(columns.map((_, index) => csvField(cellText(row[index]))).join(","));
  return `${lines.join("\n")}\n`;
}

function renderTable(table: TableDefinition): string {
  const heading = `### ${tableLabel(table)}${table.via ? ` (via ${table.via})` : ""}`;
  if (table.ddl) return `${heading}\n\n${fence(table.ddl.trim(), "sql")}`;
  return `${heading}\n\n_DDL unavailable${table.error ? `: ${table.error}` : ""}_`;
}

export function renderClaudeContextMarkdown(data: ClaudeTabContextData): string {
  const { connection } = data;
  const sections: string[] = [];
  sections.push(
    [
      "# DBX query tab context",
      "",
      "This terminal was opened from a DBX query tab. Everything below is a snapshot of that tab, taken when the terminal opened or when the context was last refreshed. When the user mentions \"the table\", \"this query\" or \"the result\", they mean the objects described here.",
      "",
      `- Snapshot: ${data.generatedAt}`,
      `- Connection: ${connection.name} (id \`${connection.id}\`)`,
      `- Database type: ${connection.driver_label || connection.db_type}`,
      connection.host ? `- Host: ${connection.host}${connection.port ? `:${connection.port}` : ""}` : "",
      data.catalog ? `- Catalog: ${data.catalog}` : "",
      `- Database: ${data.database || "(none selected)"}`,
      data.schema ? `- Schema: ${data.schema}` : "",
    ]
      .filter((line, index, lines) => line !== "" || lines[index - 1] !== "")
      .join("\n")
      .trimEnd(),
  );

  if (data.mcp) {
    sections.push(
      [
        "## Live database access",
        "",
        `The \`dbx\` MCP server is loaded in this session. It runs queries through DBX with this tab's saved connection, so you can check real data instead of guessing. Pass connection_id \`${connection.id}\`${data.database ? ` and database \`${data.database}\`` : ""}.`,
        "",
        "- Use `dbx_query` for reads (single read-only statement); `dbx_describe_table` and `dbx_list_tables` for metadata; `dbx_explain_query` for plans.",
        "- `dbx_execute_query` can write. Never run INSERT/UPDATE/DELETE/DDL unless the user explicitly asks for it in this conversation.",
        "- Add LIMIT to exploratory queries.",
      ].join("\n"),
    );
  } else {
    sections.push("## Live database access\n\nThe dbx MCP server is not installed, so you cannot query the database. If live access would help, tell the user they can install it from DBX Settings → MCP and reopen this terminal.");
  }

  sections.push(`## SQL in the editor\n\n${data.sql.trim() ? fence(truncate(data.sql, MAX_SQL_CHARS), "sql") : "_The editor is empty._"}`);
  if (data.lastExecutedSql?.trim() && data.lastExecutedSql.trim() !== data.sql.trim()) {
    sections.push(`## Last executed SQL\n\n${fence(truncate(data.lastExecutedSql, MAX_SQL_CHARS), "sql")}`);
  }

  if (data.tables.length) sections.push(`## Tables used by this tab\n\n${data.tables.map(renderTable).join("\n\n")}`);
  if (data.relatedTables.length) sections.push(`## Related tables (foreign keys)\n\n${data.relatedTables.map(renderTable).join("\n\n")}`);

  if (data.result) {
    const { columns, rows, totalRows, affectedRows } = data.result;
    const shown = rows.length < totalRows ? `the first ${rows.length} of ${totalRows} loaded rows` : `all ${rows.length} loaded rows`;
    const lines = [`## Current result`, ""];
    if (columns.length) {
      lines.push(`Columns: ${columns.map((column) => `\`${column}\``).join(", ")}`, "", `\`${CLAUDE_RESULT_FILE}\` in this directory holds ${shown} (cells over ${MAX_CELL_CHARS} chars are cut).`);
    } else {
      lines.push(`The last statement returned no rows${affectedRows !== undefined ? ` (${affectedRows} rows affected)` : ""}.`);
    }
    sections.push(lines.join("\n"));
  }

  if (data.history.length) {
    const entries = data.history.map((entry) => {
      const status = entry.success ? `ok, ${entry.execution_time_ms} ms` : `failed: ${entry.error ?? "error"}`;
      return `- ${entry.executed_at} (${status})\n\n${fence(truncate(entry.sql, MAX_HISTORY_SQL_CHARS), "sql")}`;
    });
    sections.push(`## Recent statements on this connection/database (newest first)\n\n${entries.join("\n\n")}`);
  }

  return `${sections.join("\n\n")}\n`;
}

export function buildClaudeContextFiles(data: ClaudeTabContextData): TerminalContextFile[] {
  const files: TerminalContextFile[] = [{ name: CLAUDE_CONTEXT_FILE, content: renderClaudeContextMarkdown(data) }];
  if (data.result?.columns.length) files.push({ name: CLAUDE_RESULT_FILE, content: renderResultCsv(data.result.columns, data.result.rows) });
  if (data.mcp) files.push({ name: CLAUDE_MCP_FILE, content: `${buildMcpJsonConfig(data.mcp)}\n` });
  return files;
}

function activeResult(tab: QueryTab): QueryResult | undefined {
  if (tab.results?.length) return tab.results[tab.activeResultIndex ?? 0] ?? tab.result;
  return tab.result;
}

async function referencedTables(tab: QueryTab, connection: ConnectionConfig): Promise<TableRef[]> {
  const refs: TableRef[] = [];
  if (tab.tableMeta?.tableName) refs.push({ name: tab.tableMeta.tableName, schema: tab.tableMeta.schema ?? tab.schema });
  const sql = (tab.sql || tab.lastExecutedSql || "").trim();
  if (sql) {
    try {
      const analysis = await api.analyzeSqlReferences(sql, resolveSqlDialectId({ databaseType: connection.db_type }));
      for (const table of analysis.tables) refs.push({ name: table.name, schema: table.schema ?? tab.schema });
    } catch {
      // Unparseable SQL still gets the rest of the context.
    }
  }
  const seen = new Set<string>();
  return refs.filter((ref) => {
    const key = tableKey(ref);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

async function loadDefinition(tab: QueryTab, table: TableRef, via?: string): Promise<TableDefinition> {
  try {
    const ddl = await api.getTableDdl(tab.connectionId, tab.database, table.schema ?? "", table.name, undefined, tab.catalog);
    return { ...table, ddl, via };
  } catch (error) {
    return { ...table, via, error: error instanceof Error ? error.message : String(error) };
  }
}

async function loadRelatedTables(tab: QueryTab, primary: TableRef[]): Promise<TableDefinition[]> {
  const known = new Set(primary.map(tableKey));
  const related: Array<TableRef & { via: string }> = [];
  const foreignKeys = await Promise.all(primary.map((table) => api.listForeignKeys(tab.connectionId, tab.database, table.schema ?? "", table.name, tab.catalog).catch(() => [])));
  foreignKeys.forEach((keys, index) => {
    for (const key of keys) {
      const ref = { name: key.ref_table, schema: key.ref_schema ?? primary[index].schema };
      if (known.has(tableKey(ref))) continue;
      known.add(tableKey(ref));
      related.push({ ...ref, via: `${tableLabel(primary[index])}.${key.column} → ${key.ref_column}` });
    }
  });
  return Promise.all(related.slice(0, MAX_RELATED_TABLES).map((ref) => loadDefinition(tab, ref, ref.via)));
}

async function loadHistory(tab: QueryTab, connection: ConnectionConfig): Promise<ClaudeTabContextData["history"]> {
  try {
    const filter = { connection_id: connection.id, connection_name: connection.name };
    const result = await api.searchHistory({
      search_text: "",
      connections: [filter],
      databases: tab.database ? [{ ...filter, database: tab.database }] : [],
      source: "sql",
      limit: MAX_HISTORY_ENTRIES,
    });
    return result.entries.map(({ sql, executed_at, success, error, execution_time_ms }) => ({ sql, executed_at, success, error, execution_time_ms }));
  } catch {
    return [];
  }
}

let cachedMcpLaunch: McpLaunchConfig | undefined;

async function loadMcpLaunch(): Promise<McpLaunchConfig | undefined> {
  if (cachedMcpLaunch) return cachedMcpLaunch;
  // The status check also asks npm for the latest version; don't let a slow
  // network hold up opening the terminal.
  const timeout = new Promise<undefined>((resolve) => setTimeout(() => resolve(undefined), MCP_STATUS_TIMEOUT_MS));
  const status = await Promise.race([api.checkMcpServerStatus().catch(() => undefined), timeout]);
  if (!status?.installed) return undefined;
  cachedMcpLaunch = mcpLaunchConfigFromStatus(status);
  return cachedMcpLaunch;
}

export async function collectClaudeTabContext(tab: QueryTab, connection: ConnectionConfig): Promise<ClaudeTabContextData> {
  const primaryRefs = (await referencedTables(tab, connection)).slice(0, MAX_PRIMARY_TABLES);
  const [tables, relatedTables, history, mcp] = await Promise.all([
    Promise.all(primaryRefs.map((ref) => loadDefinition(tab, ref))),
    loadRelatedTables(tab, primaryRefs),
    loadHistory(tab, connection),
    loadMcpLaunch(),
  ]);
  const result = activeResult(tab);
  return {
    generatedAt: new Date().toISOString(),
    connection: { id: connection.id, name: connection.name, db_type: connection.db_type, driver_label: connection.driver_label, host: connection.host, port: connection.port },
    database: tab.database,
    schema: tab.schema,
    catalog: tab.catalog,
    sql: tab.sql ?? "",
    lastExecutedSql: tab.lastExecutedSql,
    tables,
    relatedTables,
    result: result && !result.execution_error ? { columns: result.columns, rows: result.rows.slice(0, MAX_RESULT_ROWS) as unknown[][], totalRows: result.rows.length, affectedRows: result.affected_rows ?? undefined } : undefined,
    history,
    mcp,
  };
}
