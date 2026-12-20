use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::cargo::cargo_bin_cmd;
use rusqlite::Connection;
use tempfile::TempDir;

use session_memory::config::{MemoryKind, MemoryOrigin, MemoryScope};
use session_memory::git::{self, WorkspaceInfo};
use session_memory::retrieve::{self, SearchParams};
use session_memory::store::{MemoryStore, OpenMode, UpsertMemoryInput};
use session_memory::store_v3::UpsertCapsuleInput;

struct CjkTestEnv {
    _tmp: TempDir,
    xdg_data: PathBuf,
    xdg_runtime: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl CjkTestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let xdg_data = tmp.path().join("xdg-data");
        let xdg_runtime = tmp.path().join("xdg-runtime");
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).expect("mkdir home");
        init_repo(&repo);
        Self {
            _tmp: tmp,
            xdg_data,
            xdg_runtime,
            home,
            repo,
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.xdg_data.join("session-memory")
    }

    fn write_config(&self, cjk_bigram_fts: bool) {
        fs::create_dir_all(self.data_dir()).expect("mkdir data");
        fs::write(
            self.data_dir().join("config.json"),
            format!(r#"{{"cjk_bigram_fts": {cjk_bigram_fts}}}"#),
        )
        .expect("write config");
    }

    fn cmd(&self) -> assert_cmd::Command {
        let mut c = cargo_bin_cmd!("session-memory");
        c.env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
            .env("HOME", &self.home)
            .env_remove("SESSION_MEMORY_DISABLED")
            .env_remove("SESSION_MEMORY_INJECT")
            .current_dir(&self.repo);
        c
    }

    fn run_cli(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).assert().success();
        String::from_utf8(out.get_output().stdout.clone()).expect("utf8 stdout")
    }

    fn ws(&self) -> WorkspaceInfo {
        git::resolve_workspace(&self.repo, true)
    }

    fn open_store(&self, mode: OpenMode) -> MemoryStore {
        let ws = self.ws();
        MemoryStore::open(&self.data_dir(), &ws.workspace_id, mode)
            .expect("open store")
            .0
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(dir.join("src/lib.rs"), "pub fn ok() {}\n").expect("write lib");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test User"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(dir, &["add", "."]);
    git_ok(dir, &["commit", "-m", "init"]);
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn upsert_note(store: &mut MemoryStore, content: &str, files: &[&str], now: i64) -> i64 {
    store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Note,
            branch: String::new(),
            content: content.to_string(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: files.iter().map(|s| (*s).to_string()).collect(),
            pinned: false,
            now,
        })
        .expect("upsert note")
        .id
}

fn create_v2_db(path: &Path, populate: bool) -> Vec<i64> {
    let conn = Connection::open(path).expect("open v2");
    conn.execute_batch(
        "\
CREATE TABLE memories (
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
CREATE VIRTUAL TABLE memories_fts USING fts5(content, referenced_files, content='memories', content_rowid='id', tokenize='trigram');
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN INSERT INTO memories_fts(memories_fts, rowid, content, referenced_files) VALUES ('delete', old.id, old.content, old.referenced_files); INSERT INTO memories_fts(rowid, content, referenced_files) VALUES (new.id, new.content, new.referenced_files); END;
CREATE TABLE session_cursors (harness TEXT NOT NULL, session_id TEXT NOT NULL, seeded INTEGER NOT NULL DEFAULT 0, last_seen_at INTEGER NOT NULL, transcript_path TEXT, byte_offset INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (harness, session_id));
CREATE TABLE command_observations (id INTEGER PRIMARY KEY AUTOINCREMENT, cmd_norm TEXT NOT NULL, base_cmd TEXT NOT NULL, exit_code INTEGER NOT NULL, stderr_sig TEXT, edited_files TEXT NOT NULL DEFAULT '[]', branch TEXT NOT NULL DEFAULT '', harness TEXT NOT NULL, session_id TEXT NOT NULL, turn_seq INTEGER NOT NULL DEFAULT 0, ts INTEGER NOT NULL);
CREATE TABLE injections (id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, harness TEXT NOT NULL, session_id TEXT NOT NULL, branch TEXT NOT NULL DEFAULT '', trigger TEXT NOT NULL CHECK(trigger IN ('bootstrap','mcp_search')), record_ids TEXT NOT NULL, scores TEXT NOT NULL, est_tokens INTEGER NOT NULL, latency_ms INTEGER NOT NULL);
PRAGMA user_version = 2;",
    )
    .expect("v2 ddl");

    let mut ids = Vec::new();
    if populate {
        conn.execute(
            "INSERT INTO memories (id,scope,kind,branch,content,content_hash,status,origin,source_harness,referenced_files,created_at,updated_at,last_verified_at) VALUES (10,'repo_durable','note','','快取策略需要檢查權限','h10','active','cli_note','cli','[]',1700000000,1700000000,1700000000)",
            [],
        )
        .expect("ins 10");
        conn.execute(
            "INSERT INTO memories (id,scope,kind,branch,content,content_hash,status,origin,source_harness,referenced_files,created_at,updated_at,last_verified_at) VALUES (25,'branch_ephemeral','branch_state','main','測試 ci 管線設定','h25','active','telemetry','claude','[\"src/ci.rs\"]',1700000001,1700000001,1700000001)",
            [],
        )
        .expect("ins 25");
        ids.extend([10, 25]);
    }
    ids
}

