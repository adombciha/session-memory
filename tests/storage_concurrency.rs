use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::params;
use tempfile::TempDir;

use session_memory::config::{
    append_diag_event, workspace_dir, DiagEvent, HandoffCard, MemoryKind, MemoryOrigin,
    MemoryScope, MemoryStatus, DIAG_MAX_BYTES, MAX_CORRUPT_SNAPSHOTS, MAX_INJECTIONS_AUDIT_ROWS,
    MAX_SNIPPET_BYTES,
};
use session_memory::store::{
    list_workspaces, quick_check_registry, upsert_workspace, MemoryStore, OpenMode,
    ReplaceHandoffInput, StoreError, UpsertMemoryInput,
};

fn db_total_bytes(db_path: &Path) -> u64 {
    let main_len = fs::metadata(db_path).map_or(0, |m| m.len());
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_len = fs::metadata(Path::new(&wal_os)).map_or(0, |m| m.len());
    main_len + wal_len
}

fn upsert_with_retry(store: &mut MemoryStore, input: &UpsertMemoryInput) -> i64 {
    for _ in 0..30 {
        match store.upsert_memory(input) {
            Ok(out) => return out.id,
            Err(e) if e.is_busy() => thread::sleep(std::time::Duration::from_millis(5)),
            Err(e) => panic!("unexpected upsert error: {e}"),
        }
    }
    panic!("upsert_memory remained busy after retries");
}

fn replace_handoff_with_retry(store: &mut MemoryStore, input: &ReplaceHandoffInput) -> i64 {
    for _ in 0..30 {
        match store.replace_handoff(input) {
            Ok(out) => return out.id,
            Err(e) if e.is_busy() => thread::sleep(std::time::Duration::from_millis(5)),
            Err(e) => panic!("unexpected replace_handoff error: {e}"),
        }
    }
    panic!("replace_handoff remained busy after retries");
}

fn mem_input(
    scope: MemoryScope,
    kind: MemoryKind,
    branch: &str,
    content: &str,
    pinned: bool,
    now: i64,
) -> UpsertMemoryInput {
    UpsertMemoryInput {
        scope,
        kind,
        branch: branch.to_string(),
        content: content.to_string(),
        origin: MemoryOrigin::CliNote,
        source_harness: "cli".to_string(),
        source_session: None,
        anchor_commit: None,
        referenced_files: vec![],
        pinned,
        now,
    }
}

fn handoff_input(branch: &str, goal: &str, harness: &str, now: i64) -> ReplaceHandoffInput {
    ReplaceHandoffInput {
        branch: branch.to_string(),
        card: HandoffCard {
            goal: goal.to_string(),
            completed: vec![],
            blockers: vec![],
            next_steps: vec![],
        },
        source_harness: harness.to_string(),
        source_session: None,
        anchor_commit: None,
        referenced_files: vec![],
        now,
    }
}

fn fts_hits(store: &MemoryStore, phrase: &str) -> Vec<i64> {
    let mut stmt = store
        .conn()
        .prepare("SELECT rowid FROM memories_fts WHERE memories_fts MATCH ?1")
        .expect("prepare fts");
    stmt.query_map([format!("\"{phrase}\"")], |r| r.get(0))
        .expect("query fts")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect fts")
}

fn make_filler_payload(idx: usize) -> String {
    // Include varied tokens so FTS5 trigram index grows realistically and each row is unique.
    let mut s = format!("quota-item-{idx:04} ");
    for k in 0..45 {
        s.push_str(&format!("tok{:x}_{:x} ", idx * 31 + k, idx * 17 + k * 3));
    }
    s
}

