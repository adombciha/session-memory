use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use session_memory::config::{
    workspace_dir, HandoffCard, MemoryKind, MemoryOrigin, MemoryScope, MemoryStatus, GC_GRACE_DAYS,
    WAL_PASSIVE_THRESHOLD_BYTES,
};
use session_memory::git::{local_branches, resolve_workspace};
use session_memory::store::{
    get_registry_meta, list_workspaces, run_tombstone_gc, upsert_workspace, MemoryStore, OpenMode,
    ReplaceHandoffInput, UpsertMemoryInput,
};

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git_ok(dir, &["init", "-b", "main"]);
    git_ok(dir, &["config", "user.name", "Test Bot"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    fs::write(dir.join("README.md"), "# demo\n").expect("write readme");
    git_ok(dir, &["add", "README.md"]);
    git_ok(dir, &["commit", "-m", "initial commit"]);
    git_ok(dir, &["rev-parse", "--short", "HEAD"])
}

#[test]
fn linked_worktree_shares_workspace_and_deletion_does_not_tombstone_main_root() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let main_repo = tmp.path().join("main-repo");
    let wt_dir = tmp.path().join("linked-wt");

    init_git_repo(&main_repo);
    git_ok(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/linked",
            wt_dir.to_str().expect("utf8 wt path"),
        ],
    );

    let ws_main = resolve_workspace(&main_repo, false);
    let ws_wt = resolve_workspace(&wt_dir, false);

    assert!(ws_main.is_git);
    assert!(ws_wt.is_git);
    assert_eq!(ws_main.workspace_id, ws_wt.workspace_id);
    assert_eq!(ws_main.main_root, ws_wt.main_root);
    assert_eq!(ws_main.branch, "main");
    assert_eq!(ws_wt.branch, "feat/linked");
    assert_eq!(
        ws_wt.canon_cwd,
        fs::canonicalize(&wt_dir).expect("canon wt")
    );

    // Pin a repo_durable memory from the linked worktree; verify main checkout sees it.
    let (mut wt_store, _) =
        MemoryStore::open(&data_dir, &ws_wt.workspace_id, OpenMode::Write).expect("open wt store");
    wt_store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Habit,
            branch: ws_wt.branch.clone(),
            content: "Shared repo durable habit from linked worktree".to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "claude".to_string(),
            source_session: Some("s-wt".to_string()),
            anchor_commit: ws_wt.head_sha.clone(),
            referenced_files: vec!["README.md".to_string()],
            pinned: true,
            now: 1_700_000_000,
        })
        .expect("upsert from wt");
    upsert_workspace(
        &data_dir,
        &ws_wt.workspace_id,
        &ws_wt.main_root,
        1_700_000_000,
    )
    .expect("register main_root");
    drop(wt_store);

    let (main_store, _) =
        MemoryStore::open(&data_dir, &ws_main.workspace_id, OpenMode::Read).expect("open main");
    let shared = main_store.list_active_repo_durable().expect("list repo");
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].branch, "");
    assert_eq!(
        shared[0].content,
        "Shared repo durable habit from linked worktree"
    );
    drop(main_store);

    // Delete the linked worktree directory; main_root still exists so GC must NOT tombstone it.
    fs::remove_dir_all(&wt_dir).expect("remove linked worktree");
    git_ok(&main_repo, &["worktree", "prune"]);

    let gc_rep = run_tombstone_gc(
        &data_dir,
        GC_GRACE_DAYS,
        1_700_000_100,
        false,
        None,
        false,
        true,
    )
    .expect("gc after wt delete");
    assert_eq!(gc_rep.inspected, 1);
    assert_eq!(gc_rep.marked_missing, 0);
    assert_eq!(gc_rep.purged, 0);

    let workspaces = list_workspaces(&data_dir).expect("list workspaces");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].missing_since, None);
    assert!(workspace_dir(&data_dir, &ws_main.workspace_id)
        .join("memory.db")
        .exists());
}

