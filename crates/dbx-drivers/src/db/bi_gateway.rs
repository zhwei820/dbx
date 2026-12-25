//! Shared pieces of the BI-gateway drivers (Metabase, Superset): both run SQL
//! against a MySQL database through a BI tool's HTTP API, so metadata comes
//! from `information_schema` and only read statements are let through.

use serde_json::Value;

use crate::types::{ColumnInfo, IndexInfo, QueryResult, TableInfo};

/// Schema filter for the metadata queries: the connection's default schema or
/// a named one.
#[derive(Debug, Clone, Copy)]
pub enum SchemaScope<'a> {
    Current,
    Named(&'a str),
}

impl SchemaScope<'_> {
    fn predicate(&self) -> String {
        match self {
            Self::Current => "DATABASE()".to_string(),
            Self::Named(schema) => sql_string_literal(schema),
        }
    }
}

pub fn list_tables_sql(scope: SchemaScope<'_>) -> String {
    format!(
        "SELECT TABLE_NAME, TABLE_TYPE, TABLE_COMMENT FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = {} ORDER BY TABLE_NAME",
        scope.predicate()
    )
}

pub fn columns_sql(scope: SchemaScope<'_>, table: &str) -> String {
    format!(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, EXTRA, COLUMN_COMMENT, \
         NUMERIC_PRECISION, NUMERIC_SCALE, CHARACTER_MAXIMUM_LENGTH, CHARACTER_SET_NAME, COLLATION_NAME \
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
        scope.predicate(),
        sql_string_literal(table)
    )
}

pub fn indexes_sql(scope: SchemaScope<'_>, table: &str) -> String {
    format!(
        "SELECT INDEX_NAME, COLUMN_NAME, NON_UNIQUE, INDEX_TYPE, INDEX_COMMENT FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY INDEX_NAME, SEQ_IN_INDEX",
        scope.predicate(),
        sql_string_literal(table)
    )
}

pub fn table_ddl_sql(scope: SchemaScope<'_>, table: &str) -> String {
    match scope {
        SchemaScope::Current => format!("SHOW CREATE TABLE {}", mysql_ident(table)),
        SchemaScope::Named(schema) => format!("SHOW CREATE TABLE {}.{}", mysql_ident(schema), mysql_ident(table)),
    }
}

pub fn tables_from_result(result: &QueryResult) -> Vec<TableInfo> {
    let rows = NamedRows::new(result);
    rows.iter()
        .map(|row| TableInfo {
            name: row.string("TABLE_NAME").unwrap_or_default(),
            table_type: if row.string("TABLE_TYPE").is_some_and(|kind| kind.eq_ignore_ascii_case("VIEW")) {
                "VIEW"
            } else {
                "BASE TABLE"
            }
            .to_string(),
            valid: None,
            comment: row.string("TABLE_COMMENT").filter(|comment| !comment.is_empty()),
            parent_schema: None,
            parent_name: None,
        })
        .collect()
}

pub fn columns_from_result(result: &QueryResult) -> Vec<ColumnInfo> {
    let rows = NamedRows::new(result);
    rows.iter()
        .map(|row| {
            let key = row.string("COLUMN_KEY").unwrap_or_default();
            ColumnInfo {
                name: row.string("COLUMN_NAME").unwrap_or_default(),
                data_type: row.string("COLUMN_TYPE").unwrap_or_default(),
                is_nullable: row.string("IS_NULLABLE").is_some_and(|value| value.eq_ignore_ascii_case("YES")),
                column_default: row.string("COLUMN_DEFAULT"),
                is_primary_key: key.eq_ignore_ascii_case("PRI"),
                is_unique: key.eq_ignore_ascii_case("UNI"),
                extra: row.string("EXTRA").filter(|extra| !extra.is_empty()),
                comment: row.string("COLUMN_COMMENT").filter(|comment| !comment.is_empty()),
                numeric_precision: row.i32("NUMERIC_PRECISION"),
                numeric_scale: row.i32("NUMERIC_SCALE"),
                character_maximum_length: row.i32("CHARACTER_MAXIMUM_LENGTH"),
                character_set: row.string("CHARACTER_SET_NAME"),
                collation: row.string("COLLATION_NAME"),
                ..Default::default()
            }
        })
        .collect()
}

pub fn indexes_from_result(result: &QueryResult) -> Vec<IndexInfo> {
    let rows = NamedRows::new(result);
    let mut indexes: Vec<IndexInfo> = Vec::new();
    for row in rows.iter() {
        let name = row.string("INDEX_NAME").unwrap_or_default();
        let column = row.string("COLUMN_NAME").unwrap_or_default();
        if let Some(index) = indexes.iter_mut().find(|index| index.name == name) {
            index.columns.push(column);
            continue;
        }
        indexes.push(IndexInfo {
            owner: None,
            is_primary: name == "PRIMARY",
            is_unique: row.string("NON_UNIQUE").as_deref() == Some("0"),
            index_type: row.string("INDEX_TYPE"),
            comment: row.string("INDEX_COMMENT").filter(|comment| !comment.is_empty()),
            columns: vec![column],
            name,
            filter: None,
            included_columns: None,
            key_is_expression: Vec::new(),
            key_directions: Vec::new(),
            visibility: None,
            key_metadata_complete: false,
            column_opclasses: vec![],
            key_options: Vec::new(),
            constraint_backed: false,
        });
    }
    indexes
}

