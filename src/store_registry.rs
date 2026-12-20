use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::config::{ensure_dir_0700, workspace_dir};
use crate::store::{
    open_sqlite, qcheck, set_db_perms, tx_imm, OpenMode, StoreError, WorkspaceEntry,
};

const TOMBSTONE_GC_INTERVAL_SECS: i64 = 86_400;

const REGISTRY_SCHEMA_SQL: &str = "\
CREATE TABLE workspaces (workspace_id TEXT PRIMARY KEY, main_root TEXT NOT NULL, last_seen_at INTEGER NOT NULL, missing_since INTEGER);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
PRAGMA user_version = 1;";

type R<T> = Result<T, StoreError>;

/// Upsert a workspace entry in `<data_dir>/registry.sqlite` and clear `missing_since`.
pub fn upsert_workspace(dd: &Path, ws_id: &str, main_root: &Path, now: i64) -> R<()> {
    let mut conn = open_reg(dd, OpenMode::Write)?;
    let tx = tx_imm(&mut conn)?;
    let q = "INSERT INTO workspaces (workspace_id,main_root,last_seen_at,missing_since) VALUES (?1,?2,?3,NULL) ON CONFLICT(workspace_id) DO UPDATE SET main_root=excluded.main_root,last_seen_at=excluded.last_seen_at,missing_since=NULL";
    let mr = main_root.to_string_lossy();
    tx.execute(q, params![ws_id, mr.as_ref(), now])?;
    tx.commit()?;
    set_db_perms(&dd.join("registry.sqlite"));
    Ok(())
}

pub fn list_workspaces(dd: &Path) -> R<Vec<WorkspaceEntry>> {
    list_ws(&open_reg(dd, OpenMode::Read)?, None)
}

pub fn get_registry_meta(dd: &Path, key: &str) -> R<Option<String>> {
    Ok(open_reg(dd, OpenMode::Read)?
        .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .optional()?)
}

pub fn quick_check_registry(dd: &Path) -> R<Vec<String>> {
    qcheck(&open_reg(dd, OpenMode::Read)?)
}

/// Two-phase Tombstone GC across `registry.sqlite` workspaces.
pub fn run_tombstone_gc(
    dd: &Path,
    grace_days: u64,
    now: i64,
    throttled: bool,
    max_stats: Option<usize>,
    dry: bool,
    prune: bool,
) -> R<crate::store::TombstoneGcReport> {
    let mut conn = open_reg(dd, if dry { OpenMode::Read } else { OpenMode::Write })?;
    let lq = "SELECT value FROM meta WHERE key='last_gc_at'";
    let last = conn
        .query_row(lq, [], |r| r.get::<_, String>(0))
        .optional()?
        .and_then(|s| s.parse::<i64>().ok());
    if throttled && last.is_some_and(|t| now.saturating_sub(t) < TOMBSTONE_GC_INTERVAL_SECS) {
        return Ok(crate::store::TombstoneGcReport {
            skipped_throttled: true,
            ..Default::default()
        });
    }
    let grace = (grace_days as i64).saturating_mul(86_400);
    let (mut rep, mut ops) = (crate::store::TombstoneGcReport::default(), Vec::new());
    for e in list_ws(&conn, max_stats)? {
        rep.inspected += 1;
        match fs::metadata(&e.main_root) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if prune || now.saturating_sub(e.missing_since.unwrap_or(now)) >= grace {
                    rep.purged += 1;
                    ops.push((2u8, e.workspace_id));
                } else if e.missing_since.is_none() {
                    rep.marked_missing += 1;
                    ops.push((0u8, e.workspace_id));
                }
            }
            Ok(_) if e.missing_since.is_some() => {
                rep.cleared_missing += 1;
                ops.push((1u8, e.workspace_id));
            }
            _ => {}
        }
    }
    if !dry {
        let tx = tx_imm(&mut conn)?;
        for (op, id) in &ops {
            if *op == 2 {
                match fs::remove_dir_all(workspace_dir(dd, id)) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            let q = match op {
                0 => "UPDATE workspaces SET missing_since=COALESCE(missing_since,?1) WHERE workspace_id=?2",
                1 => "UPDATE workspaces SET missing_since=NULL WHERE workspace_id=?2",
                _ => "DELETE FROM workspaces WHERE workspace_id=?2",
            };
            tx.execute(q, params![now, id])?;
        }
        let m = "INSERT INTO meta (key,value) VALUES ('last_gc_at',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value";
        tx.execute(m, [now.to_string()])?;
        tx.commit()?;
        set_db_perms(&dd.join("registry.sqlite"));
    }
    Ok(rep)
}

fn list_ws(c: &Connection, lim: Option<usize>) -> R<Vec<WorkspaceEntry>> {
    let l = lim.map_or(String::new(), |n| format!(" LIMIT {n}"));
    let q = format!("SELECT workspace_id,main_root,last_seen_at,missing_since FROM workspaces ORDER BY last_seen_at ASC,workspace_id ASC{l}");
    let rows = c
        .prepare(&q)?
        .query_map([], |r| {
            Ok(WorkspaceEntry {
                workspace_id: r.get(0)?,
                main_root: r.get(1)?,
                last_seen_at: r.get(2)?,
                missing_since: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn open_reg(dd: &Path, m: OpenMode) -> R<Connection> {
    ensure_dir_0700(dd)?;
    let p = dd.join("registry.sqlite");
    Ok(open_sqlite(&p, Some(dd), "_registry", m, REGISTRY_SCHEMA_SQL, false)?.0)
}
