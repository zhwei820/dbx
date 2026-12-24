import { describe, expect, it } from "vitest";
import { buildClaudeContextFiles, renderClaudeContextMarkdown, renderResultCsv, type ClaudeTabContextData } from "../claudeTabContext";

function data(overrides: Partial<ClaudeTabContextData> = {}): ClaudeTabContextData {
  return {
    generatedAt: "2026-12-24T00:00:00.000Z",
    connection: { id: "conn-1", name: "local mysql", db_type: "mysql", host: "127.0.0.1", port: 3306 },
    database: "shop",
    sql: "SELECT * FROM orders o JOIN users u ON u.id = o.user_id",
    tables: [{ name: "orders", ddl: "CREATE TABLE orders (id int, user_id int)" }],
    relatedTables: [{ name: "users", ddl: "CREATE TABLE users (id int)", via: "orders.user_id → id" }],
    result: { columns: ["id", "note"], rows: [[1, 'a "quoted", text']], totalRows: 1 },
    history: [{ sql: "SELECT 1", executed_at: "2026-12-23 10:00:00", success: false, error: "boom", execution_time_ms: 3 }],
    ...overrides,
  };
}

describe("renderResultCsv", () => {
  it("quotes fields with separators, quotes and newlines and serializes objects", () => {
    expect(renderResultCsv(["a", "b,c"], [[null, 'x"y'], [{ k: 1 }, "l1\nl2"]])).toBe('a,"b,c"\n,"x""y"\n"{""k"":1}","l1\nl2"\n');
  });
});

describe("renderClaudeContextMarkdown", () => {
  it("covers connection, SQL, tables, related tables, result and history", () => {
    const markdown = renderClaudeContextMarkdown(data());
    expect(markdown).toContain("- Connection: local mysql (id `conn-1`)");
    expect(markdown).toContain("- Database: shop");
    expect(markdown).toContain("```sql\nSELECT * FROM orders o JOIN users u ON u.id = o.user_id\n```");
    expect(markdown).toContain("### orders\n\n```sql\nCREATE TABLE orders (id int, user_id int)\n```");
    expect(markdown).toContain("### users (via orders.user_id → id)");
    expect(markdown).toContain("`result.csv` in this directory holds all 1 loaded rows");
    expect(markdown).toContain("(failed: boom)");
    expect(markdown).toContain("dbx MCP server is not installed");
  });

  it("points Claude at the dbx MCP tools with the tab's connection when MCP is available", () => {
    const markdown = renderClaudeContextMarkdown(data({ mcp: { command: "/bin/dbx-mcp-server" } }));
    expect(markdown).toContain("Pass connection_id `conn-1` and database `shop`");
    expect(markdown).toContain("`dbx_query`");
  });

  it("uses a longer fence when the SQL itself contains backticks", () => {
    const markdown = renderClaudeContextMarkdown(data({ sql: "SELECT `id` FROM ```odd```" }));
    expect(markdown).toContain("````sql\nSELECT `id` FROM ```odd```\n````");
  });
});

describe("buildClaudeContextFiles", () => {
  it("writes result.csv only for row results and dbx-mcp.json only with MCP", () => {
    expect(buildClaudeContextFiles(data({ result: { columns: [], rows: [], totalRows: 0, affectedRows: 2 } })).map((file) => file.name)).toEqual(["CLAUDE.md"]);
    const files = buildClaudeContextFiles(data({ mcp: { command: "/bin/dbx-mcp-server", env: { DBX_DATA_DIR: "/d" } } }));
    expect(files.map((file) => file.name)).toEqual(["CLAUDE.md", "result.csv", "dbx-mcp.json"]);
    expect(JSON.parse(files[2].content)).toEqual({ mcpServers: { dbx: { command: "/bin/dbx-mcp-server", env: { DBX_DATA_DIR: "/d" } } } });
  });
});
