use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::cjk;
use crate::config::{
    ConfigError, HandoffCard, MemoryRecord, MAX_CAPSULES_PER_BRANCH, MAX_CAPSULES_TOTAL,
    MAX_CAPSULE_CHARS, MAX_HANDOFF_CHARS, MAX_REFERENCED_FILES,
};
use crate::hygiene;
use crate::store::{
    san_many, set_db_perms, sha256_hex, tx_imm, MemoryStore, ReplaceHandoffInput, StoreError,
    UpsertOutcome, UPSERT_SQL,
};

pub(crate) const MEMORY_SCHEMA_V3_SQL: &str = "\
CREATE TABLE memories (id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL CHECK(scope IN ('repo_durable','branch_ephemeral','handoff_checkpoint')), kind TEXT NOT NULL CHECK(kind IN ('habit','gotcha','branch_state','note','capsule')), branch TEXT NOT NULL DEFAULT '', content TEXT NOT NULL, content_hash TEXT NOT NULL, status TEXT NOT NULL CHECK(status IN ('active','cold')), origin TEXT NOT NULL CHECK(origin IN ('mcp_handoff','mcp_pin','cli_note','telemetry')), source_harness TEXT NOT NULL, source_session TEXT, anchor_commit TEXT, referenced_files TEXT NOT NULL DEFAULT '[]', seen_count INTEGER NOT NULL DEFAULT 1, pinned INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_verified_at INTEGER NOT NULL, UNIQUE(scope, branch, kind, content_hash));
CREATE VIRTUAL TABLE memories_fts USING fts5(content, referenced_files, content='memories', content_rowid='id', tokenize='trigram');
CREATE VIRTUAL TABLE memories_cjk_fts USING fts5(cjk_bigrams, tokenize='unicode61');
CREATE TABLE memory_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO memory_meta (key, value) VALUES ('cjk_fts_ready', '1');
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); DELETE FROM memories_cjk_fts WHERE rowid = old.id; END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TABLE session_cursors (harness TEXT NOT NULL, session_id TEXT NOT NULL, seeded INTEGER NOT NULL DEFAULT 0, last_seen_at INTEGER NOT NULL, transcript_path TEXT, byte_offset INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (harness, session_id));
CREATE TABLE command_observations (id INTEGER PRIMARY KEY AUTOINCREMENT, cmd_norm TEXT NOT NULL, base_cmd TEXT NOT NULL, exit_code INTEGER NOT NULL, stderr_sig TEXT, edited_files TEXT NOT NULL DEFAULT '[]', branch TEXT NOT NULL DEFAULT '', harness TEXT NOT NULL, session_id TEXT NOT NULL, turn_seq INTEGER NOT NULL DEFAULT 0, ts INTEGER NOT NULL);
CREATE INDEX idx_cmd_obs_norm_sess ON command_observations(cmd_norm, exit_code, session_id);
CREATE INDEX idx_cmd_obs_sess_id ON command_observations(session_id, id);
CREATE TABLE injections (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, harness TEXT NOT NULL, session_id TEXT NOT NULL, branch TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL CHECK(trigger IN ('bootstrap','mcp_search')), record_ids TEXT NOT NULL, scores TEXT NOT NULL, est_tokens INTEGER NOT NULL, latency_ms INTEGER NOT NULL);
PRAGMA user_version = 3;";

const V3_MIGRATE_MEMORIES_SQL: &str = "\
DROP TRIGGER IF EXISTS memories_ai;
DROP TRIGGER IF EXISTS memories_ad;
DROP TRIGGER IF EXISTS memories_au;
DROP TABLE IF EXISTS memories_fts;
CREATE TABLE memories_v3 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope TEXT NOT NULL CHECK(scope IN ('repo_durable','branch_ephemeral','handoff_checkpoint')),
    kind TEXT NOT NULL CHECK(kind IN ('habit','gotcha','branch_state','note','capsule')),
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
INSERT INTO memories_v3 (id,scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at)
SELECT id,scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at FROM memories;
DROP TABLE memories;
ALTER TABLE memories_v3 RENAME TO memories;
CREATE VIRTUAL TABLE memories_fts USING fts5(content, referenced_files, content='memories', content_rowid='id', tokenize='trigram');
CREATE VIRTUAL TABLE IF NOT EXISTS memories_cjk_fts USING fts5(cjk_bigrams, tokenize='unicode61');
CREATE TABLE IF NOT EXISTS memory_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); DELETE FROM memories_cjk_fts WHERE rowid = old.id; END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
INSERT INTO memories_fts(memories_fts) VALUES('rebuild');";