#[test]
fn schema_permissions_wal_and_fts5_triggers_work() {
    let tmp = TempDir::new().expect("tempdir");
    let dd = tmp.path();
    let ws = "0123456789abcdef";

    let (mut store, created) = MemoryStore::open(dd, ws, OpenMode::Write).expect("open first");
    assert!(created);

    let (_, created_again) = MemoryStore::open(dd, ws, OpenMode::Read).expect("open second");
    assert!(!created_again);

    let user_version: i64 = store
        .conn()
        .query_row("PRAGMA user_version;", [], |r| r.get(0))
        .expect("user_version");
    assert_eq!(user_version, 3);

    let journal_mode: String = store
        .conn()
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .expect("journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let mmap_size: i64 = store
        .conn()
        .query_row("PRAGMA mmap_size;", [], |r| r.get(0))
        .expect("mmap_size");
    assert_eq!(mmap_size, 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws_dir = workspace_dir(dd, ws);
        assert_eq!(
            fs::metadata(&ws_dir).expect("ws dir").permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(store.db_path())
                .expect("db")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // INSERT trigger syncs content and referenced_files into FTS5 trigram index.
    let outcome = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Gotcha,
            branch: "main".to_string(),
            content: "Avoid blocking wal_checkpoint during heavy writes".to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "claude".to_string(),
            source_session: Some("s1".to_string()),
            anchor_commit: None,
            referenced_files: vec!["src/alpha_module.rs".to_string()],
            pinned: false,
            now: 100,
        })
        .expect("insert");

    assert_eq!(fts_hits(&store, "wal_checkpoint"), vec![outcome.id]);
    assert_eq!(fts_hits(&store, "alpha_module"), vec![outcome.id]);

    // UPDATE trigger updates referenced_files in FTS5 when upserting the same content.
    let outcome2 = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Gotcha,
            branch: "main".to_string(),
            content: "Avoid blocking wal_checkpoint during heavy writes".to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "codex".to_string(),
            source_session: Some("s2".to_string()),
            anchor_commit: None,
            referenced_files: vec!["src/beta_engine.rs".to_string()],
            pinned: false,
            now: 200,
        })
        .expect("update upsert");
    assert_eq!(outcome2.id, outcome.id);
    assert!(fts_hits(&store, "alpha_module").is_empty());
    assert_eq!(fts_hits(&store, "beta_engine"), vec![outcome.id]);

    // DELETE trigger removes the row from memories_fts.
    assert!(store.forget_memory(outcome.id).expect("forget"));
    assert!(fts_hits(&store, "wal_checkpoint").is_empty());
    assert_eq!(store.quick_check().expect("quick_check"), vec!["ok"]);

    // Verify registry.sqlite schema, upsert timing/update, and permissions.
    upsert_workspace(dd, ws, Path::new("/tmp/fake-repo"), 1_700_000_000).expect("reg upsert");
    let entries = list_workspaces(dd).expect("list ws");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].workspace_id, ws);
    assert_eq!(entries[0].missing_since, None);
    assert_eq!(quick_check_registry(dd).expect("reg check"), vec!["ok"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dd.join("registry.sqlite"))
                .expect("reg meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn concurrent_wal_writes_preserve_seen_count_and_rotate_handoffs() {
    let tmp = TempDir::new().expect("tempdir");
    let dd = tmp.path().to_path_buf();
    let ws = "fedcba9876543210";

    // Pre-create DB schema before spawning concurrent writers.
    MemoryStore::open(&dd, ws, OpenMode::Write).expect("init open");

    let threads = 6usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);

    for tid in 0..threads {
        let dd_t = dd.clone();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let (mut store, _) = MemoryStore::open(&dd_t, ws, OpenMode::Write).expect("open t");
            bar.wait();

            // Shared repo_durable memory across all threads (tests seen_count atomicity).
            upsert_with_retry(
                &mut store,
                &UpsertMemoryInput {
                    scope: MemoryScope::RepoDurable,
                    kind: MemoryKind::Habit,
                    branch: format!("feat/t-{tid}"),
                    content: "Always run cargo fmt before pushing".to_string(),
                    origin: MemoryOrigin::McpPin,
                    source_harness: "claude".to_string(),
                    source_session: Some(format!("sess-{tid}")),
                    anchor_commit: None,
                    referenced_files: vec![],
                    pinned: tid == 0,
                    now: 1_000 + tid as i64,
                },
            );

            // Unique per-thread memory.
            for k in 0..5 {
                upsert_with_retry(
                    &mut store,
                    &mem_input(
                        MemoryScope::BranchEphemeral,
                        MemoryKind::Note,
                        "feat/shared",
                        &format!("thread {tid} note {k}"),
                        false,
                        2_000 + (tid * 10 + k) as i64,
                    ),
                );
            }

            // Concurrent replace_handoff on the same branch.
            replace_handoff_with_retry(
                &mut store,
                &ReplaceHandoffInput {
                    branch: "feat/shared".to_string(),
                    card: HandoffCard {
                        goal: format!("Concurrent handoff goal from thread {tid}"),
                        completed: vec![format!("step {tid}")],
                        blockers: vec![],
                        next_steps: vec![format!("next {tid}")],
                    },
                    source_harness: "agy".to_string(),
                    source_session: Some(format!("conv-{tid}")),
                    anchor_commit: None,
                    referenced_files: vec![],
                    now: 3_000 + tid as i64,
                },
            );
        }));
    }

    for h in handles {
        h.join().expect("thread join");
    }

    let (store, _) = MemoryStore::open(&dd, ws, OpenMode::Read).expect("verify open");
    assert_eq!(store.quick_check().expect("quick_check"), vec!["ok"]);

    let repo_rows = store.list_active_repo_durable().expect("repo rows");
    assert_eq!(repo_rows.len(), 1);
    assert_eq!(repo_rows[0].seen_count, threads as i64);
    assert!(repo_rows[0].pinned);
    assert_eq!(repo_rows[0].branch, "");

    let all_rows = store
        .list_memories_for_show(Some("feat/shared"))
        .expect("all");
    let notes_count = all_rows
        .iter()
        .filter(|r| r.scope == MemoryScope::BranchEphemeral)
        .count();
    assert_eq!(notes_count, threads * 5);

    let handoffs: Vec<_> = all_rows
        .iter()
        .filter(|r| r.scope == MemoryScope::HandoffCheckpoint)
        .collect();
    assert_eq!(handoffs.len(), threads);
    let active_handoffs: Vec<_> = handoffs
        .iter()
        .filter(|r| r.status == MemoryStatus::Active)
        .collect();
    let cold_handoffs: Vec<_> = handoffs
        .iter()
        .filter(|r| r.status == MemoryStatus::Cold)
        .collect();
    assert_eq!(active_handoffs.len(), 1);
    assert_eq!(cold_handoffs.len(), threads - 1);
}

