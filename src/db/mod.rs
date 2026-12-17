pub mod migrate;
pub mod readers;
pub mod storage;

pub use readers::{Readers, readers};
pub use storage::Store;

/// Check retained rows under the same immediate transaction as the insert.
/// Stop at the cap even if the operator has lowered it on a large workspace.
pub(crate) fn check_actor_limit(
    db: &rusqlite::Connection,
    rows: &'static str,
    actor: &str,
    setting: &'static str,
    limit: usize,
) -> crate::error::Result<()> {
    let sql = format!("SELECT count(*) FROM ({rows} LIMIT ?)");
    let limit = limit as i64;
    let retained: i64 = db.query_row(&sql, rusqlite::params![actor, limit], |r| r.get(0))?;
    if retained >= limit {
        return Err(crate::error::Error::validation(format!(
            "Actor retention limit reached ({setting}={limit})"
        )));
    }
    Ok(())
}