/// Second column of the first row (`SHOW CREATE TABLE` puts the DDL there).
pub fn ddl_from_result(result: &QueryResult, table: &str) -> Result<String, String> {
    result
        .rows
        .first()
        .and_then(|row| row.get(1))
        .and_then(cell_string)
        .ok_or_else(|| format!("no DDL returned for '{table}'"))
}

pub fn query_result(
    columns: Vec<String>,
    column_types: Vec<String>,
    rows: Vec<Vec<Value>>,
    execution_time_ms: u128,
    truncated: bool,
) -> QueryResult {
    QueryResult {
        columns,
        column_types,
        deferred_large_value_cells: Vec::new(),
        column_sortables: vec![],
        spatial_columns: vec![],
        raw_key_cells: Vec::new(),
        spatial_values: vec![],
        rows,
        affected_rows: 0,
        execution_time_ms,
        server_execute_time_us: None,
        query_timings_ms: None,
        truncated,
        session_id: None,
        has_more: false,
        elasticsearch_raw_body: None,
        messages: Vec::new(),
    }
}

/// Allows only statements that start with a read keyword (after comments and
/// opening parentheses). The BI tool's database user may well be able to
/// write; DBX does not offer these connections as a write path.
pub fn ensure_read_only(sql: &str, product: &str) -> Result<(), String> {
    const READ_KEYWORDS: [&str; 6] = ["SELECT", "WITH", "SHOW", "DESC", "DESCRIBE", "EXPLAIN"];
    let keyword = leading_keyword(sql);
    if keyword.is_empty() || READ_KEYWORDS.iter().any(|read| keyword.eq_ignore_ascii_case(read)) {
        return Ok(());
    }
    Err(format!("{product} connections are read-only; '{keyword}' statements are not allowed"))
}

fn leading_keyword(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if let Some(after) = rest.strip_prefix("--").or_else(|| rest.strip_prefix('#')) {
            rest = after.split_once('\n').map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map(|(_, tail)| tail).unwrap_or("");
        } else {
            break;
        }
    }
    rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect()
}

pub fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

pub fn mysql_ident(value: &str) -> String {
    format!("`{}`", value.replace('`', "``"))
}

pub fn cell_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

pub fn excerpt(text: &str) -> String {
    let mut excerpt: String = text.chars().take(500).collect();
    if text.chars().count() > 500 {
        excerpt.push('…');
    }
    excerpt
}

/// The optional BI-tool database id in `external_config.databaseId`. Absent
/// means "list every database"; present but not a positive integer is an error.
pub fn database_id_from_external_config(external_config: Option<&Value>, product: &str) -> Result<Option<u64>, String> {
    let parsed = match external_config.and_then(|config| config.get("databaseId")) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => return Ok(None),
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        Some(_) => None,
    };
    parsed
        .filter(|id| *id > 0)
        .map(Some)
        .ok_or_else(|| format!("{product} database ID must be a positive integer"))
}

/// A DBX database node backed by a BI-tool database (and, for Superset, one of
/// its schemas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseNode {
    pub name: String,
    pub database_id: u64,
    pub schema: Option<String>,
}

/// Makes node names unique: every node whose name is shared gets ` #<id>`.
pub fn dedupe_node_names(nodes: &mut [DatabaseNode]) {
    let mut counts = std::collections::HashMap::<String, usize>::new();
    for node in nodes.iter() {
        *counts.entry(node.name.clone()).or_default() += 1;
    }
    for node in nodes.iter_mut() {
        if counts.get(&node.name).copied().unwrap_or(0) > 1 {
            node.name = format!("{} #{}", node.name, node.database_id);
        }
    }
}

pub fn find_node<'a>(nodes: &'a [DatabaseNode], name: &str) -> Option<&'a DatabaseNode> {
    nodes.iter().find(|node| node.name == name)
}

/// Row access by column name, case-insensitive (BI tools may upper-case
/// `information_schema` column names).
struct NamedRows<'a> {
    columns: Vec<String>,
    rows: &'a [Vec<Value>],
}

struct NamedRow<'a> {
    columns: &'a [String],
    row: &'a [Value],
}

impl<'a> NamedRows<'a> {
    fn new(result: &'a QueryResult) -> Self {
        Self { columns: result.columns.iter().map(|name| name.to_ascii_uppercase()).collect(), rows: &result.rows }
    }

    fn iter(&self) -> impl Iterator<Item = NamedRow<'_>> {
        self.rows.iter().map(|row| NamedRow { columns: &self.columns, row })
    }
}