#[test]
fn repo_durable_normalizes_branch_to_empty_string() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut store, _) =
        MemoryStore::open(tmp.path(), "ws11223344556677", OpenMode::Write).expect("open");

    let first = store
        .upsert_memory(&mem_input(
            MemoryScope::RepoDurable,
            MemoryKind::Note,
            "feat/worktree-a",
            "Use CARGO_BUILD_JOBS=2 on this machine",
            false,
            10,
        ))
        .expect("first");

    let second = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Note,
            branch: "feat/worktree-b".to_string(),
            content: "Use CARGO_BUILD_JOBS=2 on this machine".to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "claude".to_string(),
            source_session: Some("s-b".to_string()),
            anchor_commit: None,
            referenced_files: vec!["Cargo.toml".to_string()],
            pinned: true,
            now: 20,
        })
        .expect("second");

    assert_eq!(first.id, second.id);
    let rows = store.list_active_repo_durable().expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].branch, "");
    assert_eq!(rows[0].seen_count, 2);
    assert!(rows[0].pinned);
}

#[test]
fn quota_fifo_eviction_vacuums_and_preserves_pinned_active_and_newer_cold() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut store, _) =
        MemoryStore::open(tmp.path(), "ws_quota_00000001", OpenMode::Write).expect("open");

    // 1. Oldest active unpinned row (must NEVER be evicted).
    let active_id = store
        .upsert_memory(&mem_input(
            MemoryScope::RepoDurable,
            MemoryKind::Habit,
            "",
            "Keep active repo durable habit",
            false,
            400,
        ))
        .expect("active")
        .id;

    // 2. Oldest cold PINNED row (updated_at = 500, must NEVER be evicted).
    let cold_pinned_id = store
        .upsert_memory(&mem_input(
            MemoryScope::BranchEphemeral,
            MemoryKind::Gotcha,
            "feat/pinned-cold",
            "Pinned cold gotcha must survive quota eviction",
            true,
            500,
        ))
        .expect("pinned cold")
        .id;
    let keep_only_main: HashSet<String> = ["main".to_string()].into_iter().collect();
    store
        .demote_stale_branches(true, Some(&keep_only_main), 500, false)
        .expect("demote pinned branch");

    // 3. Generate 90 older unpinned cold rows (via replace_handoff rotation, updated_at 1001..=1089)
    //    and 15 newer unpinned cold rows (updated_at 2001..=2015).
    for i in 0..90 {
        store
            .replace_handoff(&handoff_input(
                "feat/old-cold",
                &make_filler_payload(i),
                "claude",
                1000 + i as i64,
            ))
            .expect("old handoff");
    }
    store
        .demote_stale_branches(true, Some(&keep_only_main), 1100, false)
        .expect("demote old cold");

    let mut newest_cold_ids = Vec::new();
    for i in 0..15 {
        let out = store
            .replace_handoff(&handoff_input(
                "feat/new-cold",
                &format!("new cold compact entry {i:02}"),
                "codex",
                2000 + i as i64,
            ))
            .expect("new handoff");
        newest_cold_ids.push(out.id);
    }
    store
        .demote_stale_branches(true, Some(&keep_only_main), 2050, false)
        .expect("demote new cold");

    store
        .checkpoint_wal_truncate()
        .expect("truncate before cap");
    let before_bytes = db_total_bytes(store.db_path());
    assert!(
        before_bytes > 100_000,
        "expected >100KB, got {before_bytes}"
    );

    // Snapshot all unpinned cold rows in exact FIFO order (updated_at ASC, id ASC).
    let pre_cold_order: Vec<(i64, i64)> = {
        let mut stmt = store
            .conn()
            .prepare(
                "SELECT id, updated_at FROM memories WHERE status='cold' AND pinned=0 ORDER BY updated_at ASC, id ASC",
            )
            .expect("prep pre_cold");
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("q")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
    };

    // Synthetic cap roughly half of current size (well above empty-ish 48 KiB floor).
    let synthetic_cap = before_bytes / 2;

    // Dry run must mutate nothing.
    let dry_rep = store
        .enforce_quota_with_limit(synthetic_cap, true)
        .expect("dry run");
    assert!(dry_rep.exceeded);
    assert_eq!(dry_rep.deleted_rows, 0);
    assert!(!dry_rep.vacuumed);
    assert_eq!(db_total_bytes(store.db_path()), before_bytes);

    // Real quota enforcement.
    let rep = store
        .enforce_quota_with_limit(synthetic_cap, false)
        .expect("enforce quota");
    assert!(rep.exceeded);
    assert!(rep.deleted_rows > 0);
    assert!(rep.vacuumed);

    let after_bytes = db_total_bytes(store.db_path());
    assert!(
        after_bytes <= synthetic_cap,
        "after_bytes ({after_bytes}) must be <= synthetic_cap ({synthetic_cap})"
    );

    // Active and cold-pinned rows MUST survive.
    assert!(store
        .get_memory_by_id(active_id)
        .expect("get active")
        .is_some());
    let pinned_rec = store
        .get_memory_by_id(cold_pinned_id)
        .expect("get cold pinned")
        .expect("cold pinned survived");
    assert!(pinned_rec.pinned);
    assert_eq!(pinned_rec.status, MemoryStatus::Cold);

    // Newest cold rows MUST survive.
    for id in &newest_cold_ids {
        assert!(
            store.get_memory_by_id(*id).expect("get newest").is_some(),
            "newest cold row {id} should be preserved"
        );
    }

    // Surviving unpinned cold rows MUST be an exact suffix of pre_cold_order (FIFO).
    let surviving_ids: BTreeSet<i64> = {
        let mut stmt = store
            .conn()
            .prepare("SELECT id FROM memories WHERE status='cold' AND pinned=0")
            .expect("prep surv");
        stmt.query_map([], |r| r.get(0))
            .expect("q")
            .collect::<Result<BTreeSet<_>, _>>()
            .expect("collect")
    };
    let expected_surviving: BTreeSet<i64> = pre_cold_order[rep.deleted_rows..]
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(surviving_ids, expected_surviving);
    assert_eq!(store.quick_check().expect("quick_check"), vec!["ok"]);
}