#[test]
fn cjk_bigram_fts_gating_short_queries_instr_fallback_and_toggle_cleanup() {
    let env = CjkTestEnv::new();
    let ws = env.ws();
    let now = 1_700_010_000i64;

    // Default config has cjk_bigram_fts = false: writes leave memories_cjk_fts empty.
    {
        let mut st_off = env.open_store(OpenMode::Write);
        assert!(!st_off.cjk_bigram_fts());
        upsert_note(&mut st_off, "預設停用時的快取筆記", &[], now);
        let cjk_cnt: i64 = st_off
            .conn()
            .query_row("SELECT COUNT(*) FROM memories_cjk_fts", [], |r| r.get(0))
            .expect("cnt off");
        assert_eq!(cjk_cnt, 0);
        // Short CJK still works via instr() fallback.
        let r = retrieve::search_memories(
            &st_off,
            &ws,
            &SearchParams {
                query: "快取".to_string(),
                ..Default::default()
            },
            now,
        )
        .expect("search off");
        assert_eq!(r.hits.len(), 1);
    }

    // Enable cjk_bigram_fts in config.json and write new records + reindex.
    env.write_config(true);
    {
        let mut st_on = env.open_store(OpenMode::Write);
        assert!(st_on.cjk_bigram_fts());
        let id_perm = upsert_note(
            &mut st_on,
            "檢查權限與快取失效處理",
            &["docs/測試指引.md"],
            now + 1,
        );
        let id_single = upsert_note(&mut st_on, "更新書本目錄並執行 cargo test -q", &[], now + 2);
        let id_ci = upsert_note(&mut st_on, "Run ci workflow checks", &[], now + 3);
        let indexed = st_on.rebuild_cjk_bigrams(true).expect("rebuild");
        assert!(indexed >= 2);
        assert!(st_on.is_cjk_fts_ready().expect("ready"));

        // Verify bigrams were materialized in memories_cjk_fts for short 2-char CJK queries.
        let bigrams: String = st_on
            .conn()
            .query_row(
                "SELECT cjk_bigrams FROM memories_cjk_fts WHERE rowid = ?1",
                [id_perm],
                |r| r.get(0),
            )
            .expect("row bigrams");
        assert!(bigrams.contains("權限"));
        assert!(bigrams.contains("快取"));
        assert!(bigrams.contains("測試"));

        for kw in ["快取", "權限", "測試"] {
            let res = retrieve::search_memories(
                &st_on,
                &ws,
                &SearchParams {
                    query: kw.to_string(),
                    ..Default::default()
                },
                now + 5,
            )
            .expect("cjk search");
            assert!(
                res.record_ids.contains(&id_perm),
                "expected {id_perm} for keyword {kw}, got {:?}",
                res.record_ids
            );
        }

        // 1-char CJK ("書") and short ASCII ("-q", "ci") must still hit via instr() fallback.
        let single_res = retrieve::search_memories(
            &st_on,
            &ws,
            &SearchParams {
                query: "書".to_string(),
                ..Default::default()
            },
            now + 5,
        )
        .expect("1-char cjk");
        assert_eq!(single_res.record_ids, vec![id_single]);

        let q_res = retrieve::search_memories(
            &st_on,
            &ws,
            &SearchParams {
                query: "-q".to_string(),
                ..Default::default()
            },
            now + 5,
        )
        .expect("short ascii -q");
        assert_eq!(q_res.record_ids, vec![id_single]);

        let ci_res = retrieve::search_memories(
            &st_on,
            &ws,
            &SearchParams {
                query: "ci".to_string(),
                ..Default::default()
            },
            now + 5,
        )
        .expect("short ascii ci");
        assert_eq!(ci_res.record_ids, vec![id_ci]);

        // Toggle off and mutate existing row -> clears its memories_cjk_fts entry & sets cjk_fts_ready='0'.
        st_on.set_cjk_bigram_fts(false);
        let updated_id = upsert_note(
            &mut st_on,
            "檢查權限與快取失效處理",
            &["docs/新版.md"],
            now + 10,
        );
        assert_eq!(updated_id, id_perm);
        assert!(!st_on.is_cjk_fts_ready().expect("not ready after off write"));
        let row_after_off: i64 = st_on
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM memories_cjk_fts WHERE rowid = ?1",
                [id_perm],
                |r| r.get(0),
            )
            .expect("count after off");
        assert_eq!(row_after_off, 0);

        // Toggle back on: because cjk_fts_ready is '0', instr() still finds unindexed rows without stale hits!
        st_on.set_cjk_bigram_fts(true);
        let stale_check = retrieve::search_memories(
            &st_on,
            &ws,
            &SearchParams {
                query: "測試".to_string(),
                ..Default::default()
            },
            now + 11,
        )
        .expect("no stale hit");
        assert!(!stale_check.record_ids.contains(&id_perm));
        let live_check = retrieve::search_memories(
            &st_on,
            &ws,
            &SearchParams {
                query: "新版".to_string(),
                ..Default::default()
            },
            now + 11,
        )
        .expect("instr fallback while unready");
        assert!(live_check.record_ids.contains(&id_perm));

        // Deleting a record removes its memories_cjk_fts entry via memories_ad trigger.
        st_on.rebuild_cjk_bigrams(true).expect("re-enable");
        assert!(st_on.forget_memory(id_perm).expect("forget"));
        let after_del: i64 = st_on
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM memories_cjk_fts WHERE rowid = ?1",
                [id_perm],
                |r| r.get(0),
            )
            .expect("count after del");
        assert_eq!(after_del, 0);
    }
}

