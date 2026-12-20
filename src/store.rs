use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::{collections::HashSet, fs, str::FromStr};

use rusqlite::{
    params, Connection, ErrorCode, OptionalExtension, ToSql, Transaction, TransactionBehavior,
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::{self, *};
use crate::hygiene;

const TOMBSTONE_GC_INTERVAL_SECS: i64 = 86_400;
const STOP_MAX_STAT_CALLS: usize = 100;
const QUOTA_EVICT_BATCH_SIZE: i64 = 25;

const MEMORY_SCHEMA_SQL: &str = "\
CREATE TABLE memories (id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL CHECK(scope IN ('repo_durable','branch_ephemeral','handoff_checkpoint')), kind TEXT NOT NULL CHECK(kind IN ('habit','gotcha','branch_state','note')), branch TEXT NOT NULL DEFAULT '', content TEXT NOT NULL, content_hash TEXT NOT NULL, status TEXT NOT NULL CHECK(status IN ('active','cold')), origin TEXT NOT NULL CHECK(origin IN ('mcp_handoff','mcp_pin','cli_note')), source_harness TEXT NOT NULL, source_session TEXT, anchor_commit TEXT, referenced_files TEXT NOT NULL DEFAULT '[]', seen_count INTEGER NOT NULL DEFAULT 1, pinned INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_verified_at INTEGER NOT NULL, UNIQUE(scope, branch, kind, content_hash));
CREATE VIRTUAL TABLE memories_fts USING fts5(content, referenced_files, content='memories', content_rowid='id', tokenize='trigram');
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TABLE session_cursors (harness TEXT NOT NULL, session_id TEXT NOT NULL, seeded INTEGER NOT NULL DEFAULT 0, last_seen_at INTEGER NOT NULL, PRIMARY KEY (harness, session_id));
CREATE TABLE injections (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, harness TEXT NOT NULL, session_id TEXT NOT NULL, branch TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL CHECK(trigger IN ('bootstrap','mcp_search')), record_ids TEXT NOT NULL, scores TEXT NOT NULL, est_tokens INTEGER NOT NULL, latency_ms INTEGER NOT NULL);
PRAGMA user_version = 1;";

const REGISTRY_SCHEMA_SQL: &str = "\
CREATE TABLE workspaces (workspace_id TEXT PRIMARY KEY, main_root TEXT NOT NULL, last_seen_at INTEGER NOT NULL, missing_since INTEGER);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
PRAGMA user_version = 1;";

const COLS: &str = "id,scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at";
const INJ_COLS: &str =
    "id,ts,harness,session_id,branch,trigger,record_ids,scores,est_tokens,latency_ms";
const UPSERT_SQL: &str = "INSERT INTO memories (scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at) VALUES (?1,?2,?3,?4,?5,'active',?6,?7,?8,?9,?10,1,?11,?12,?12,?12) ON CONFLICT(scope,branch,kind,content_hash) DO UPDATE SET status='active',origin=excluded.origin,source_harness=excluded.source_harness,source_session=COALESCE(excluded.source_session,memories.source_session),anchor_commit=COALESCE(excluded.anchor_commit,memories.anchor_commit),referenced_files=excluded.referenced_files,seen_count=memories.seen_count+1,pinned=MAX(memories.pinned,excluded.pinned),updated_at=excluded.updated_at,last_verified_at=excluded.last_verified_at RETURNING id";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Config error: {0}")]
    Config(#[from] ConfigError),
}
impl StoreError {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Sqlite(rusqlite::Error::SqliteFailure(e, _)) if matches!(e.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
    }
}

type R<T> = Result<T, StoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertMemoryInput {
    pub scope: MemoryScope,
    pub kind: MemoryKind,
    pub branch: String,
    pub content: String,
    pub origin: MemoryOrigin,
    pub source_harness: String,
    pub source_session: Option<String>,
    pub anchor_commit: Option<String>,
    pub referenced_files: Vec<String>,
    pub pinned: bool,
    pub now: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub id: i64,
    pub redacted_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceHandoffInput {
    pub branch: String,
    pub card: HandoffCard,
    pub source_harness: String,
    pub source_session: Option<String>,
    pub anchor_commit: Option<String>,
    pub referenced_files: Vec<String>,
    pub now: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    pub workspace_id: String,
    pub main_root: String,
    pub last_seen_at: i64,
    pub missing_since: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuotaEvictionReport {
    pub exceeded: bool,
    pub deleted_rows: usize,
    pub vacuumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TombstoneGcReport {
    pub skipped_throttled: bool,
    pub inspected: usize,
    pub marked_missing: usize,
    pub cleared_missing: usize,
    pub purged: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MaintenanceReport {
    pub demoted_branches: usize,
    pub wal_checkpointed: bool,
    pub quota: QuotaEvictionReport,
    pub tombstone: TombstoneGcReport,
}

/// Persistent SQLite storage engine for a single workspace (`memory.db`).
pub struct MemoryStore {
    conn: Connection,
    db_path: PathBuf,
    data_dir: Option<PathBuf>,
}

impl MemoryStore {
    pub fn open(dd: &Path, ws: &str, m: OpenMode) -> R<(Self, bool)> {
        Self::open_at(&workspace_dir(dd, ws).join("memory.db"), Some(dd), ws, m)
    }
    pub fn open_at(db: &Path, dd: Option<&Path>, ws: &str, m: OpenMode) -> R<(Self, bool)> {
        let (conn, created) = open_sqlite(db, dd, ws, m, MEMORY_SCHEMA_SQL)?;
        let data_dir = dd.map(Path::to_path_buf);
        Ok((
            Self {
                conn,
                db_path: db.into(),
                data_dir,
            },
            created,
        ))
    }
    pub fn conn(&self) -> &Connection {
        &self.conn
    }
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
    pub fn quick_check(&self) -> R<Vec<String>> {
        qcheck(&self.conn)
    }

    fn exec_tx(&mut self, sql: &str, p: &[&dyn ToSql]) -> R<usize> {
        let tx = tx_imm(&mut self.conn)?;
        let n = tx.execute(sql, p)?;
        tx.commit()?;
        set_db_perms(&self.db_path);
        Ok(n)
    }
    fn query_mem(&self, tail: &str, p: &[&dyn ToSql]) -> R<Vec<MemoryRecord>> {
        let mut s = self
            .conn
            .prepare(&format!("SELECT {COLS} FROM memories {tail}"))?;
        let rows = s
            .query_map(p, row_to_memory)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Upsert a memory record inside `BEGIN IMMEDIATE`, normalizing `branch = ""` for `RepoDurable`.
    pub fn upsert_memory(&mut self, i: &UpsertMemoryInput) -> R<UpsertOutcome> {
        let (c, redacted_count) = hygiene::sanitize_content(i.content.trim());
        let br = if i.scope == MemoryScope::RepoDurable {
            ""
        } else {
            &i.branch
        };
        let fj = serde_json::to_string(&hygiene::sanitize_referenced_files(&i.referenced_files))?;
        let (sc, kn, oc) = (i.scope.as_str(), i.kind.as_str(), i.origin.as_str());
        let (hr, ss, ac) = (
            &*i.source_harness,
            i.source_session.as_deref(),
            i.anchor_commit.as_deref(),
        );
        let id = self.put(
            [sc, kn, br, c.trim(), oc],
            (hr, ss, ac),
            &fj,
            (i.pinned, i.now, false),
        )?;
        Ok(UpsertOutcome { id, redacted_count })
    }

    /// Demote prior active handoffs on `branch` to `cold` and upsert the new one in one transaction.
    pub fn replace_handoff(&mut self, i: &ReplaceHandoffInput) -> R<UpsertOutcome> {
        let (g, mut red) = hygiene::sanitize_content(i.card.goal.trim());
        let card = HandoffCard {
            goal: g.trim().into(),
            completed: san_many(&i.card.completed, &mut red),
            blockers: san_many(&i.card.blockers, &mut red),
            next_steps: san_many(&i.card.next_steps, &mut red),
        };
        let js = serde_json::to_string(&card)?;
        let fj = serde_json::to_string(&hygiene::sanitize_referenced_files(&i.referenced_files))?;
        let (hr, ss, ac) = (
            &*i.source_harness,
            i.source_session.as_deref(),
            i.anchor_commit.as_deref(),
        );
        let a = [
            "handoff_checkpoint",
            "branch_state",
            &i.branch,
            &js,
            "mcp_handoff",
        ];
        let id = self.put(a, (hr, ss, ac), &fj, (false, i.now, true))?;
        Ok(UpsertOutcome {
            id,
            redacted_count: red,
        })
    }

    fn put(
        &mut self,
        a: [&str; 5],
        s: (&str, Option<&str>, Option<&str>),
        fj: &str,
        o: (bool, i64, bool),
    ) -> R<i64> {
        let (hsh, p) = (sha256_hex(a[3]), i64::from(o.0));
        let tx = tx_imm(&mut self.conn)?;
        if o.2 {
            let d = "UPDATE memories SET status='cold',updated_at=?1 WHERE scope='handoff_checkpoint' AND branch=?2 AND status='active'";
            tx.execute(d, params![o.1, a[2]])?;
        }
        let args = params![a[0], a[1], a[2], a[3], hsh, a[4], s.0, s.1, s.2, fj, p, o.1];
        let id = tx.query_row(UPSERT_SQL, args, |r| r.get(0))?;
        tx.commit()?;
        set_db_perms(&self.db_path);
        Ok(id)
    }

    pub fn list_active_repo_durable(&self) -> R<Vec<MemoryRecord>> {
        self.query_mem("WHERE scope='repo_durable' AND status='active' ORDER BY pinned DESC, updated_at DESC, id ASC", &[])
    }
    pub fn get_active_handoff(&self, br: &str) -> R<Option<MemoryRecord>> {
        let q = "WHERE scope='handoff_checkpoint' AND branch=?1 AND status='active' ORDER BY updated_at DESC, id DESC LIMIT 1";
        Ok(self.query_mem(q, &[&br])?.pop())
    }
    pub fn list_memories_for_show(&self, br: Option<&str>) -> R<Vec<MemoryRecord>> {
        let o = "ORDER BY CASE status WHEN 'active' THEN 0 ELSE 1 END, CASE scope WHEN 'handoff_checkpoint' THEN 0 WHEN 'branch_ephemeral' THEN 1 ELSE 2 END, pinned DESC, updated_at DESC, id ASC";
        let w = format!("WHERE scope='repo_durable' OR branch=?1 {o}");
        match br {
            Some(b) => self.query_mem(&w, &[&b]),
            None => self.query_mem(o, &[]),
        }
    }
    pub fn get_memory_by_id(&self, id: i64) -> R<Option<MemoryRecord>> {
        Ok(self.query_mem("WHERE id=?1", &[&id])?.pop())
    }
    pub fn set_pinned(&mut self, id: i64, pinned: bool, now: i64) -> R<bool> {
        let q = "UPDATE memories SET pinned=?1,updated_at=?2 WHERE id=?3";
        Ok(self.exec_tx(q, params![i64::from(pinned), now, id])? > 0)
    }
    pub fn forget_memory(&mut self, id: i64) -> R<bool> {
        Ok(self.exec_tx("DELETE FROM memories WHERE id=?1", params![id])? > 0)
    }
    pub fn get_session_seeded(&self, h: HarnessKind, sid: &str) -> R<bool> {
        let q = "SELECT seeded FROM session_cursors WHERE harness=?1 AND session_id=?2";
        let v = self
            .conn
            .query_row(q, params![h.as_str(), sid], |r| r.get::<_, i64>(0))
            .optional()?;
        Ok(v.unwrap_or(0) != 0)
    }
    pub fn mark_session_seeded(&mut self, h: HarnessKind, sid: &str, now: i64) -> R<()> {
        let q = "INSERT INTO session_cursors (harness,session_id,seeded,last_seen_at) VALUES (?1,?2,1,?3) ON CONFLICT(harness,session_id) DO UPDATE SET seeded=1,last_seen_at=excluded.last_seen_at";
        self.exec_tx(q, params![h.as_str(), sid, now])?;
        Ok(())
    }

    /// Record an injection audit row and prune `injections` to the latest `500` rows.
    #[allow(clippy::too_many_arguments)]
    pub fn record_injection(
        &mut self,
        ts: i64,
        h: &str,
        sid: &str,
        br: &str,
        trig: &str,
        ids: &[i64],
        sc: &[f64],
        tok: usize,
        ms: u64,
    ) -> R<i64> {
        let (ij, sj, tk, lt) = (
            serde_json::to_string(ids)?,
            serde_json::to_string(sc)?,
            tok as i64,
            ms as i64,
        );
        let tx = tx_imm(&mut self.conn)?;
        let q = "INSERT INTO injections (ts,harness,session_id,branch,trigger,record_ids,scores,est_tokens,latency_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)";
        tx.execute(q, params![ts, h, sid, br, trig, ij, sj, tk, lt])?;
        let id = tx.last_insert_rowid();
        let pr = "DELETE FROM injections WHERE id NOT IN (SELECT id FROM injections ORDER BY id DESC LIMIT ?1)";
        tx.execute(pr, [MAX_INJECTIONS_AUDIT_ROWS as i64])?;
        tx.commit()?;
        set_db_perms(&self.db_path);
        Ok(id)
    }
    pub fn get_injection_by_id(&self, id: i64) -> R<Option<InjectionAudit>> {
        let q = format!("SELECT {INJ_COLS} FROM injections WHERE id=?1");
        Ok(self.conn.query_row(&q, [id], row_to_injection).optional()?)
    }
    pub fn get_last_injection(&self) -> R<Option<InjectionAudit>> {
        let q = format!("SELECT {INJ_COLS} FROM injections ORDER BY id DESC LIMIT 1");
        Ok(self.conn.query_row(&q, [], row_to_injection).optional()?)
    }

    /// Demote active branch/handoff rows to `cold` when absent from `local_branches`.
    pub fn demote_stale_branches(
        &mut self,
        is_git: bool,
        branches: Option<&HashSet<String>>,
        now: i64,
        dry: bool,
    ) -> R<usize> {
        let Some(live) = branches.filter(|_| is_git) else {
            return Ok(0);
        };
        let q = "SELECT branch,COUNT(*) FROM memories WHERE scope IN ('branch_ephemeral','handoff_checkpoint') AND status='active' GROUP BY branch";
        let mut stale = Vec::new();
        {
            let mut s = self.conn.prepare(q)?;
            for r in s.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })? {
                let (b, c) = r?;
                if b.is_empty()
                    || b == "_default"
                    || b.starts_with("detached@")
                    || live.contains(&b)
                {
                    continue;
                }
                stale.push((b, c));
            }
        }
        if stale.is_empty() || dry {
            return Ok(stale.iter().map(|(_, c)| *c).sum());
        }
        let tx = tx_imm(&mut self.conn)?;
        let u = "UPDATE memories SET status='cold',updated_at=?1 WHERE scope IN ('branch_ephemeral','handoff_checkpoint') AND status='active' AND branch=?2";
        let mut n = 0;
        for (b, _) in stale {
            n += tx.execute(u, params![now, b])?;
        }
        tx.commit()?;
        set_db_perms(&self.db_path);
        Ok(n)
    }

    pub fn checkpoint_wal_passive_if_needed(&self) -> R<bool> {
        if file_len(&sidecar(&self.db_path, "-wal")) <= WAL_PASSIVE_THRESHOLD_BYTES {
            return Ok(false);
        }
        self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        set_db_perms(&self.db_path);
        Ok(true)
    }
    pub fn checkpoint_wal_truncate(&self) -> R<()> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        set_db_perms(&self.db_path);
        Ok(())
    }
    pub fn enforce_quota(&mut self) -> R<QuotaEvictionReport> {
        self.enforce_quota_with_limit(MAX_DB_BYTES, false)
    }

    /// FIFO-evict unpinned `cold` rows (`ORDER BY updated_at ASC, id ASC`), optimize FTS5, then `VACUUM` + `TRUNCATE`.
    pub fn enforce_quota_with_limit(
        &mut self,
        max_bytes: u64,
        dry: bool,
    ) -> R<QuotaEvictionReport> {
        if db_bytes(&self.db_path) <= max_bytes {
            return Ok(QuotaEvictionReport::default());
        }
        let mut rep = QuotaEvictionReport {
            exceeded: true,
            deleted_rows: 0,
            vacuumed: false,
        };
        if dry {
            return Ok(rep);
        }
        let del = "DELETE FROM memories WHERE id IN (SELECT id FROM memories WHERE status='cold' AND pinned=0 ORDER BY updated_at ASC,id ASC LIMIT ?1)";
        let sz = "SELECT (SELECT page_count FROM pragma_page_count())-(SELECT freelist_count FROM pragma_freelist_count()),(SELECT page_size FROM pragma_page_size())";
        let opt = "INSERT INTO memories_fts(memories_fts) VALUES('optimize');";
        while db_bytes(&self.db_path) > max_bytes {
            let n = self.exec_tx(del, params![QUOTA_EVICT_BATCH_SIZE])?;
            rep.deleted_rows += n;
            if n > 0 {
                self.conn.execute_batch(opt)?;
            }
            if file_len(&sidecar(&self.db_path, "-wal")) > 0 {
                self.checkpoint_wal_truncate()?;
            }
            let (pg, ps): (i64, i64) = self
                .conn
                .query_row(sz, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if n == 0 || pg.max(0) as u64 * ps.max(0) as u64 <= max_bytes {
                if rep.deleted_rows > 0 || db_bytes(&self.db_path) > max_bytes {
                    self.conn.execute_batch(&format!("{opt} VACUUM;"))?;
                    self.checkpoint_wal_truncate()?;
                    rep.vacuumed = true;
                }
                if n == 0 || db_bytes(&self.db_path) <= max_bytes {
                    break;
                }
            }
        }
        Ok(rep)
    }

    pub fn run_stop_maintenance(
        &mut self,
        is_git: bool,
        br: Option<&HashSet<String>>,
        grace: u64,
        now: i64,
    ) -> R<MaintenanceReport> {
        self.run_maint(is_git, br, grace, now, [true, false, false])
    }
    pub fn run_gc(
        &mut self,
        is_git: bool,
        br: Option<&HashSet<String>>,
        grace: u64,
        now: i64,
        dry: bool,
        prune: bool,
    ) -> R<MaintenanceReport> {
        self.run_maint(is_git, br, grace, now, [false, dry, prune])
    }
    fn run_maint(
        &mut self,
        git: bool,
        br: Option<&HashSet<String>>,
        g: u64,
        now: i64,
        f: [bool; 3],
    ) -> R<MaintenanceReport> {
        let (stop, dry, prune) = (f[0], f[1], f[2]);
        let demoted_branches = self.demote_stale_branches(git, br, now, dry)?;
        let wal_checkpointed = if stop {
            self.checkpoint_wal_passive_if_needed()?
        } else {
            !dry && {
                self.checkpoint_wal_truncate()?;
                true
            }
        };
        let quota = self.enforce_quota_with_limit(MAX_DB_BYTES, dry)?;
        let lim = stop.then_some(STOP_MAX_STAT_CALLS);
        let tombstone = self
            .data_dir
            .as_deref()
            .map_or(Ok(Default::default()), |d| {
                run_tombstone_gc(d, g, now, stop, lim, dry, prune)
            })?;
        Ok(MaintenanceReport {
            demoted_branches,
            wal_checkpointed,
            quota,
            tombstone,
        })
    }
}

fn tx_imm(c: &mut Connection) -> R<Transaction<'_>> {
    Ok(c.transaction_with_behavior(TransactionBehavior::Immediate)?)
}
fn san_many(xs: &[String], red: &mut usize) -> Vec<String> {
    xs.iter()
        .filter_map(|s| {
            let (c, n) = hygiene::sanitize_content(s.trim());
            *red += n;
            let t = c.trim().to_string();
            (!t.is_empty()).then_some(t)
        })
        .collect()
}
fn fsql<E: std::error::Error + Send + Sync + 'static>(i: usize, e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e))
}
fn pcol<T: FromStr>(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    T::from_str(&r.get::<_, String>(i)?).map_err(|e| fsql(i, e))
}
fn pjson<T: serde::de::DeserializeOwned>(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&r.get::<_, String>(i)?).map_err(|e| fsql(i, e))
}
fn row_to_memory(r: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    Ok(MemoryRecord {
        id: r.get(0)?,
        scope: pcol(r, 1)?,
        kind: pcol(r, 2)?,
        branch: r.get(3)?,
        content: r.get(4)?,
        content_hash: r.get(5)?,
        status: pcol(r, 6)?,
        origin: pcol(r, 7)?,
        source_harness: r.get(8)?,
        source_session: r.get(9)?,
        anchor_commit: r.get(10)?,
        referenced_files: pjson(r, 11)?,
        seen_count: r.get(12)?,
        pinned: r.get::<_, i64>(13)? != 0,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        last_verified_at: r.get(16)?,
    })
}
fn row_to_injection(r: &rusqlite::Row<'_>) -> rusqlite::Result<InjectionAudit> {
    Ok(InjectionAudit {
        id: r.get(0)?,
        ts: r.get(1)?,
        harness: r.get(2)?,
        session_id: r.get(3)?,
        branch: r.get(4)?,
        trigger: r.get(5)?,
        record_ids: pjson(r, 6)?,
        scores: pjson(r, 7)?,
        est_tokens: r.get::<_, i64>(8)?.max(0) as usize,
        latency_ms: r.get::<_, i64>(9)?.max(0) as u64,
    })
}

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
) -> R<TombstoneGcReport> {
    let mut conn = open_reg(dd, if dry { OpenMode::Read } else { OpenMode::Write })?;
    let lq = "SELECT value FROM meta WHERE key='last_gc_at'";
    let last = conn
        .query_row(lq, [], |r| r.get::<_, String>(0))
        .optional()?
        .and_then(|s| s.parse::<i64>().ok());
    if throttled && last.is_some_and(|t| now.saturating_sub(t) < TOMBSTONE_GC_INTERVAL_SECS) {
        return Ok(TombstoneGcReport {
            skipped_throttled: true,
            ..Default::default()
        });
    }
    let grace = (grace_days as i64).saturating_mul(86_400);
    let (mut rep, mut ops) = (TombstoneGcReport::default(), Vec::new());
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
            let q = match op { 0 => "UPDATE workspaces SET missing_since=COALESCE(missing_since,?1) WHERE workspace_id=?2", 1 => "UPDATE workspaces SET missing_since=NULL WHERE workspace_id=?2", _ => "DELETE FROM workspaces WHERE workspace_id=?2" };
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
    Ok(open_sqlite(&p, Some(dd), "_registry", m, REGISTRY_SCHEMA_SQL)?.0)
}
fn qcheck(conn: &Connection) -> R<Vec<String>> {
    let rows = conn
        .prepare("PRAGMA quick_check;")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}
