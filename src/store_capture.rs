use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::config::{HarnessKind, MemoryRecord, MAX_COMMAND_OBSERVATIONS};
use crate::hygiene;
use crate::store::{set_db_perms, sha256_hex, tx_imm, MemoryStore, StoreError, UpsertOutcome};
use crate::store_v3::sync_cjk_bigram_tx;

const V2_MIGRATE_MEMORIES_SQL: &str = "\
DROP TRIGGER IF EXISTS memories_ai;
DROP TRIGGER IF EXISTS memories_ad;
DROP TRIGGER IF EXISTS memories_au;
DROP TABLE IF EXISTS memories_fts;
CREATE TABLE memories_v2 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL CHECK(scope IN ('repo_durable','branch_ephemeral','handoff_checkpoint')),
    kind TEXT NOT NULL CHECK(kind IN ('habit','gotcha','branch_state','note')),
    branch TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('active','cold')),
    origin TEXT NOT NULL CHECK(origin IN ('mcp_handoff','mcp_pin','cli_note','telemetry')),
    source_harness TEXT NOT NULL,
    source_session TEXT,
    anchor_commit TEXT,
    referenced_files TEXT NOT NULL DEFAULT '[]',
    seen_count INTEGER NOT NULL DEFAULT 1,
    pinned INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_verified_at INTEGER NOT NULL,
    UNIQUE(scope, branch, kind, content_hash)
);
INSERT INTO memories_v2 (id,scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at)
SELECT id,scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at FROM memories;
DROP TABLE memories;
ALTER TABLE memories_v2 RENAME TO memories;
CREATE VIRTUAL TABLE memories_fts USING fts5(content, referenced_files, content='memories', content_rowid='id', tokenize='trigram');
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
INSERT INTO memories_fts(memories_fts) VALUES('rebuild');";

const V2_OBSERVATIONS_SQL: &str = "\
CREATE TABLE IF NOT EXISTS command_observations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    cmd_norm TEXT NOT NULL,
    base_cmd TEXT NOT NULL,
    exit_code INTEGER NOT NULL,
    stderr_sig TEXT,
    edited_files TEXT NOT NULL DEFAULT '[]',
    branch TEXT NOT NULL DEFAULT '',
    harness TEXT NOT NULL,
    session_id TEXT NOT NULL,
    turn_seq INTEGER NOT NULL DEFAULT 0,
    ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cmd_obs_norm_sess ON command_observations(cmd_norm, exit_code, session_id);
CREATE INDEX IF NOT EXISTS idx_cmd_obs_sess_id ON command_observations(session_id, id);
PRAGMA user_version = 2;";

const AUTO_UPSERT_SQL: &str = "\
INSERT INTO memories (scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at)
VALUES ('branch_ephemeral','branch_state',?1,?2,?3,'active','telemetry',?4,?5,?6,?7,1,0,?8,?8,?8)
ON CONFLICT(scope,branch,kind,content_hash) DO UPDATE SET
    status='active',
    origin='telemetry',
    source_harness=excluded.source_harness,
    source_session=COALESCE(excluded.source_session,memories.source_session),
    anchor_commit=COALESCE(excluded.anchor_commit,memories.anchor_commit),
    referenced_files=excluded.referenced_files,
    seen_count=memories.seen_count+1,
    updated_at=excluded.updated_at,
    last_verified_at=excluded.last_verified_at
RETURNING id";

/// Stored cursor state for incremental transcript capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor {
    pub harness: HarnessKind,
    pub session_id: String,
    pub seeded: bool,
    pub last_seen_at: i64,
    pub transcript_path: Option<PathBuf>,
    pub byte_offset: u64,
}

/// Input row for recording a sanitized command execution observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandObservationInput {
    pub cmd_norm: String,
    pub base_cmd: String,
    pub exit_code: i32,
    pub stderr_sig: Option<String>,
    pub edited_files: Vec<String>,
    pub branch: String,
    pub harness: String,
    pub session_id: String,
    pub turn_seq: i64,
    pub ts: i64,
}