#[test]
fn corruption_quarantine_moves_sidecars_caps_at_three_and_logs_diag() {
    let tmp = TempDir::new().expect("tempdir");
    let dd = tmp.path();
    let ws = "corrupt_ws_00001";
    let ws_dir = workspace_dir(dd, ws);
    let db_path = ws_dir.join("memory.db");

    for round in 0..5 {
        let (mut store, _) = MemoryStore::open(dd, ws, OpenMode::Write).expect("open valid");
        store
            .upsert_memory(&mem_input(
                MemoryScope::RepoDurable,
                MemoryKind::Note,
                "",
                &format!("pre-corrupt seed {round}"),
                false,
                400 + round,
            ))
            .expect("seed before corrupt");
        store.checkpoint_wal_truncate().expect("ckpt before pin");

        // Keep a read snapshot open so SQLite keeps real -wal and -shm sidecars on disk.
        let (reader, _) = MemoryStore::open(dd, ws, OpenMode::Read).expect("open reader");
        reader
            .conn()
            .execute_batch("BEGIN DEFERRED; SELECT count(*) FROM memories;")
            .expect("pin snapshot");
        store
            .upsert_memory(&mem_input(
                MemoryScope::RepoDurable,
                MemoryKind::Note,
                "",
                &format!("wal-frame {round}"),
                false,
                450 + round,
            ))
            .expect("write wal frame");
        drop(store);

        assert!(ws_dir.join("memory.db-wal").exists());
        assert!(ws_dir.join("memory.db-shm").exists());

        // Corrupt memory.db (alternating SQLITE_NOTADB and SQLITE_CORRUPT).
        if round % 2 == 0 {
            fs::write(&db_path, b"not a sqlite database file!").expect("write notadb");
        } else {
            let mut corrupt = fs::read(&db_path).expect("read valid db");
            if corrupt.len() > 200 {
                corrupt[100..200].fill(0xff);
            }
            fs::write(&db_path, &corrupt).expect("write corrupt");
        }

        let (mut recovered, created) =
            MemoryStore::open(dd, ws, OpenMode::Write).expect("quarantine and recreate");
        drop(reader);
        assert!(created);
        assert_eq!(recovered.quick_check().expect("quick_check"), vec!["ok"]);

        let out = recovered
            .upsert_memory(&mem_input(
                MemoryScope::RepoDurable,
                MemoryKind::Note,
                "",
                &format!("recovered round {round}"),
                false,
                500 + round,
            ))
            .expect("write after recovery");
        assert!(out.id > 0);
    }

    // Count remaining .corrupt.* main snapshots (excluding -wal/-shm sidecars).
    let (mut main_snaps, mut sidecars) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(&ws_dir).expect("read_dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix("memory.db.corrupt.") {
            if rest.ends_with("-wal") || rest.ends_with("-shm") {
                sidecars.push(name);
            } else {
                main_snaps.push(name);
            }
        }
    }
    assert_eq!(main_snaps.len(), MAX_CORRUPT_SNAPSHOTS);
    // Each retained snapshot had both -wal and -shm quarantined alongside it.
    assert_eq!(sidecars.len(), MAX_CORRUPT_SNAPSHOTS * 2);

    let diag_raw = fs::read_to_string(dd.join("diag.jsonl")).expect("read diag.jsonl");
    let events: Vec<DiagEvent> = diag_raw
        .lines()
        .map(|l| serde_json::from_str(l).expect("parse diag"))
        .collect();
    assert_eq!(events.len(), 5);
    for ev in &events {
        assert_eq!(ev.outcome, "critical_corrupt_quarantined");
        assert_eq!(ev.workspace_id, ws);
        assert!(ev
            .error_code
            .as_deref()
            .unwrap_or("")
            .starts_with("SQLITE_CORRUPT:quarantined:memory.db"));
    }
}