fn try_open_db(db: &Path, m: OpenMode, ddl: &str) -> R<(Connection, bool)> {
    let ms = [READ_BUSY_TIMEOUT_MS, WRITE_BUSY_TIMEOUT_MS][m as usize];
    let mut conn = Connection::open(db)?;
    set_db_perms(db);
    conn.execute_batch(&format!("PRAGMA busy_timeout={ms}; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA mmap_size=0;"))?;
    let _: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
    let mut created = false;
    if conn.query_row("PRAGMA user_version;", [], |r| r.get::<_, i64>(0))? == 0 {
        let tx = tx_imm(&mut conn)?;
        if tx.query_row("PRAGMA user_version;", [], |r| r.get::<_, i64>(0))? == 0 {
            tx.execute_batch(ddl)?;
            created = true;
        }
        tx.commit()?;
    }
    set_db_perms(db);
    Ok((conn, created))
}
fn is_corrupt(err: &StoreError) -> bool {
    matches!(err, StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _)) if matches!(e.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) || matches!(e.extended_code & 0xFF, 11 | 26))
}
fn open_sqlite(
    db: &Path,
    dd: Option<&Path>,
    ws: &str,
    m: OpenMode,
    ddl: &str,
) -> R<(Connection, bool)> {
    if let Some(p) = db.parent() {
        ensure_dir_0700(p)?;
    }
    let (mut busy, mut quar) = (if m == OpenMode::Write { 12u8 } else { 0 }, false);
    loop {
        match try_open_db(db, m, ddl) {
            Err(ref e) if is_corrupt(e) && !quar => {
                quar = true;
                quarantine_corrupt_db(db, dd, ws)?;
            }
            Err(ref e) if e.is_busy() && busy > 0 => {
                busy -= 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            res => return res,
        }
    }
}
fn quarantine_corrupt_db(db: &Path, dd: Option<&Path>, ws: &str) -> R<()> {
    let (Some(parent), Some(name)) = (db.parent(), db.file_name().and_then(|s| s.to_str())) else {
        return Ok(());
    };
    let (ts, mut seq) = (now_unix_secs(), 0usize);
    let mut dest = parent.join(format!("{name}.corrupt.{ts}"));
    while dest.exists() {
        seq += 1;
        dest = parent.join(format!("{name}.corrupt.{ts}.{seq}"));
    }
    for sfx in ["", "-wal", "-shm"] {
        if sidecar(db, sfx).exists() {
            fs::rename(sidecar(db, sfx), sidecar(&dest, sfx))?;
        }
    }
    set_db_perms(&dest);
    let prefix = format!("{name}.corrupt.");
    let mut snaps = Vec::new();
    for e in fs::read_dir(parent)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(r) = n.strip_prefix(&prefix) {
            if !r.ends_with("-wal") && !r.ends_with("-shm") {
                let (a, b) = r.split_once('.').unwrap_or((r, ""));
                let k = (a.parse().unwrap_or(0u64), b.parse().unwrap_or(0u64), n);
                snaps.push((k, e.path()));
            }
        }
    }
    snaps.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, path) in &snaps[..snaps.len().saturating_sub(MAX_CORRUPT_SNAPSHOTS)] {
        for sfx in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(sidecar(path, sfx));
        }
    }
    if let Some(d) = dd {
        let err = Some(format!("SQLITE_CORRUPT:quarantined:{name}"));
        let ev = DiagEvent {
            ts,
            harness: "store".into(),
            phase: "open".into(),
            workspace_id: ws.into(),
            branch: String::new(),
            session_id: String::new(),
            outcome: "critical_corrupt_quarantined".into(),
            latency_ms: 0,
            records_written: 0,
            est_tokens: 0,
            redacted_count: 0,
            error_code: err,
        };
        let _ = config::append_diag_event(d, &ev);
    }
    Ok(())
}
fn sha256_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}
fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}
fn db_bytes(db: &Path) -> u64 {
    file_len(db) + file_len(&sidecar(db, "-wal"))
}
#[cfg(unix)]
fn set_db_perms(db: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let perm = fs::Permissions::from_mode(0o600);
    for sfx in ["", "-wal", "-shm"] {
        let p = sidecar(db, sfx);
        if p.exists() {
            let _ = fs::set_permissions(p, perm.clone());
        }
    }
}
#[cfg(not(unix))]
fn set_db_perms(_: &Path) {}
