//! ClickHouse access.
//!
//! Results come back as a byte stream in a text format rather than typed
//! rows — see docs/ARCHITECTURE.md. Everything is rendered to `String` here;
//! a typed cell model comes later with the adapter trait.

use anyhow::{Context, Result};
use clickhouse::{Client, Compression};

pub struct Db {
    client: Client,
}

#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    /// (column name, declared type)
    pub columns: Vec<(String, String)>,
    pub rows: Vec<Vec<String>>,
}

impl Db {
    pub fn connect(url: &str, user: &str, password: &str) -> Self {
        Self {
            client: Client::default()
                .with_url(url)
                .with_user(user)
                .with_password(password)
                // text formats are not LZ4 framed; leaving compression on
                // yields Decompression("incorrect magic number")
                .with_compression(Compression::None)
                // without this, Decimal arrives as a bare JSON number and
                // loses precision through f64
                .with_setting("output_format_json_quote_decimals", "1")
                .with_setting("output_format_json_quote_64bit_integers", "1"),
        }
    }

    /// The crate parses `?` as a bind placeholder. We never bind, so every
    /// `?` in user SQL is literal and must be escaped.
    pub(crate) fn escape(sql: &str) -> String {
        sql.replace('?', "??")
    }

    pub async fn query(&self, sql: &str) -> Result<QueryResult> {
        let mut cursor = self
            .client
            .query(&Self::escape(sql))
            .fetch_bytes("JSONCompactEachRowWithNamesAndTypes")
            .context("submitting query")?;

        let mut buf = Vec::new();
        while let Some(chunk) = cursor.next().await.context("reading result stream")? {
            buf.extend_from_slice(&chunk);
        }

        let text = String::from_utf8(buf).context("result was not utf-8")?;
        let mut lines = text.lines();

        let names: Vec<String> = match lines.next() {
            Some(l) => serde_json::from_str(l).context("parsing column names")?,
            None => return Ok(QueryResult::default()),
        };
        let types: Vec<String> = match lines.next() {
            Some(l) => serde_json::from_str(l).context("parsing column types")?,
            None => Vec::new(),
        };

        let columns = names
            .into_iter()
            .enumerate()
            .map(|(i, n)| (n, types.get(i).cloned().unwrap_or_default()))
            .collect();

        let mut rows = Vec::new();
        for line in lines.filter(|l| !l.trim().is_empty()) {
            let vals: Vec<serde_json::Value> =
                serde_json::from_str(line).context("parsing result row")?;
            rows.push(vals.iter().map(render_cell).collect());
        }

        Ok(QueryResult { columns, rows })
    }

    pub async fn databases(&self) -> Result<Vec<String>> {
        let r = self
            .query("SELECT name FROM system.databases ORDER BY name")
            .await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }

    pub async fn tables(&self, database: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT name FROM system.tables WHERE database = '{}' ORDER BY name",
            database.replace('\'', "''")
        );
        let r = self.query(&sql).await?;
        Ok(r.rows.into_iter().filter_map(|mut c| c.pop()).collect())
    }
}

fn render_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "NULL".to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clickhouse crate parses `?` as a bind placeholder and rejects
    /// arbitrary SQL containing one. We never bind, so every `?` is literal.
    #[test]
    fn question_marks_are_escaped() {
        assert_eq!(Db::escape("SELECT 1"), "SELECT 1");
        assert_eq!(Db::escape("SELECT 'what?'"), "SELECT 'what??'");
        assert_eq!(Db::escape("SELECT 'huh??'"), "SELECT 'huh????'");
    }

    #[test]
    fn cells_render_null_and_strings_without_quotes() {
        assert_eq!(render_cell(&serde_json::Value::Null), "NULL");
        assert_eq!(render_cell(&serde_json::json!("a")), "a");
        assert_eq!(render_cell(&serde_json::json!(1)), "1");
        // decimals arrive as strings and must survive byte-for-byte
        assert_eq!(
            render_cell(&serde_json::json!("123456789.123456789012345678")),
            "123456789.123456789012345678"
        );
    }
}
