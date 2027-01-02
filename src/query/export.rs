//! Stream once into a private file. Only a successful sync can publish it.
use adit::db::{Access, CELL_CAP, Db, ROW_BYTES_CAP, hex_capped};
use anyhow::{Context as _, Result, bail, ensure};
use futures::TryStreamExt as _;
use sqlx::{
    AssertSqlSafe, Column as _, Connection as _, Executor as _, Row as _, SqlSafeStr as _,
    Statement as _, TypeInfo as _, ValueRef as _, sqlite::SqliteRow,
};
use std::{borrow::Cow, path::Path, time::Duration};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt as _, BufWriter},
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;

pub(super) const HELP: &str = "\
adit export [-p PROFILE] [-g GROUP]... [--timeout SECONDS] --output PATH SQL
adit export --demo --output PATH --file PATH_OR_DASH

Export one read-only SQLite query to a new CSV file. Use --file - for stdin.
Limits include 64 KiB per cell, 1 MiB per record and 128 MiB per file.
SQL NULL is \\N. Literal backslashes are doubled. Success prints a JSON row count.";

pub(super) fn destination(
    previous: Option<&Path>,
    path: Option<&String>,
) -> Result<std::path::PathBuf, String> {
    if previous.is_some() {
        return Err("give --output only once".into());
    }
    path.filter(|s| !s.is_empty() && !s.starts_with('-'))
        .map(Into::into)
        .ok_or_else(|| "--output requires a file path".into())
}

const FILE_CAP: usize = 128 * 1024 * 1024;

pub(super) async fn run(
    db: &Db,
    sql: &str,
    path: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<u64> {
    let Db::Sqlite(db) = db else {
        bail!("export requires SQLite")
    };
    ensure!(
        db.access() == Access::ReadOnly,
        "export requires read-only access"
    );
    let end = Instant::now() + timeout;
    ensure!(!path.try_exists()?, "export destination exists");
    let parent = path.parent().context("expected an output file")?;
    let (file, pending) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    let write = async {
        let mut out = BufWriter::with_capacity(CELL_CAP, tokio::fs::File::from_std(file));
        // Never return a worker with an installed progress handler to the pool.
        let connection = db.acquire().await?.detach();
        let count = stream(connection, sql, &mut out, cancel, end).await?;
        out.flush().await?;
        out.get_ref().sync_all().await?;
        Ok::<_, anyhow::Error>(count)
    };
    let count = tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("export cancelled"),
        result = timeout_at(end,write) => result.context("export timed out")??,
    };
    ensure!(
        !cancel.is_cancelled() && Instant::now() < end,
        "export cancelled or timed out"
    );
    // A same-directory hard link fails atomically if another writer won.
    std::fs::hard_link(&pending, path)
        .context("publishing CSV without replacing an existing file")?;
    Ok(count)
}

async fn stream(
    mut conn: sqlx::SqliteConnection,
    sql: &str,
    out: &mut (impl AsyncWrite + Unpin),
    cancel: &CancellationToken,
    end: Instant,
) -> Result<u64> {
    let stop = cancel.child_token();
    let _guard = stop.clone().drop_guard();
    conn.lock_handle()
        .await?
        .set_progress_handler(1000, move || !stop.is_cancelled() && Instant::now() < end);
    let statement = conn
        .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
        .await?;
    ensure!(
        !statement.columns().is_empty(),
        "export requires a result set"
    );
    let mut budget = FILE_CAP;
    let mut record = String::new();
    let names = statement
        .columns()
        .iter()
        .map(|c| Ok(Some(Cow::Borrowed(c.name()))));
    write_record(out, &mut record, &mut budget, names).await?;
    let mut rows = statement.query().fetch(&mut conn);
    let mut count = 0;
    while let Some(row) = rows.try_next().await? {
        ensure!(
            row.len() == statement.columns().len(),
            "result columns changed during export"
        );
        write_record(
            out,
            &mut record,
            &mut budget,
            (0..row.len()).map(|i| cell(&row, i)),
        )
        .await?;
        count += 1;
    }
    drop(rows);
    conn.close().await?;
    Ok(count)
}

fn cell(row: &SqliteRow, i: usize) -> Result<Option<Cow<'_, str>>> {
    let value = row.try_get_raw(i)?;
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(match value.type_info().name() {
        "TEXT" => Cow::Borrowed(row.try_get::<&str, _>(i)?),
        "INTEGER" => Cow::Owned(row.try_get::<i64, _>(i)?.to_string()),
        "REAL" => Cow::Owned(row.try_get::<f64, _>(i)?.to_string()),
        "BLOB" => {
            let bytes = row.try_get::<&[u8], _>(i)?;
            ensure!(
                bytes.len() <= (CELL_CAP - 2) / 2,
                "encoded blob exceeds cell limit"
            );
            Cow::Owned(hex_capped(bytes, (CELL_CAP - 2) / 2))
        }
        _ => bail!("unsupported SQLite type at column {}", i + 1),
    }))
}

async fn write_record<'a>(
    out: &mut (impl AsyncWrite + Unpin),
    record: &mut String,
    budget: &mut usize,
    cells: impl Iterator<Item = Result<Option<Cow<'a, str>>>>,
) -> Result<()> {
    record.clear();
    let mut values = Vec::new();
    let mut size = 0;
    for cell in cells {
        let value = match cell? {
            None => Cow::Borrowed("\\N"),
            Some(s) => {
                ensure!(s.len() <= CELL_CAP, "value exceeds 64 KiB");
                if s.contains('\\') {
                    Cow::Owned(s.replace('\\', "\\\\"))
                } else {
                    s
                }
            }
        };
        size += value.len() + 1;
        ensure!(size <= ROW_BYTES_CAP, "record exceeds 1 MiB");
        values.push(value);
    }
    adit::output::push_row(record, values.iter().map(AsRef::as_ref));
    ensure!(
        record.len() <= ROW_BYTES_CAP,
        "encoded record exceeds 1 MiB"
    );
    *budget = budget
        .checked_sub(record.len())
        .context("CSV exceeds 128 MiB")?;
    out.write_all(record.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_statement_runs_once() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:").await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        conn.lock_handle()
            .await?
            .create_collation("observed", move |left, right| {
                observed.fetch_add(1, Ordering::Relaxed);
                left.cmp(right)
            })?;
        let mut out = Vec::new();
        let count = stream(
            conn,
            "select 'a' = 'b' collate observed as flag",
            &mut out,
            &CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
        )
        .await?;
        assert_eq!(count, 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(out, b"flag\n0\n");
        Ok(())
    }

    #[tokio::test]
    async fn a_stalled_or_failed_writer_cannot_finish_a_record() {
        let (mut sink, reader) = tokio::io::duplex(1);
        let mut record = String::new();
        let mut budget = FILE_CAP;
        let fields = || std::iter::once(Ok(Some(Cow::Borrowed("value"))));
        assert!(
            tokio::time::timeout(
                Duration::from_millis(25),
                write_record(&mut sink, &mut record, &mut budget, fields())
            )
            .await
            .is_err()
        );
        drop(reader);
        assert!(
            write_record(&mut sink, &mut record, &mut budget, fields())
                .await
                .is_err()
        );
        let mut sink = tokio::io::sink();
        assert!(
            write_record(&mut sink, &mut record, &mut 2, fields())
                .await
                .is_err()
        );
        let wide = "x".repeat(CELL_CAP);
        let fields = (0..16).map(|_| Ok(Some(Cow::Borrowed(wide.as_str()))));
        assert!(
            write_record(&mut sink, &mut record, &mut budget, fields)
                .await
                .is_err()
        );
    }
}