#[test]
fn cli_reindex_flags_and_config_gating_work() {
    let env = CjkTestEnv::new();
    env.run_cli(&["note", "部署權限設定與快取清理"]);
    env.run_cli(&["note", "單元測試流程說明"]);

    // `reindex --cjk-bigram` indexes all existing memories and sets cjk_fts_ready='1'.
    let out_on = env.run_cli(&["reindex", "--cjk-bigram"]);
    assert!(out_on.contains("cjk_fts_ready=1"));
    {
        let st = env.open_store(OpenMode::Read);
        assert!(st.is_cjk_fts_ready().expect("ready"));
        let cnt: i64 = st
            .conn()
            .query_row("SELECT COUNT(*) FROM memories_cjk_fts", [], |r| r.get(0))
            .expect("cnt");
        assert_eq!(cnt, 2);
    }

    // `reindex --clear` wipes memories_cjk_fts and sets cjk_fts_ready='0'.
    let out_clear = env.run_cli(&["reindex", "--clear"]);
    assert!(out_clear.contains("cjk_fts_ready=0"));
    {
        let st = env.open_store(OpenMode::Read);
        assert!(!st.is_cjk_fts_ready().expect("cleared"));
        let cnt: i64 = st
            .conn()
            .query_row("SELECT COUNT(*) FROM memories_cjk_fts", [], |r| r.get(0))
            .expect("cnt");
        assert_eq!(cnt, 0);
    }

    // `reindex` without flags follows config.json (`cjk_bigram_fts: true`).
    env.write_config(true);
    let out_cfg = env.run_cli(&["reindex"]);
    assert!(out_cfg.contains("cjk_fts_ready=1"));
    let st = env.open_store(OpenMode::Read);
    assert!(st.is_cjk_fts_ready().expect("ready from cfg"));
}

