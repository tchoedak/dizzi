pub mod episodes;
pub mod feedback;
pub mod intentions;
pub mod memory;
pub mod reviews;

use anyhow::{Context, Result};
use rusqlite::Connection;

/// Adds a column to an existing table: `CREATE TABLE IF NOT EXISTS` leaves
/// tables from older versions as they were.
pub(crate) fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    ty: &str,
) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !names.iter().any(|n| n == column) {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"))
            .with_context(|| format!("add {table}.{column}"))?;
    }
    Ok(())
}