const CAPSULE_UPSERT_SQL: &str = "\
INSERT INTO memories (scope,kind,branch,content,content_hash,status,origin,source_harness,source_session,anchor_commit,referenced_files,seen_count,pinned,created_at,updated_at,last_verified_at)
VALUES ('branch_ephemeral','capsule',?1,?2,?3,'active','telemetry',?4,?5,NULL,'[]',1,0,?6,?6,?6)
ON CONFLICT(scope,branch,kind,content_hash) DO UPDATE SET
    status='active',
    origin='telemetry',
    source_harness=excluded.source_harness,
    source_session=COALESCE(excluded.source_session,memories.source_session),
    seen_count=memories.seen_count+1,
    updated_at=excluded.updated_at,
    last_verified_at=excluded.last_verified_at
RETURNING id";

/// Write strategy for `memory_handoff` and `session-memory handoff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HandoffMode {
    #[default]
    Replace,
    Merge,
}

impl HandoffMode {
    /// Parse an optional mode string (`replace` or `merge`), defaulting to `Replace`.
    pub fn parse_opt(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("replace") => Ok(Self::Replace),
            Some("merge") => Ok(Self::Merge),
            Some(other) => Err(format!("Invalid mode: {other} (expected replace or merge)")),
        }
    }
}

fn union_dedup(
    first: &[String],
    second: &[String],
    drop_set: Option<&HashSet<&str>>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in first {
        let t = item.trim();
        if t.is_empty() || drop_set.is_some_and(|ds| ds.contains(t)) {
            continue;
        }
        if seen.insert(t.to_string()) {
            out.push(t.to_string());
        }
    }
    for item in second {
        let t = item.trim();
        if t.is_empty() {
            continue;
        }
        if seen.insert(t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

fn card_chars(card: &HandoffCard) -> usize {
    card.goal.trim().chars().count()
        + card
            .completed
            .iter()
            .chain(&card.blockers)
            .chain(&card.next_steps)
            .map(|s| s.trim().chars().count())
            .sum::<usize>()
}

fn format_handoff_ground_truth(card: &HandoffCard, files: &[String]) -> String {
    let mut out = format!(
        "goal ({} chars): {}\n",
        card.goal.chars().count(),
        card.goal
    );
    for (label, items) in [
        ("completed", card.completed.as_slice()),
        ("blockers", card.blockers.as_slice()),
        ("next_steps", card.next_steps.as_slice()),
        ("referenced_files", files),
    ] {
        if items.is_empty() {
            continue;
        }
        out.push_str(&format!("{label}:\n"));
        for (idx, item) in items.iter().enumerate() {
            out.push_str(&format!("  {}. {item}\n", idx + 1));
        }
    }
    out.trim_end().to_string()
}

/// Result of `save_handoff`: the new row id plus any drop-list items that matched nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffOutcome {
    pub id: i64,
    pub redacted_count: usize,
    pub unmatched_drops: Vec<String>,
}

impl HandoffOutcome {
    /// MCP message suffix naming drop-list items that were not on the card (empty if none).
    pub fn unmatched_note(&self) -> String {
        match self.unmatched_drops.as_slice() {
            [] => String::new(),
            xs => format!("; drop items not on the card: {}", xs.join(" | ")),
        }
    }
}

fn unmatched_drops(old: &HandoffCard, drops: &[String]) -> Vec<String> {
    let on_card: HashSet<&str> = [&old.completed, &old.blockers, &old.next_steps]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .collect();
    drops
        .iter()
        .filter(|d| !on_card.contains(d.as_str()))
        .cloned()
        .collect()
}

fn merge_cards(old: &HandoffCard, new: &HandoffCard, drops: &HashSet<&str>) -> HandoffCard {
    let goal = if new.goal.is_empty() {
        old.goal.clone()
    } else if old.goal.is_empty() || old.goal == new.goal || new.goal.contains(&old.goal) {
        new.goal.clone()
    } else if old.goal.contains(&new.goal) {
        old.goal.clone()
    } else {
        format!("{}; {}", old.goal, new.goal)
    };
    let mut done_set: HashSet<&str> = new.completed.iter().map(String::as_str).collect();
    done_set.extend(drops);
    HandoffCard {
        goal,
        completed: union_dedup(&old.completed, &new.completed, Some(drops)),
        blockers: union_dedup(&old.blockers, &new.blockers, Some(&done_set)),
        next_steps: union_dedup(&old.next_steps, &new.next_steps, Some(&done_set)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertCapsuleInput {
    pub branch: String,
    pub content: String,
    pub source_harness: String,
    pub source_session: Option<String>,
    pub now: i64,
}

/// Upgrade a `memory.db` schema from `user_version = 2` to `user_version = 3` inside `BEGIN IMMEDIATE`.
pub(crate) fn migrate_memory_to_v3(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = tx_imm(conn)?;
    let ver: i64 = tx.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if ver != 2 {
        tx.commit()?;
        return Ok(());
    }
    tx.execute_batch(V3_MIGRATE_MEMORIES_SQL)?;
    let row_count: i64 = tx.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))?;
    let ready = if row_count == 0 { "1" } else { "0" };
    tx.execute(
        "INSERT INTO memory_meta (key, value) VALUES ('cjk_fts_ready', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [ready],
    )?;
    tx.execute_batch("PRAGMA user_version = 3;")?;
    tx.commit()?;
    Ok(())
}

/// Synchronize a single row in `memories_cjk_fts` inside an active write transaction.
pub(crate) fn sync_cjk_bigram_tx(
    tx: &Transaction<'_>,
    enabled: bool,
    id: i64,
    content: &str,
    referenced_files: &[String],
) -> Result<(), StoreError> {
    let ver: i64 = tx.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if ver < 3 {
        return Ok(());
    }
    tx.execute("DELETE FROM memories_cjk_fts WHERE rowid = ?1", [id])?;
    if enabled {
        let combined = if referenced_files.is_empty() {
            content.to_string()
        } else {
            format!("{content}\n{}", referenced_files.join(" "))
        };
        let bigrams = cjk::extract_cjk_bigrams(&combined);
        if !bigrams.is_empty() {
            tx.execute(
                "INSERT INTO memories_cjk_fts(rowid, cjk_bigrams) VALUES (?1, ?2)",
                params![id, bigrams],
            )?;
        }
    } else {
        tx.execute(
            "UPDATE memory_meta SET value = '0' WHERE key = 'cjk_fts_ready' AND value = '1'",
            [],
        )?;
    }
    Ok(())
}

impl MemoryStore {
    /// Return true when write-time CJK bigram FTS5 indexing/querying is enabled on this store.
    pub fn cjk_bigram_fts(&self) -> bool {
        self.cjk_bigram_fts
    }

    /// Enable or disable write-time CJK bigram FTS5 indexing/querying on this store handle.
    pub fn set_cjk_bigram_fts(&mut self, enabled: bool) {
        self.cjk_bigram_fts = enabled;
    }

    /// Return true if `schema_version >= 3` and `memory_meta['cjk_fts_ready'] == '1'`.
    pub fn is_cjk_fts_ready(&self) -> Result<bool, StoreError> {
        if self.schema_version()? < 3 {
            return Ok(false);
        }
        let val: Option<String> = self
            .conn()
            .query_row(
                "SELECT value FROM memory_meta WHERE key = 'cjk_fts_ready'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.as_deref() == Some("1"))
    }

    /// Rebuild or clear `memories_cjk_fts` across all existing `memories` rows atomically.
    pub fn rebuild_cjk_bigrams(&mut self, enabled: bool) -> Result<usize, StoreError> {
        if self.schema_version()? < 3 {
            return Err(StoreError::Config(ConfigError::UnknownEnumValue(
                "reindex requires schema v3".to_string(),
            )));
        }
        let db_path = self.db_path().to_path_buf();
        let tx = tx_imm(self.conn_mut())?;
        tx.execute("DELETE FROM memories_cjk_fts", [])?;
        let mut indexed = 0usize;
        if enabled {
            let mut rows = Vec::new();
            {
                let mut stmt = tx.prepare(
                    "SELECT id, content, referenced_files FROM memories ORDER BY id ASC",
                )?;
                let iter = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                for item in iter {
                    rows.push(item?);
                }
            }
            for (id, content, files_json) in rows {
                let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
                let combined = if files.is_empty() {
                    content
                } else {
                    format!("{content}\n{}", files.join(" "))
                };
                let bigrams = cjk::extract_cjk_bigrams(&combined);
                if !bigrams.is_empty() {
                    tx.execute(
                        "INSERT INTO memories_cjk_fts(rowid, cjk_bigrams) VALUES (?1, ?2)",
                        params![id, bigrams],
                    )?;
                    indexed += 1;
                }
            }
            tx.execute(
                "INSERT INTO memory_meta (key, value) VALUES ('cjk_fts_ready', '1') ON CONFLICT(key) DO UPDATE SET value='1'",
                [],
            )?;
        } else {
            tx.execute(
                "INSERT INTO memory_meta (key, value) VALUES ('cjk_fts_ready', '0') ON CONFLICT(key) DO UPDATE SET value='0'",
                [],
            )?;
        }
        tx.commit()?;
        set_db_perms(&db_path);
        self.cjk_bigram_fts = enabled;
        Ok(indexed)
    }

    /// Upsert a sanitized rolling prompt capsule on `branch` and enforce per-branch and total ring buffers.
    pub fn upsert_capsule(
        &mut self,
        input: &UpsertCapsuleInput,
    ) -> Result<UpsertOutcome, StoreError> {
        if self.schema_version()? < 3 {
            return Err(StoreError::Config(ConfigError::UnknownEnumValue(
                "capsule requires schema v3".to_string(),
            )));
        }
        let (clean, redacted_count) = hygiene::sanitize_content(input.content.trim());
        let bounded = hygiene::truncate_utf8_chars(clean.trim(), MAX_CAPSULE_CHARS);
        let body = bounded.trim();
        let hash = sha256_hex(body);
        let cjk_enabled = self.cjk_bigram_fts();
        let db_path = self.db_path().to_path_buf();
        let tx = tx_imm(self.conn_mut())?;
        let id: i64 = tx.query_row(
            CAPSULE_UPSERT_SQL,
            params![
                &input.branch,
                body,
                hash,
                &input.source_harness,
                input.source_session.as_deref(),
                input.now
            ],
            |r| r.get(0),
        )?;
        sync_cjk_bigram_tx(&tx, cjk_enabled, id, body, &[])?;
        tx.execute(
            "DELETE FROM memories WHERE kind='capsule' AND pinned=0 AND branch=?1 AND id NOT IN (SELECT id FROM memories WHERE kind='capsule' AND pinned=0 AND branch=?1 ORDER BY updated_at DESC, id DESC LIMIT ?2)",
            params![&input.branch, MAX_CAPSULES_PER_BRANCH as i64],
        )?;
        tx.execute(
            "DELETE FROM memories WHERE kind='capsule' AND pinned=0 AND id NOT IN (SELECT id FROM memories WHERE kind='capsule' AND pinned=0 ORDER BY updated_at DESC, id DESC LIMIT ?1)",
            params![MAX_CAPSULES_TOTAL as i64],
        )?;
        tx.commit()?;
        set_db_perms(&db_path);
        Ok(UpsertOutcome { id, redacted_count })
    }

    /// Return up to `limit` newest active rolling prompt capsules on `branch` (empty on `< v3`).
    pub fn list_recent_branch_capsules(
        &self,
        branch: &str,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StoreError> {
        if self.schema_version()? < 3 || limit == 0 {
            return Ok(Vec::new());
        }
        let q = "WHERE scope='branch_ephemeral' AND kind='capsule' AND branch=?1 AND status='active' ORDER BY updated_at DESC, id DESC LIMIT ?2";
        let lim = limit as i64;
        self.query_mem(q, &[&branch, &lim])
    }

    /// Save a handoff card using `Replace` (overwrite) or atomic `Merge` (union with active card).
    pub fn save_handoff(
        &mut self,
        i: &ReplaceHandoffInput,
        mode: HandoffMode,
        drop_list: &[String],
    ) -> Result<HandoffOutcome, StoreError> {
        if mode == HandoffMode::Replace {
            if drop_list.iter().any(|d| !d.trim().is_empty()) {
                return Err(StoreError::DropListNeedsMerge);
            }
            let o = self.replace_handoff(i)?;
            return Ok(HandoffOutcome {
                id: o.id,
                redacted_count: o.redacted_count,
                unmatched_drops: Vec::new(),
            });
        }
        let mut seen = HashSet::new();
        let drops: Vec<String> = san_many(drop_list, &mut 0)
            .into_iter()
            .filter(|d| seen.insert(d.clone()))
            .collect();
        let drop_set: HashSet<&str> = drops.iter().map(String::as_str).collect();
        let (g, mut red) = hygiene::sanitize_content(i.card.goal.trim());
        let incoming = HandoffCard {
            goal: g.trim().into(),
            completed: san_many(&i.card.completed, &mut red),
            blockers: san_many(&i.card.blockers, &mut red),
            next_steps: san_many(&i.card.next_steps, &mut red),
        };
        let in_files = hygiene::sanitize_referenced_files(&i.referenced_files);
        let cjk_enabled = self.cjk_bigram_fts();
        let db_path = self.db_path().to_path_buf();

        let tx = tx_imm(self.conn_mut())?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT content, referenced_files FROM memories WHERE scope='handoff_checkpoint' AND branch=?1 AND status='active' ORDER BY updated_at DESC, id DESC LIMIT 1",
                [&i.branch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let (merged, final_files, unmatched) = match existing {
            None => (incoming, in_files, drops.clone()),
            Some((old_json, old_files_json)) => {
                let old_card: HandoffCard =
                    serde_json::from_str(&old_json).unwrap_or_else(|_| HandoffCard {
                        goal: old_json.trim().to_string(),
                        completed: Vec::new(),
                        blockers: Vec::new(),
                        next_steps: Vec::new(),
                    });
                let old_files: Vec<String> =
                    serde_json::from_str(&old_files_json).unwrap_or_default();
                let mut files =
                    hygiene::sanitize_referenced_files(&union_dedup(&old_files, &in_files, None));
                files.truncate(MAX_REFERENCED_FILES);
                let unmatched = unmatched_drops(&old_card, &drops);
                (
                    merge_cards(&old_card, &incoming, &drop_set),
                    files,
                    unmatched,
                )
            }
        };

        let actual = card_chars(&merged);
        if actual > MAX_HANDOFF_CHARS {
            return Err(StoreError::HandoffTooLong {
                actual,
                max: MAX_HANDOFF_CHARS,
                ground_truth: format_handoff_ground_truth(&merged, &final_files),
            });
        }

        let js = serde_json::to_string(&merged)?;
        let fj = serde_json::to_string(&final_files)?;
        let hash = sha256_hex(&js);
        tx.execute(
            "UPDATE memories SET status='cold',updated_at=?1 WHERE scope='handoff_checkpoint' AND branch=?2 AND status='active'",
            params![i.now, &i.branch],
        )?;
        let id: i64 = tx.query_row(
            UPSERT_SQL,
            params![
                "handoff_checkpoint",
                "branch_state",
                &i.branch,
                &js,
                &hash,
                "mcp_handoff",
                &i.source_harness,
                i.source_session.as_deref(),
                i.anchor_commit.as_deref(),
                &fj,
                0i64,
                i.now
            ],
            |r| r.get(0),
        )?;
        sync_cjk_bigram_tx(&tx, cjk_enabled, id, &js, &final_files)?;
        tx.commit()?;
        set_db_perms(&db_path);
        Ok(HandoffOutcome {
            id,
            redacted_count: red,
            unmatched_drops: unmatched,
        })
    }
}