#[test]
fn v2_to_v3_migration_preserves_ids_and_read_mode_stays_safe_on_unmigrated_v1_and_v2() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("xdg-data").join("session-memory");
    fs::create_dir_all(&data_dir).expect("mkdir data");
    fs::write(data_dir.join("config.json"), r#"{"cjk_bigram_fts": true}"#).expect("cfg");

    let ws = WorkspaceInfo {
        canon_cwd: tmp.path().to_path_buf(),
        main_root: tmp.path().to_path_buf(),
        workspace_id: "ws_v3_mig".to_string(),
        branch: "main".to_string(),
        head_sha: Some("abc1234".to_string()),
        is_git: true,
        is_detached: false,
        dirty_count: 0,
        dirty_paths: vec![],
        recent_subjects: vec![],
    };

    // 1. OpenMode::Read on unmigrated v1 DB with cjk_bigram_fts=true must stay v1 and search cleanly.
    let v1_path = tmp.path().join("v1.db");
    fs::copy(fixture_path("v1_populated.sqlite"), &v1_path).expect("copy v1");
    {
        let (ro_v1, _) =
            MemoryStore::open_at(&v1_path, Some(&data_dir), &ws.workspace_id, OpenMode::Read)
                .expect("open v1 ro");
        assert!(ro_v1.cjk_bigram_fts());
        assert_eq!(ro_v1.schema_version().expect("v1"), 1);
        assert!(!ro_v1.is_cjk_fts_ready().expect("v1 not ready"));
        let hits = retrieve::search_memories(
            &ro_v1,
            &ws,
            &SearchParams {
                query: "fsmonitor".to_string(),
                ..Default::default()
            },
            1_700_000_000,
        )
        .expect("search v1 ro");
        assert!(!hits.hits.is_empty());
    }

    // 2. Populated v2 DB: OpenMode::Read stays v2 and searches without "no such table: memory_meta".
    let v2_path = tmp.path().join("v2_pop.db");
    let before_ids = create_v2_db(&v2_path, true);
    {
        let (ro_v2, _) =
            MemoryStore::open_at(&v2_path, Some(&data_dir), &ws.workspace_id, OpenMode::Read)
                .expect("open v2 ro");
        assert_eq!(ro_v2.schema_version().expect("v2"), 2);
        assert!(!ro_v2.is_cjk_fts_ready().expect("v2 not ready"));
        let hits = retrieve::search_memories(
            &ro_v2,
            &ws,
            &SearchParams {
                query: "快取".to_string(),
                ..Default::default()
            },
            1_700_000_000,
        )
        .expect("search v2 ro");
        assert_eq!(hits.record_ids, vec![10]);
        let caps = ro_v2
            .list_recent_branch_capsules("main", 3)
            .expect("v2 caps empty");
        assert!(caps.is_empty());
    }

    // 3. OpenMode::Write migrates populated v2 DB to v3 preserving exact IDs, sets cjk_fts_ready='0',
    // widens CHECK for kind='capsule', and allows reindex to populate memories_cjk_fts.
    {
        let (mut rw_v2, created) =
            MemoryStore::open_at(&v2_path, Some(&data_dir), &ws.workspace_id, OpenMode::Write)
                .expect("migrate v2->v3");
        assert!(!created);
        assert_eq!(rw_v2.schema_version().expect("v3"), 3);
        assert_eq!(rw_v2.quick_check().expect("qc"), vec!["ok"]);
        assert!(!rw_v2
            .is_cjk_fts_ready()
            .expect("populated migration sets 0"));

        let mut stmt = rw_v2
            .conn()
            .prepare("SELECT id FROM memories ORDER BY id ASC")
            .expect("ids");
        let after_ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))
            .expect("map")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(after_ids, before_ids);
        drop(stmt);

        // Capsule insertion works after v2->v3 CHECK widening.
        rw_v2
            .upsert_capsule(&UpsertCapsuleInput {
                branch: "main".to_string(),
                content: "Migrated v3 capsule entry".to_string(),
                source_harness: "claude".to_string(),
                source_session: Some("s-mig".to_string()),
                now: 1_700_000_100,
            })
            .expect("insert capsule after v3 migration");

        let indexed = rw_v2.rebuild_cjk_bigrams(true).expect("reindex");
        assert_eq!(indexed, 2);
        assert!(rw_v2.is_cjk_fts_ready().expect("ready after reindex"));
    }

    // 4. Empty v2 DB migrated to v3 initializes cjk_fts_ready = '1'.
    let empty_v2 = tmp.path().join("v2_empty.db");
    create_v2_db(&empty_v2, false);
    let (rw_empty, _) = MemoryStore::open_at(
        &empty_v2,
        Some(&data_dir),
        &ws.workspace_id,
        OpenMode::Write,
    )
    .expect("migrate empty v2->v3");
    assert_eq!(rw_empty.schema_version().expect("v3"), 3);
    assert!(rw_empty.is_cjk_fts_ready().expect("empty migration sets 1"));
}