/// Stored observation returned for `(error -> fix)` mining.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObservation {
    pub id: i64,
    pub cmd_norm: String,
    pub base_cmd: String,
    pub exit_code: i32,
    pub stderr_sig: Option<String>,
    pub edited_files: Vec<String>,
    pub branch: String,
    pub harness: String,
    pub session_id: String,
    pub turn_seq: i64,
    pub ts: i64,
}

/// Upgrade a `memory.db` schema from `user_version = 1` to `user_version = 2` inside `BEGIN IMMEDIATE`.
pub(crate) fn migrate_memory_v1_to_v2(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = tx_imm(conn)?;
    let ver: i64 = tx.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if ver != 1 {
        tx.commit()?;
        return Ok(());
    }

    tx.execute_batch(V2_MIGRATE_MEMORIES_SQL)?;

    let mut has_transcript_path = false;
    let mut has_byte_offset = false;
    {
        let mut stmt = tx.prepare("PRAGMA table_info(session_cursors);")?;
        let cols = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        for col in cols {
            if col == "transcript_path" {
                has_transcript_path = true;
            } else if col == "byte_offset" {
                has_byte_offset = true;
            }
        }
    }
    if !has_transcript_path {
        tx.execute_batch("ALTER TABLE session_cursors ADD COLUMN transcript_path TEXT;")?;
    }
    if !has_byte_offset {
        tx.execute_batch(
            "ALTER TABLE session_cursors ADD COLUMN byte_offset INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    tx.execute_batch(V2_OBSERVATIONS_SQL)?;
    tx.commit()?;
    Ok(())
}

impl MemoryStore {
    /// Mark a session as seeded while persisting its transcript path on schema `v2` databases.
    pub fn mark_session_seeded_with_transcript(
        &mut self,
        h: HarnessKind,
        sid: &str,
        transcript_path: Option<&Path>,
        now: i64,
    ) -> Result<(), StoreError> {
        if self.schema_version()? < 2 {
            return self.mark_session_seeded(h, sid, now);
        }
        let tp = transcript_path.map(|p| p.to_string_lossy().into_owned());
        let q = "INSERT INTO session_cursors (harness,session_id,seeded,last_seen_at,transcript_path,byte_offset) \
                 VALUES (?1,?2,1,?3,?4,0) \
                 ON CONFLICT(harness,session_id) DO UPDATE SET \
                 seeded=1,last_seen_at=excluded.last_seen_at,transcript_path=COALESCE(excluded.transcript_path,session_cursors.transcript_path)";
        self.exec_tx(q, params![h.as_str(), sid, now, tp])?;
        Ok(())
    }

    /// Fetch cursor metadata for `(harness, session_id)` (returns `None` on unmigrated `v1` DBs).
    pub fn get_session_cursor(
        &self,
        h: HarnessKind,
        sid: &str,
    ) -> Result<Option<SessionCursor>, StoreError> {
        if self.schema_version()? < 2 {
            return Ok(None);
        }
        let q = "SELECT harness,session_id,seeded,last_seen_at,transcript_path,byte_offset FROM session_cursors WHERE harness=?1 AND session_id=?2";
        let row = self
            .conn()
            .query_row(q, params![h.as_str(), sid], |r| {
                let hs: String = r.get(0)?;
                let harness = hs.parse::<HarnessKind>().unwrap_or(h);
                let tp: Option<String> = r.get(4)?;
                Ok(SessionCursor {
                    harness,
                    session_id: r.get(1)?,
                    seeded: r.get::<_, i64>(2)? != 0,
                    last_seen_at: r.get(3)?,
                    transcript_path: tp.map(PathBuf::from),
                    byte_offset: r.get::<_, i64>(5)?.max(0) as u64,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Persist an updated transcript byte offset while preserving `seeded`.
    pub fn upsert_session_cursor(
        &mut self,
        h: HarnessKind,
        sid: &str,
        transcript_path: Option<&Path>,
        byte_offset: u64,
        now: i64,
    ) -> Result<(), StoreError> {
        if self.schema_version()? < 2 {
            return Ok(());
        }
        let tp = transcript_path.map(|p| p.to_string_lossy().into_owned());
        let off = byte_offset.min(i64::MAX as u64) as i64;
        let q = "INSERT INTO session_cursors (harness,session_id,seeded,last_seen_at,transcript_path,byte_offset) \
                 VALUES (?1,?2,0,?3,?4,?5) \
                 ON CONFLICT(harness,session_id) DO UPDATE SET \
                 last_seen_at=excluded.last_seen_at,transcript_path=COALESCE(excluded.transcript_path,session_cursors.transcript_path),byte_offset=excluded.byte_offset";
        self.exec_tx(q, params![h.as_str(), sid, now, tp, off])?;
        Ok(())
    }

    /// Return recent sessions with known transcript paths for bounded catch-up after crashes.
    pub fn list_recent_cursors_with_transcript(
        &self,
        exclude: Option<(HarnessKind, &str)>,
        min_last_seen: i64,
        limit: usize,
    ) -> Result<Vec<SessionCursor>, StoreError> {
        if self.schema_version()? < 2 || limit == 0 {
            return Ok(Vec::new());
        }
        let q = "SELECT harness,session_id,seeded,last_seen_at,transcript_path,byte_offset \
                 FROM session_cursors WHERE transcript_path IS NOT NULL AND last_seen_at >= ?1 \
                 ORDER BY last_seen_at DESC LIMIT ?2";
        let fetch_limit = (limit + usize::from(exclude.is_some())) as i64;
        let mut stmt = self.conn().prepare(q)?;
        let rows = stmt
            .query_map(params![min_last_seen, fetch_limit], |r| {
                let hs: String = r.get(0)?;
                let harness = hs.parse::<HarnessKind>().unwrap_or(HarnessKind::Claude);
                let tp: Option<String> = r.get(4)?;
                Ok(SessionCursor {
                    harness,
                    session_id: r.get(1)?,
                    seeded: r.get::<_, i64>(2)? != 0,
                    last_seen_at: r.get(3)?,
                    transcript_path: tp.map(PathBuf::from),
                    byte_offset: r.get::<_, i64>(5)?.max(0) as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|c| !matches!(exclude, Some((eh, es)) if c.harness == eh && c.session_id == es))
            .take(limit)
            .collect())
    }

    /// Append command observations inside `BEGIN IMMEDIATE` and cap the table at `MAX_COMMAND_OBSERVATIONS`.
    pub fn record_command_observations(
        &mut self,
        rows: &[CommandObservationInput],
    ) -> Result<usize, StoreError> {
        if rows.is_empty() || self.schema_version()? < 2 {
            return Ok(0);
        }
        let db_path = self.db_path().to_path_buf();
        let tx = tx_imm(self.conn_mut())?;
        let ins = "INSERT INTO command_observations (cmd_norm,base_cmd,exit_code,stderr_sig,edited_files,branch,harness,session_id,turn_seq,ts) \
                   VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)";
        for row in rows {
            let ef = serde_json::to_string(&hygiene::sanitize_referenced_files(&row.edited_files))?;
            tx.execute(
                ins,
                params![
                    row.cmd_norm,
                    row.base_cmd,
                    row.exit_code,
                    row.stderr_sig,
                    ef,
                    row.branch,
                    row.harness,
                    row.session_id,
                    row.turn_seq,
                    row.ts,
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM command_observations WHERE id NOT IN (SELECT id FROM command_observations ORDER BY id DESC LIMIT ?1)",
            [MAX_COMMAND_OBSERVATIONS],
        )?;
        tx.commit()?;
        set_db_perms(&db_path);
        Ok(rows.len())
    }

    /// Count distinct sessions in which `cmd_norm` exited with status `0`.
    pub fn distinct_success_sessions(&self, cmd_norm: &str) -> Result<usize, StoreError> {
        if self.schema_version()? < 2 {
            return Ok(0);
        }
        let n: i64 = self.conn().query_row(
            "SELECT COUNT(DISTINCT session_id) FROM command_observations WHERE cmd_norm=?1 AND exit_code=0",
            [cmd_norm],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Return the latest `limit` observations for `session_id` ordered chronologically (`id ASC`).
    pub fn recent_session_observations(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<StoredObservation>, StoreError> {
        if self.schema_version()? < 2 || limit == 0 {
            return Ok(Vec::new());
        }
        let q = "SELECT id,cmd_norm,base_cmd,exit_code,stderr_sig,edited_files,branch,harness,session_id,turn_seq,ts \
                 FROM command_observations WHERE session_id=?1 ORDER BY id DESC LIMIT ?2";
        let mut stmt = self.conn().prepare(q)?;
        let mut rows = stmt
            .query_map(params![session_id, limit as i64], |r| {
                let ef_raw: String = r.get(5)?;
                let edited_files: Vec<String> = serde_json::from_str(&ef_raw).unwrap_or_default();
                Ok(StoredObservation {
                    id: r.get(0)?,
                    cmd_norm: r.get(1)?,
                    base_cmd: r.get(2)?,
                    exit_code: r.get(3)?,
                    stderr_sig: r.get(4)?,
                    edited_files,
                    branch: r.get(6)?,
                    harness: r.get(7)?,
                    session_id: r.get(8)?,
                    turn_seq: r.get(9)?,
                    ts: r.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.reverse();
        Ok(rows)
    }

    /// Atomically verify `byte_offset == expected_prev_offset`, fetch prior session observations,
    /// record `rows`, and advance `byte_offset = next_offset` in a single `BEGIN IMMEDIATE` tx.
    /// Returns `Ok(None)` if another writer already moved `byte_offset`.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_cursor_and_record_observations(
        &mut self,
        h: HarnessKind,
        sid: &str,
        transcript_path: Option<&Path>,
        expected_prev_offset: u64,
        next_offset: u64,
        rows: &[CommandObservationInput],
        prior_limit: usize,
        now: i64,
    ) -> Result<Option<(usize, Vec<StoredObservation>)>, StoreError> {
        if self.schema_version()? < 2 {
            return Ok(None);
        }
        let tp = transcript_path.map(|p| p.to_string_lossy().into_owned());
        let off = next_offset.min(i64::MAX as u64) as i64;
        let db_path = self.db_path().to_path_buf();
        let tx = tx_imm(self.conn_mut())?;

        let cur_off: u64 = tx
            .query_row(
                "SELECT byte_offset FROM session_cursors WHERE harness=?1 AND session_id=?2",
                params![h.as_str(), sid],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            .max(0) as u64;
        if cur_off != expected_prev_offset {
            tx.commit()?;
            return Ok(None);
        }

        let mut prior_obs = Vec::new();
        if !rows.is_empty() && prior_limit > 0 {
            let q = "SELECT id,cmd_norm,base_cmd,exit_code,stderr_sig,edited_files,branch,harness,session_id,turn_seq,ts \
                     FROM command_observations WHERE session_id=?1 ORDER BY id DESC LIMIT ?2";
            let mut stmt = tx.prepare(q)?;
            let mut fetched = stmt
                .query_map(params![sid, prior_limit as i64], |r| {
                    let ef_raw: String = r.get(5)?;
                    let edited_files: Vec<String> =
                        serde_json::from_str(&ef_raw).unwrap_or_default();
                    Ok(StoredObservation {
                        id: r.get(0)?,
                        cmd_norm: r.get(1)?,
                        base_cmd: r.get(2)?,
                        exit_code: r.get(3)?,
                        stderr_sig: r.get(4)?,
                        edited_files,
                        branch: r.get(6)?,
                        harness: r.get(7)?,
                        session_id: r.get(8)?,
                        turn_seq: r.get(9)?,
                        ts: r.get(10)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            fetched.reverse();
            prior_obs = fetched;
        }

        if !rows.is_empty() {
            let ins = "INSERT INTO command_observations (cmd_norm,base_cmd,exit_code,stderr_sig,edited_files,branch,harness,session_id,turn_seq,ts) \
                       VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)";
            for row in rows {
                let ef =
                    serde_json::to_string(&hygiene::sanitize_referenced_files(&row.edited_files))?;
                tx.execute(
                    ins,
                    params![
                        row.cmd_norm,
                        row.base_cmd,
                        row.exit_code,
                        row.stderr_sig,
                        ef,
                        row.branch,
                        row.harness,
                        row.session_id,
                        row.turn_seq,
                        row.ts,
                    ],
                )?;
            }
            tx.execute(
                "DELETE FROM command_observations WHERE id NOT IN (SELECT id FROM command_observations ORDER BY id DESC LIMIT ?1)",
                [MAX_COMMAND_OBSERVATIONS],
            )?;
        }

        let cur_q = "INSERT INTO session_cursors (harness,session_id,seeded,last_seen_at,transcript_path,byte_offset) \
                     VALUES (?1,?2,0,?3,?4,?5) \
                     ON CONFLICT(harness,session_id) DO UPDATE SET \
                     last_seen_at=excluded.last_seen_at,transcript_path=COALESCE(excluded.transcript_path,session_cursors.transcript_path),byte_offset=excluded.byte_offset";
        tx.execute(cur_q, params![h.as_str(), sid, now, tp, off])?;
        tx.commit()?;
        set_db_perms(&db_path);
        Ok(Some((rows.len(), prior_obs)))
    }

    /// Return the most recent active `branch_ephemeral` / `branch_state` record on `branch`.
    pub fn get_active_branch_state(
        &self,
        branch: &str,
    ) -> Result<Option<MemoryRecord>, StoreError> {
        let q = "WHERE scope='branch_ephemeral' AND kind='branch_state' AND branch=?1 AND status='active' ORDER BY updated_at DESC, id DESC LIMIT 1";
        Ok(self.query_mem(q, &[&branch])?.pop())
    }

    /// Return true if `branch` has an active manual `mcp_handoff` from the same session or newer than `since_ts`.
    pub fn has_fresher_manual_handoff(
        &self,
        branch: &str,
        session_id: &str,
        since_ts: i64,
    ) -> Result<bool, StoreError> {
        let q = "SELECT 1 FROM memories WHERE scope='handoff_checkpoint' AND origin='mcp_handoff' AND branch=?1 AND status='active' AND (source_session=?2 OR updated_at>=?3) LIMIT 1";
        let found: Option<i64> = self
            .conn()
            .query_row(q, params![branch, session_id, since_ts], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// Demote prior active `telemetry` branch snapshots on `branch` and upsert the new snapshot.
    /// Never modifies `handoff_checkpoint`, `mcp_pin`, or `cli_note` rows.
    #[allow(clippy::too_many_arguments)]
    pub fn replace_auto_branch_snapshot(
        &mut self,
        branch: &str,
        content: &str,
        harness: &str,
        session_id: &str,
        anchor_commit: Option<&str>,
        files: &[String],
        now: i64,
    ) -> Result<UpsertOutcome, StoreError> {
        let (clean, redacted_count) = hygiene::sanitize_content(content.trim());
        let body = clean.trim();
        let hash = sha256_hex(body);
        let clean_files = hygiene::sanitize_referenced_files(files);
        let fj = serde_json::to_string(&clean_files)?;
        let cjk_enabled = self.cjk_bigram_fts();
        let db_path = self.db_path().to_path_buf();
        let tx = tx_imm(self.conn_mut())?;
        tx.execute(
            "UPDATE memories SET status='cold',updated_at=?1 WHERE scope='branch_ephemeral' AND kind='branch_state' AND origin='telemetry' AND branch=?2 AND status='active' AND content_hash<>?3",
            params![now, branch, hash],
        )?;
        let id: i64 = tx.query_row(
            AUTO_UPSERT_SQL,
            params![
                branch,
                body,
                hash,
                harness,
                session_id,
                anchor_commit,
                fj,
                now
            ],
            |r| r.get(0),
        )?;
        sync_cjk_bigram_tx(&tx, cjk_enabled, id, body, &clean_files)?;
        tx.commit()?;
        set_db_perms(&db_path);
        Ok(UpsertOutcome { id, redacted_count })
    }
}