#[test]
fn detached_head_sets_detached_branch_and_skips_handoff_and_demotion() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let repo = tmp.path().join("repo");
    let short_sha = init_git_repo(&repo);

    git_ok(&repo, &["checkout", "--detach", "HEAD"]);
    let ws = resolve_workspace(&repo, true);
    assert!(ws.is_git);
    assert!(ws.is_detached);
    assert_eq!(ws.branch, format!("detached@{short_sha}"));

    // When is_detached is true, callers skip handoff_checkpoint reads/writes.
    // Verify store-side guard: if a detached@* record exists, stale-branch demotion ignores it.
    let (mut store, _) =
        MemoryStore::open(&data_dir, &ws.workspace_id, OpenMode::Write).expect("open");
    let handoff_id = if !ws.is_detached {
        Some(
            store
                .replace_handoff(&ReplaceHandoffInput {
                    branch: ws.branch.clone(),
                    card: HandoffCard {
                        goal: "should be skipped".to_string(),
                        completed: vec![],
                        blockers: vec![],
                        next_steps: vec![],
                    },
                    source_harness: "claude".to_string(),
                    source_session: None,
                    anchor_commit: None,
                    referenced_files: vec![],
                    now: 100,
                })
                .expect("handoff")
                .id,
        )
    } else {
        None
    };
    assert!(handoff_id.is_none());
    assert!(store.get_active_handoff(&ws.branch).expect("get").is_none());

    // Even if a branch_ephemeral row exists under detached@<sha>, demote_stale_branches ignores detached@*.
    let det_note_id = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::BranchEphemeral,
            kind: MemoryKind::Note,
            branch: ws.branch.clone(),
            content: "Detached inspection note".to_string(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".to_string(),
            source_session: None,
            anchor_commit: ws.head_sha.clone(),
            referenced_files: vec![],
            pinned: false,
            now: 200,
        })
        .expect("det note")
        .id;

    let branches = local_branches(&repo).expect("local_branches");
    assert!(!branches.contains(&ws.branch));
    let demoted = store
        .demote_stale_branches(true, Some(&branches), 300, false)
        .expect("demote");
    assert_eq!(demoted, 0);
    assert_eq!(
        store
            .get_memory_by_id(det_note_id)
            .expect("get det")
            .expect("some")
            .status,
        MemoryStatus::Active
    );
}