impl NamedRow<'_> {
    fn string(&self, column: &str) -> Option<String> {
        let index = self.columns.iter().position(|name| name == column)?;
        self.row.get(index).and_then(cell_string)
    }

    fn i32(&self, column: &str) -> Option<i32> {
        self.string(column).and_then(|value| value.parse::<i64>().ok()).and_then(|value| i32::try_from(value).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(columns: &[&str], rows: Vec<Vec<Value>>) -> QueryResult {
        query_result(columns.iter().map(|name| name.to_string()).collect(), vec![], rows, 0, false)
    }

    #[test]
    fn read_only_guard_allows_reads_and_rejects_writes() {
        for sql in [
            "SELECT 1",
            "  -- note\n select * from t",
            "/* x */ WITH a AS (SELECT 1) SELECT * FROM a",
            "(SELECT 1) UNION (SELECT 2)",
            "show tables",
            "EXPLAIN SELECT 1",
            "",
        ] {
            assert!(ensure_read_only(sql, "X").is_ok(), "{sql}");
        }
        for sql in ["DELETE FROM t", "update t set a = 1", "# c\nDROP TABLE t", "INSERT INTO t VALUES (1)", "SET @a = 1"]
        {
            assert!(ensure_read_only(sql, "X").is_err(), "{sql}");
        }
    }

    #[test]
    fn metadata_sql_scopes_schema_and_escapes_names() {
        assert!(list_tables_sql(SchemaScope::Current).contains("TABLE_SCHEMA = DATABASE()"));
        assert!(columns_sql(SchemaScope::Named("o'k"), "t'1").contains("TABLE_SCHEMA = 'o''k' AND TABLE_NAME = 't''1'"));
        assert_eq!(table_ddl_sql(SchemaScope::Named("s"), "a`b"), "SHOW CREATE TABLE `s`.`a``b`");
        assert_eq!(table_ddl_sql(SchemaScope::Current, "t"), "SHOW CREATE TABLE `t`");
    }

    #[test]
    fn columns_parse_case_insensitively() {
        let parsed = columns_from_result(&result(
            &["column_name", "COLUMN_TYPE", "IS_NULLABLE", "COLUMN_KEY", "NUMERIC_PRECISION"],
            vec![vec![json!("id"), json!("int unsigned"), json!("NO"), json!("PRI"), json!(10)]],
        ));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "id");
        assert_eq!(parsed[0].data_type, "int unsigned");
        assert!(!parsed[0].is_nullable);
        assert!(parsed[0].is_primary_key);
        assert_eq!(parsed[0].numeric_precision, Some(10));
    }

    #[test]
    fn indexes_group_columns_in_order() {
        let parsed = indexes_from_result(&result(
            &["INDEX_NAME", "COLUMN_NAME", "NON_UNIQUE", "INDEX_TYPE"],
            vec![
                vec![json!("PRIMARY"), json!("id"), json!("0"), json!("BTREE")],
                vec![json!("idx_ab"), json!("a"), json!(1), json!("BTREE")],
                vec![json!("idx_ab"), json!("b"), json!(1), json!("BTREE")],
            ],
        ));
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].is_primary && parsed[0].is_unique);
        assert_eq!(parsed[1].columns, vec!["a", "b"]);
        assert!(!parsed[1].is_unique);
    }

    #[test]
    fn tables_map_views() {
        let parsed = tables_from_result(&result(
            &["TABLE_NAME", "TABLE_TYPE", "TABLE_COMMENT"],
            vec![vec![json!("t"), json!("BASE TABLE"), json!("")], vec![json!("v"), json!("VIEW"), json!("c")]],
        ));
        assert_eq!(parsed[0].table_type, "BASE TABLE");
        assert_eq!(parsed[0].comment, None);
        assert_eq!(parsed[1].table_type, "VIEW");
        assert_eq!(parsed[1].comment.as_deref(), Some("c"));
    }

    #[test]
    fn database_id_is_optional_but_validated() {
        assert_eq!(database_id_from_external_config(Some(&json!({ "databaseId": 87 })), "X").unwrap(), Some(87));
        assert_eq!(database_id_from_external_config(Some(&json!({ "databaseId": " 23 " })), "X").unwrap(), Some(23));
        assert_eq!(database_id_from_external_config(None, "X").unwrap(), None);
        assert_eq!(database_id_from_external_config(Some(&json!({ "databaseId": "" })), "X").unwrap(), None);
        assert!(database_id_from_external_config(Some(&json!({ "databaseId": 0 })), "X").is_err());
        assert!(database_id_from_external_config(Some(&json!({ "databaseId": "abc" })), "X").is_err());
    }

    #[test]
    fn duplicate_node_names_get_ids() {
        let node = |name: &str, id| DatabaseNode { name: name.into(), database_id: id, schema: None };
        let mut nodes = vec![node("audit", 102), node("audit", 138), node("risk", 7)];
        dedupe_node_names(&mut nodes);
        assert_eq!(nodes.iter().map(|node| node.name.as_str()).collect::<Vec<_>>(), vec!["audit #102", "audit #138", "risk"]);
        assert_eq!(find_node(&nodes, "audit #138").map(|node| node.database_id), Some(138));
        assert!(find_node(&nodes, "audit").is_none());
    }
}