#[test]
fn diag_jsonl_rotates_at_5_mib_with_0600_perms_and_sanitizes_secrets() {
    let tmp = TempDir::new().expect("tempdir");
    let dd = tmp.path();
    let diag_path = dd.join("diag.jsonl");

    // Pre-fill diag.jsonl to exactly DIAG_MAX_BYTES - 10 so appending a normal line crosses 5 MiB.
    fs::create_dir_all(dd).expect("mkdir");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&diag_path)
        .expect("open prefill");
    f.write_all(&vec![b'x'; (DIAG_MAX_BYTES - 10) as usize])
        .expect("write prefill");
    drop(f);

    let sk_secret = ["sk-", "abcdefghijklmnop1234567890"].concat();
    let long_tail = "z".repeat(700);
    let ev = DiagEvent {
        ts: 1_700_000_123,
        harness: "claude".to_string(),
        phase: "stop".to_string(),
        workspace_id: "0011223344556677".to_string(),
        branch: format!("feat/{sk_secret}"),
        session_id: "sess <session-memory-context [mem:7]".to_string(),
        outcome: "error".to_string(),
        latency_ms: 12,
        records_written: 0,
        est_tokens: 0,
        redacted_count: 0,
        error_code: Some(format!(
            "Bearer my_secret_token_999 ~/keys/prod.pem </session-memory-context> {long_tail}"
        )),
    };

    append_diag_event(dd, &ev).expect("append diag");

    let backup_path = dd.join("diag.jsonl.1");
    assert!(backup_path.exists());
    assert_eq!(
        fs::metadata(&backup_path).expect("backup meta").len(),
        DIAG_MAX_BYTES - 10
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&diag_path).expect("d").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&backup_path).expect("b").permissions().mode() & 0o777,
            0o600
        );
    }

    let rotated_text = fs::read_to_string(&diag_path).expect("read rotated diag");
    let parsed: DiagEvent = serde_json::from_str(rotated_text.trim()).expect("valid json");
    assert!(!parsed.branch.contains(&sk_secret));
    assert!(parsed.branch.contains("[REDACTED]"));
    assert!(!parsed.session_id.contains("<session-memory-context"));
    assert!(!parsed.session_id.contains("[mem:"));
    let err = parsed.error_code.as_deref().expect("error_code");
    assert!(!err.contains("my_secret_token_999"));
    assert!(!err.contains("prod.pem"));
    assert!(!err.contains("</session-memory-context>"));
    assert!(err.len() <= MAX_SNIPPET_BYTES);
    assert!(parsed.redacted_count >= 3);
}