#[test]
fn stale_branch_demotion_tracks_for_each_ref_and_skips_when_missing_or_nongit() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);

    // Create a feature branch and switch back to main.
    git_ok(&repo, &["checkout", "-b", "feat/obsolete"]);
    git_ok(&repo, &["checkout", "main"]);

    let ws = resolve_workspace(&repo, false);
    let (mut store, _) =
        MemoryStore::open(&data_dir, &ws.workspace_id, OpenMode::Write).expect("open");

    let stale_note_id = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::BranchEphemeral,
            kind: MemoryKind::Note,
            branch: "feat/obsolete".to_string(),
            content: "Branch ephemeral note on obsolete branch".to_string(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: vec![],
            pinned: false,
            now: 100,
        })
        .expect("stale note")
        .id;

    let stale_handoff_id = store
        .replace_handoff(&ReplaceHandoffInput {
            branch: "feat/obsolete".to_string(),
            card: HandoffCard {
                goal: "Finish obsolete branch".to_string(),
                completed: vec![],
                blockers: vec![],
                next_steps: vec!["cleanup".to_string()],
            },
            source_harness: "claude".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: vec![],
            now: 110,
        })
        .expect("stale handoff")
        .id;

    let main_note_id = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::BranchEphemeral,
            kind: MemoryKind::Note,
            branch: "main".to_string(),
            content: "Main branch note".to_string(),
            origin: MemoryOrigin::CliNote,
            source_harness: "cli".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: vec![],
            pinned: false,
            now: 120,
        })
        .expect("main note")
        .id;

    let main_handoff_id = store
        .replace_handoff(&ReplaceHandoffInput {
            branch: "main".to_string(),
            card: HandoffCard {
                goal: "Main active handoff".to_string(),
                completed: vec![],
                blockers: vec![],
                next_steps: vec![],
            },
            source_harness: "codex".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: vec![],
            now: 130,
        })
        .expect("main handoff")
        .id;

    let repo_id = store
        .upsert_memory(&UpsertMemoryInput {
            scope: MemoryScope::RepoDurable,
            kind: MemoryKind::Habit,
            branch: String::new(),
            content: "Repo durable habit stays active".to_string(),
            origin: MemoryOrigin::McpPin,
            source_harness: "agy".to_string(),
            source_session: None,
            anchor_commit: None,
            referenced_files: vec![],
            pinned: false,
            now: 140,
        })
        .expect("repo durable")
        .id;

    // While feat/obsolete exists, nothing is stale.
    let branches_before = local_branches(&repo).expect("branches before");
    assert!(branches_before.contains("feat/obsolete"));
    assert!(branches_before.contains("main"));
    assert_eq!(
        store
            .demote_stale_branches(true, Some(&branches_before), 200, false)
            .expect("demote before"),
        0
    );

    // Delete feat/obsolete via git.
    git_ok(&repo, &["branch", "-D", "feat/obsolete"]);
    let branches_after = local_branches(&repo).expect("branches after");
    assert!(!branches_after.contains("feat/obsolete"));

    // Skip cleanly when local_branches is None or !is_git.
    assert_eq!(
        store
            .demote_stale_branches(true, None, 210, false)
            .expect("skip none"),
        0
    );
    assert_eq!(
        store
            .demote_stale_branches(false, Some(&branches_after), 210, false)
            .expect("skip non-git"),
        0
    );
    assert_eq!(
        store
            .get_memory_by_id(stale_note_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Active
    );

    // Dry run reports count without mutating.
    assert_eq!(
        store
            .demote_stale_branches(true, Some(&branches_after), 220, true)
            .expect("dry demote"),
        2
    );
    assert_eq!(
        store
            .get_memory_by_id(stale_note_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Active
    );

    // Real demotion moves feat/obsolete rows to cold, leaving main & repo_durable active.
    assert_eq!(
        store
            .demote_stale_branches(true, Some(&branches_after), 230, false)
            .expect("real demote"),
        2
    );
    assert_eq!(
        store
            .get_memory_by_id(stale_note_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Cold
    );
    assert_eq!(
        store
            .get_memory_by_id(stale_handoff_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Cold
    );
    assert_eq!(
        store
            .get_memory_by_id(main_note_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Active
    );
    assert_eq!(
        store
            .get_memory_by_id(main_handoff_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Active
    );
    assert_eq!(
        store
            .get_memory_by_id(repo_id)
            .expect("get")
            .expect("some")
            .status,
        MemoryStatus::Active
    );
}

#[test]
fn two_phase_tombstone_gc_supports_reappear_dry_run_prune_and_stop_throttle() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path().join("data");

    let repo_a = tmp.path().join("repo-a");
    let ws_a = "aaaa1111bbbb2222";
    fs::create_dir_all(&repo_a).expect("mkdir a");
    MemoryStore::open(&data_dir, ws_a, OpenMode::Write).expect("open a");
    upsert_workspace(&data_dir, ws_a, &repo_a, 1_700_000_000).expect("reg a");

    // Delete repo_a and test --dry-run first: mutates nothing.
    fs::remove_dir_all(&repo_a).expect("rm a");
    let dry_rep =
        run_tombstone_gc(&data_dir, 14, 1_700_000_100, false, None, true, false).expect("dry run");
    assert_eq!(dry_rep.marked_missing, 1);
    assert_eq!(dry_rep.purged, 0);
    assert_eq!(
        list_workspaces(&data_dir).expect("list")[0].missing_since,
        None
    );
    assert_eq!(
        get_registry_meta(&data_dir, "last_gc_at").expect("meta"),
        None
    );

    // Phase 1: stamp missing_since = t0.
    let t0 = 1_700_001_000i64;
    let stamp_rep =
        run_tombstone_gc(&data_dir, 14, t0, false, None, false, false).expect("stamp missing");
    assert_eq!(stamp_rep.marked_missing, 1);
    assert_eq!(stamp_rep.purged, 0);
    assert_eq!(
        list_workspaces(&data_dir).expect("list")[0].missing_since,
        Some(t0)
    );
    assert_eq!(
        get_registry_meta(&data_dir, "last_gc_at").expect("meta"),
        Some(t0.to_string())
    );

    // 24h throttle on Stop: run_stop_maintenance within < 86400s skips tombstone GC.
    let (mut store_b, _) =
        MemoryStore::open(&data_dir, "bbbb3333cccc4444", OpenMode::Write).expect("open b");
    let repo_b = tmp.path().join("repo-b");
    fs::create_dir_all(&repo_b).expect("mkdir b");
    upsert_workspace(&data_dir, "bbbb3333cccc4444", &repo_b, t0).expect("reg b");
    fs::remove_dir_all(&repo_b).expect("rm b");

    let throttled_rep = store_b
        .run_stop_maintenance(false, None, 14, t0 + 86_399)
        .expect("stop throttled");
    assert!(throttled_rep.tombstone.skipped_throttled);
    assert_eq!(throttled_rep.tombstone.inspected, 0);
    // repo_b was not marked yet because Stop was throttled.
    let b_entry = list_workspaces(&data_dir)
        .expect("list")
        .into_iter()
        .find(|w| w.workspace_id == "bbbb3333cccc4444")
        .expect("b entry");
    assert_eq!(b_entry.missing_since, None);

    // Reappearing repo_a folder clears missing_since once throttle window passes (>= 86400s).
    fs::create_dir_all(&repo_a).expect("recreate a");
    let after_24h = store_b
        .run_stop_maintenance(false, None, 14, t0 + 86_400)
        .expect("stop unthrottled");
    assert!(!after_24h.tombstone.skipped_throttled);
    assert_eq!(after_24h.tombstone.cleared_missing, 1);
    assert_eq!(after_24h.tombstone.marked_missing, 1);

    let list_mid = list_workspaces(&data_dir).expect("list mid");
    let a_mid = list_mid
        .iter()
        .find(|w| w.workspace_id == ws_a)
        .expect("a mid");
    let b_mid = list_mid
        .iter()
        .find(|w| w.workspace_id == "bbbb3333cccc4444")
        .expect("b mid");
    assert_eq!(a_mid.missing_since, None);
    assert_eq!(b_mid.missing_since, Some(t0 + 86_400));

    // Grace period boundary: 14 days - 1 sec does NOT purge repo_b; >= 14 days DOES purge.
    let b_missing_at = t0 + 86_400;
    let grace_secs = (GC_GRACE_DAYS as i64) * 86_400;
    let before_expiry = run_tombstone_gc(
        &data_dir,
        GC_GRACE_DAYS,
        b_missing_at + grace_secs - 1,
        false,
        None,
        false,
        false,
    )
    .expect("before expiry");
    assert_eq!(before_expiry.purged, 0);
    assert!(workspace_dir(&data_dir, "bbbb3333cccc4444").exists());

    let at_expiry = run_tombstone_gc(
        &data_dir,
        GC_GRACE_DAYS,
        b_missing_at + grace_secs,
        false,
        None,
        false,
        false,
    )
    .expect("at expiry");
    assert_eq!(at_expiry.purged, 1);
    assert!(!workspace_dir(&data_dir, "bbbb3333cccc4444").exists());
    assert!(list_workspaces(&data_dir)
        .expect("list")
        .iter()
        .all(|w| w.workspace_id != "bbbb3333cccc4444"));

    // --prune purges a newly missing main_root immediately (0s grace).
    fs::remove_dir_all(&repo_a).expect("rm a again");
    let prune_rep = run_tombstone_gc(
        &data_dir,
        GC_GRACE_DAYS,
        b_missing_at + grace_secs + 1,
        false,
        None,
        false,
        true,
    )
    .expect("prune immediately");
    assert_eq!(prune_rep.purged, 1);
    assert!(!workspace_dir(&data_dir, ws_a).exists());
    assert!(list_workspaces(&data_dir).expect("final list").is_empty());
}

#[test]
fn wal_passive_checkpoint_triggers_only_above_1_mib() {
    let tmp = TempDir::new().expect("tempdir");
    let data_dir = tmp.path();
    let ws = "wal_test_0000001";

    let (mut store, _) = MemoryStore::open(data_dir, ws, OpenMode::Write).expect("open");
    // Fresh DB has -wal <= 1 MiB, so passive checkpoint should be skipped.
    assert!(!store
        .checkpoint_wal_passive_if_needed()
        .expect("below threshold"));

    // Hold a read connection open while writing so SQLite auto-checkpoint cannot reset -wal.
    let (reader, _) = MemoryStore::open(data_dir, ws, OpenMode::Read).expect("open reader");
    reader
        .conn()
        .execute_batch("BEGIN DEFERRED; SELECT count(*) FROM memories;")
        .expect("pin read snapshot");

    let mut wal_os = store.db_path().as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = Path::new(&wal_os);

    let mut i = 0usize;
    while fs::metadata(wal_path).map_or(0, |m| m.len()) <= WAL_PASSIVE_THRESHOLD_BYTES {
        let payload = format!("wal-fill-{i:04} {}", "x".repeat(3000));
        store
            .upsert_memory(&UpsertMemoryInput {
                scope: MemoryScope::RepoDurable,
                kind: MemoryKind::Note,
                branch: String::new(),
                content: payload,
                origin: MemoryOrigin::CliNote,
                source_harness: "cli".to_string(),
                source_session: None,
                anchor_commit: None,
                referenced_files: vec![],
                pinned: false,
                now: 1_700_000_000 + i as i64,
            })
            .expect("fill wal");
        i += 1;
        assert!(i < 1000, "WAL failed to exceed 1 MiB within 1000 writes");
    }

    reader
        .conn()
        .execute_batch("COMMIT;")
        .expect("release reader");
    drop(reader);

    let wal_len = fs::metadata(wal_path).expect("wal meta").len();
    assert!(wal_len > WAL_PASSIVE_THRESHOLD_BYTES);
    assert!(store
        .checkpoint_wal_passive_if_needed()
        .expect("passive checkpoint"));

    // Stop maintenance also triggers passive checkpoint when -wal > 1 MiB, and skips when <= 1 MiB.
    let empty_branches: HashSet<String> = HashSet::new();
    let stop_rep = store
        .run_stop_maintenance(false, Some(&empty_branches), 14, 1_700_000_500)
        .expect("stop maint");
    let expected_wal = fs::metadata(wal_path).map_or(0, |m| m.len()) > WAL_PASSIVE_THRESHOLD_BYTES;
    assert_eq!(stop_rep.wal_checkpointed, expected_wal);
}
