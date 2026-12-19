use super::{Db, QueryResult};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

#[derive(Debug)]
pub struct KeyTable {
    pub database: String,
    pub schema: Option<String>,
    pub table: String,
}

#[derive(Debug)]
pub struct ForeignKey {
    pub name: String,
    pub source: KeyTable,
    pub referenced: KeyTable,
    /// Source and referenced column names in constraint order.
    pub columns: Vec<(String, String)>,
}

impl Db {
    pub async fn foreign_keys(&self, qualifier: &str, table: &str) -> Result<Vec<ForeignKey>> {
        let rows = match self {
            Self::Postgres(db) => db.foreign_key_columns(qualifier, table).await?,
            Self::MySql(db) => db.foreign_key_columns(qualifier, table).await?,
            Self::Sqlite(db) => db.foreign_key_columns(qualifier, table).await?,
            Self::ClickHouse(_) => anyhow::bail!("foreign keys are unsupported on ClickHouse"),
        };
        group(rows, self.connected_database())
    }
}

// Each adapter orders column pairs by their position within the constraint.
// Only PostgreSQL has a schema separate from the connected database.
fn group(rows: QueryResult, database: Option<&str>) -> Result<Vec<ForeignKey>> {
    rows.check_metadata("foreign key")?;
    ensure!(
        rows.nulls.iter().all(Vec::is_empty),
        "foreign key metadata is incomplete"
    );
    let mut keys = BTreeMap::new();
    for row in rows.rows {
        let [q, table, name, column, rq, target, referenced] = <[String; 7]>::try_from(row)
            .map_err(|_| anyhow::anyhow!("invalid foreign key metadata"))?;
        keys.entry((q, table, name, rq, target))
            .or_insert_with(Vec::new)
            .push((column, referenced));
    }
    let relation = |qualifier: String, table| match database {
        Some(db) => KeyTable {
            database: db.into(),
            schema: Some(qualifier),
            table,
        },
        None => KeyTable {
            database: qualifier,
            schema: None,
            table,
        },
    };
    Ok(keys
        .into_iter()
        .map(|((q, table, name, rq, target), columns)| ForeignKey {
            name,
            source: relation(q, table),
            referenced: relation(rq, target),
            columns,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_incomplete_keys() {
        let mut rows = QueryResult::default();
        rows.push_row(vec![String::new(); 7], vec![]);
        rows.truncated = true;
        assert!(group(rows.clone(), None).is_err());
        rows.truncated = false;
        rows.truncated_cells.push((0, 3));
        assert!(group(rows, None).is_err());
    }
}