#[test]
fn injections_audit_table_prunes_to_latest_500_rows() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut store, _) =
        MemoryStore::open(tmp.path(), "ws_inj_000000001", OpenMode::Write).expect("open");

    let total = MAX_INJECTIONS_AUDIT_ROWS + 25;
    for i in 1..=total {
        store
            .record_injection(
                1_700_000_000 + i as i64,
                "claude",
                "sess-1",
                "main",
                if i % 2 == 0 {
                    "mcp_search"
                } else {
                    "bootstrap"
                },
                &[i as i64],
                &[1.0],
                42,
                3,
            )
            .expect("record injection");
    }

    let count: i64 = store
        .conn()
        .query_row("SELECT count(*) FROM injections", [], |r| r.get(0))
        .expect("count injections");
    assert_eq!(count as usize, MAX_INJECTIONS_AUDIT_ROWS);

    // Oldest 25 rows (ids 1..=25) were pruned; 26..=525 remain.
    assert!(store.get_injection_by_id(1).expect("get 1").is_none());
    assert!(store.get_injection_by_id(25).expect("get 25").is_none());
    assert!(store.get_injection_by_id(26).expect("get 26").is_some());
    let last = store
        .get_last_injection()
        .expect("last")
        .expect("some last");
    assert_eq!(last.id, total as i64);

    // Sanity check StoreError::is_busy helper on SQLITE_BUSY / normal errors.
    let err = StoreError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        None,
    ));
    assert!(err.is_busy());
    let _ = store
        .conn()
        .execute("DELETE FROM injections WHERE id = ?1", params![-999]);
}
