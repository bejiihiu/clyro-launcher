//! Integration coverage for the database layer.
//!
//! Every test uses a real temp-file or in-memory SQLite database. No network, no mocks.

use std::collections::HashSet;
use std::sync::Arc;

use launcher_db::{
    ArtifactRecord, ArtifactVerificationRecord, BackupJobRecord, BackupKind, Database, DbError,
    DownloadPriority, DownloadSessionRecord, DownloadSessionState, DownloadState,
    DownloadTaskRecord, FilePolicy, GcJobKind, GcJobRecord, InstallationRecord, InstallationState,
    InstallationStepKind, InstallationStepRecord, InstallationStepState,
    InstallationTransactionRecord, InstallationTransactionState, InstanceInstallationRecord,
    InstanceRecord, InstanceState, JobState, MetadataCacheRecord, PackChannel, PackInstallMode,
    PackInstallRecord, PackInstallState, PackRecord, PackReleaseRecord, PackRepositoryRecord,
    PackSourceType, PackSyncStateRecord, RepositoryProviderKind, RuntimeImageType, RuntimeRecord,
    RuntimeSource, StorageCategory, StorageMigrationRecord, StorageMigrationState,
    StorageRootRecord, SyncState, VerificationStatus,
};

fn ts() -> i64 {
    1_700_000_000
}

fn instance(id: &str) -> InstanceRecord {
    InstanceRecord {
        id: id.to_owned(),
        name: format!("Instance {id}"),
        game_version: "1.21.1".to_owned(),
        game_channel: "release".to_owned(),
        loader_id: Some("fabric".to_owned()),
        loader_version: Some("0.16.9".to_owned()),
        state: InstanceState::Created,
        generation: 0,
        created_at: ts(),
        updated_at: ts(),
        last_played_at: None,
    }
}

fn root(id: &str, category: StorageCategory, priority: i64, enabled: bool) -> StorageRootRecord {
    StorageRootRecord {
        id: id.to_owned(),
        name: id.to_owned(),
        path: format!("C:/clyro/storage/{id}"),
        category,
        priority,
        enabled,
        created_at: ts(),
    }
}

fn artifact(id: &str, algorithm: &str, hash: &str) -> ArtifactRecord {
    ArtifactRecord {
        id: id.to_owned(),
        hash_algorithm: algorithm.to_owned(),
        hash: hash.to_owned(),
        size: 1234,
        storage_root_id: None,
        storage_path: format!("objects/sha256/{hash}"),
        verification_status: VerificationStatus::Pending,
        verified_at: None,
        created_at: ts(),
        last_accessed_at: None,
    }
}

fn task(id: &str, destination: &str, priority: DownloadPriority) -> DownloadTaskRecord {
    DownloadTaskRecord {
        id: id.to_owned(),
        session_id: None,
        url: format!("https://example.invalid/{id}"),
        destination: destination.to_owned(),
        expected_size: Some(100),
        expected_sha1: None,
        expected_sha256: Some(format!("sha256-{id}")),
        priority,
        state: DownloadState::Queued,
        downloaded_bytes: 0,
        attempts: 0,
        created_at: ts(),
        updated_at: ts(),
        started_at: None,
        completed_at: None,
        last_error: None,
    }
}

#[tokio::test]
async fn schema_migrates_from_empty_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("launcher.db");

    let db = Database::open(&path).expect("open file db");
    assert_eq!(
        db.schema_version().await.expect("version"),
        launcher_db::supported_version()
    );

    let migrations = db.applied_migrations().await.expect("rows");
    assert_eq!(migrations.len(), 2);
    assert_eq!(migrations[0].name, "core");
    assert_eq!(migrations[1].name, "modpack");
    assert_eq!(migrations[1].version, 2);

    let tables: Vec<String> = db
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
        .await
        .expect("table list");

    for expected in [
        "artifact_references",
        "artifact_verifications",
        "artifacts",
        "backup_jobs",
        "download_sessions",
        "download_tasks",
        "gc_jobs",
        "instance_installations",
        "instance_settings",
        "instances",
        "installation_steps",
        "installation_transactions",
        "installations",
        "metadata_cache",
        "pack_installs",
        "pack_releases",
        "pack_repositories",
        "pack_sync_states",
        "packs",
        "runtime_references",
        "runtimes",
        "schema_migrations",
        "storage_migrations",
        "storage_roots",
    ] {
        assert!(
            tables.iter().any(|name| name == expected),
            "missing table {expected}"
        );
    }

    let journal: String = db
        .call(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
        .await
        .expect("journal mode");
    assert_eq!(journal, "wal");

    drop(db);

    // second open must not re-apply or duplicate anything
    let db = Database::open(&path).expect("reopen");
    assert_eq!(db.schema_version().await.expect("version"), 2);
    assert_eq!(db.applied_migrations().await.expect("rows").len(), 2);
}

#[tokio::test]
async fn instance_crud_settings_and_cascades() {
    let db = Database::open_in_memory().expect("open");

    db.instances()
        .insert(&instance("survival"))
        .await
        .expect("insert");
    db.instances()
        .insert(&instance("creative"))
        .await
        .expect("insert");

    let stored = db
        .instances()
        .get("survival")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(stored, instance("survival"));
    assert_eq!(db.instances().count().await.expect("count"), 2);
    assert_eq!(db.instances().list().await.expect("list").len(), 2);

    let mut ready = instance("survival");
    ready.state = InstanceState::Ready;
    ready.updated_at = ts() + 10;
    db.instances().upsert(&ready).await.expect("upsert");
    assert_eq!(
        db.instances()
            .list_by_state(InstanceState::Ready)
            .await
            .expect("by state")
            .len(),
        1
    );

    assert!(
        db.instances()
            .set_state("survival", InstanceState::Repairing, ts() + 20)
            .await
            .expect("state")
    );
    assert!(
        db.instances()
            .set_generation("survival", 3, ts() + 21)
            .await
            .expect("generation")
    );
    assert!(
        db.instances()
            .touch_last_played("survival", ts() + 22)
            .await
            .expect("played")
    );
    let stored = db
        .instances()
        .get("survival")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(stored.state, InstanceState::Repairing);
    assert_eq!(stored.generation, 3);
    assert_eq!(stored.last_played_at, Some(ts() + 22));

    // settings
    db.instance_settings()
        .put("survival", "memory.max", r#"{"mb":4096}"#, ts())
        .await
        .expect("put");
    db.instance_settings()
        .put("survival", "memory.max", r#"{"mb":8192}"#, ts() + 1)
        .await
        .expect("put");
    let value = db
        .instance_settings()
        .get("survival", "memory.max")
        .await
        .expect("get")
        .expect("value");
    assert_eq!(value, r#"{"mb":8192}"#);
    assert_eq!(
        db.instance_settings()
            .list("survival")
            .await
            .expect("list")
            .len(),
        1
    );
    assert!(
        db.instance_settings()
            .delete("survival", "memory.max")
            .await
            .expect("delete")
    );
    assert!(
        !db.instance_settings()
            .delete("survival", "memory.max")
            .await
            .expect("delete")
    );

    // installation head, journal, steps and transaction
    let installation = InstallationRecord {
        id: "inst-1".to_owned(),
        instance_id: Some("survival".to_owned()),
        kind: "fabric".to_owned(),
        game_version: "1.21.1".to_owned(),
        loader_id: Some("fabric".to_owned()),
        loader_version: Some("0.16.9".to_owned()),
        state: InstallationState::Running,
        generation: 1,
        plan_json: Some(r#"{"steps":2}"#.to_owned()),
        staging_path: None,
        created_at: ts(),
        updated_at: ts(),
        started_at: Some(ts()),
        finished_at: None,
        error: None,
    };
    db.installations()
        .insert(&installation)
        .await
        .expect("installation");

    db.instance_installations()
        .insert(&InstanceInstallationRecord {
            instance_id: "survival".to_owned(),
            installation_id: Some("inst-1".to_owned()),
            generation: 1,
            status: InstallationState::Running,
            updated_at: ts(),
            committed_at: None,
            error: None,
        })
        .await
        .expect("head");
    assert_eq!(
        db.instance_installations()
            .list_active()
            .await
            .expect("active")
            .len(),
        1
    );
    assert_eq!(
        db.installations()
            .list_active()
            .await
            .expect("active")
            .len(),
        1
    );

    let steps = vec![
        InstallationStepRecord {
            id: "step-0".to_owned(),
            installation_id: "inst-1".to_owned(),
            ordinal: 0,
            kind: InstallationStepKind::Download,
            state: InstallationStepState::Pending,
            payload_json: None,
            attempts: 0,
            created_at: ts(),
            started_at: None,
            finished_at: None,
            error: None,
        },
        InstallationStepRecord {
            id: "step-1".to_owned(),
            installation_id: "inst-1".to_owned(),
            ordinal: 1,
            kind: InstallationStepKind::Commit,
            state: InstallationStepState::Pending,
            payload_json: None,
            attempts: 0,
            created_at: ts(),
            started_at: None,
            finished_at: None,
            error: None,
        },
    ];
    db.installation_steps()
        .insert_many(&steps)
        .await
        .expect("steps");
    assert_eq!(
        db.installation_steps()
            .list_for_installation("inst-1")
            .await
            .expect("list")
            .len(),
        2
    );
    let next = db
        .installation_steps()
        .next_pending("inst-1")
        .await
        .expect("next")
        .expect("step");
    assert_eq!(next.id, "step-0");
    assert!(
        db.installation_steps()
            .set_state("step-0", InstallationStepState::Running, ts() + 1, None)
            .await
            .expect("state")
    );
    let running = db
        .installation_steps()
        .next_pending("inst-1")
        .await
        .expect("next");
    assert_eq!(running.expect("step").id, "step-1");
    let steps = db
        .installation_steps()
        .list_for_installation("inst-1")
        .await
        .expect("list");
    assert_eq!(steps[0].attempts, 1);

    db.installation_transactions()
        .insert(&InstallationTransactionRecord {
            id: "tx-1".to_owned(),
            installation_id: "inst-1".to_owned(),
            generation: 1,
            state: InstallationTransactionState::Open,
            journal_path: Some("staging/tx-1.journal".to_owned()),
            created_at: ts(),
            finished_at: None,
            error: None,
        })
        .await
        .expect("transaction");
    let open = db
        .installation_transactions()
        .latest_open("inst-1")
        .await
        .expect("open");
    assert!(open.is_some());

    // finishing mirrors state onto the head
    db.installations()
        .set_state("inst-1", InstallationState::Committed, ts() + 5, None)
        .await
        .expect("finish");
    assert!(
        db.instance_installations()
            .list_active()
            .await
            .expect("active")
            .is_empty()
    );
    let head = db
        .instance_installations()
        .get("survival")
        .await
        .expect("head")
        .expect("row");
    assert_eq!(head.status, InstallationState::Committed);
    assert_eq!(head.committed_at, Some(ts() + 5));

    // deleting the instance cascades head, settings, journal, steps and transactions
    assert!(db.instances().delete("survival").await.expect("delete"));
    assert!(
        db.instance_installations()
            .get("survival")
            .await
            .expect("head")
            .is_none()
    );
    assert!(
        db.instance_settings()
            .list("survival")
            .await
            .expect("settings")
            .is_empty()
    );
    assert_eq!(db.installations().count().await.expect("count"), 0);
    assert!(
        db.installation_steps()
            .list_for_installation("inst-1")
            .await
            .expect("steps")
            .is_empty()
    );
    assert!(
        db.installation_transactions()
            .get("tx-1")
            .await
            .expect("tx")
            .is_none()
    );
}

#[tokio::test]
async fn artifact_identity_references_verification_and_gc() {
    let db = Database::open_in_memory().expect("open");

    let first = artifact("a1", "sha256", "deadbeef");
    db.artifacts().insert(&first).await.expect("insert");

    let duplicate = artifact("a2", "sha256", "deadbeef");
    let err = db
        .artifacts()
        .insert(&duplicate)
        .await
        .expect_err("duplicate hash must fail");
    assert!(err.is_unique_violation());

    // upsert by identity keeps the original id and updates mutable columns
    let mut replacement = artifact("a2", "sha256", "deadbeef");
    replacement.size = 99;
    replacement.storage_path = "objects/sha256/deadbeef".to_owned();
    let stored_id = db.artifacts().upsert(&replacement).await.expect("upsert");
    assert_eq!(stored_id, "a1");
    assert_eq!(db.artifacts().count().await.expect("count"), 1);
    assert_eq!(
        db.artifacts()
            .get_by_hash("sha256", "deadbeef")
            .await
            .expect("hash")
            .expect("row")
            .size,
        99
    );

    // same hex with another algorithm is a different artifact
    db.artifacts()
        .insert(&artifact("a3", "sha1", "deadbeef"))
        .await
        .expect("sha1");
    assert_eq!(db.artifacts().count().await.expect("count"), 2);

    // references are idempotent per tuple
    let first_ref = db
        .artifact_references()
        .add("a1", "instance", "survival", "library")
        .await
        .expect("add");
    let same_ref = db
        .artifact_references()
        .add("a1", "instance", "survival", "library")
        .await
        .expect("add again");
    assert_eq!(first_ref, same_ref);
    db.artifact_references()
        .add("a1", "instance", "survival", "asset")
        .await
        .expect("second purpose");
    assert_eq!(
        db.artifacts().reference_count("a1").await.expect("count"),
        2
    );
    let counts = db.artifacts().reference_counts().await.expect("counts");
    assert_eq!(counts, vec![("a1".to_owned(), 2)]);
    assert_eq!(
        db.artifact_references()
            .list_for_owner("instance", "survival")
            .await
            .expect("owner")
            .len(),
        2
    );
    let candidates = db
        .artifacts()
        .list_unreferenced(i64::MAX, 10)
        .await
        .expect("gc");
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0].id, "a3",
        "only the unreferenced sha1 artifact is a candidate"
    );

    // verification history also updates the artifact row
    db.artifact_verifications()
        .record(&ArtifactVerificationRecord {
            id: "v1".to_owned(),
            artifact_id: "a1".to_owned(),
            algorithm: "sha256".to_owned(),
            expected_hash: "deadbeef".to_owned(),
            actual_hash: Some("deadbeef".to_owned()),
            size_ok: true,
            status: VerificationStatus::Verified,
            checked_at: ts() + 1,
            error: None,
        })
        .await
        .expect("verification");
    let stored = db.artifacts().get("a1").await.expect("get").expect("row");
    assert_eq!(stored.verification_status, VerificationStatus::Verified);
    assert_eq!(stored.verified_at, Some(ts() + 1));
    assert_eq!(
        db.artifact_verifications()
            .list_for_artifact("a1", 10)
            .await
            .expect("list")
            .len(),
        1
    );
    assert!(
        db.artifact_verifications()
            .delete("v1")
            .await
            .expect("delete verification")
    );
    assert!(
        db.artifact_verifications()
            .list_for_artifact("a1", 10)
            .await
            .expect("list")
            .is_empty()
    );

    // removing references makes the artifact a GC candidate
    assert!(
        db.artifact_references()
            .remove("a1", "instance", "survival", "library")
            .await
            .expect("remove")
    );
    assert_eq!(
        db.artifact_references()
            .remove_owner("instance", "survival")
            .await
            .expect("owner"),
        1
    );
    let candidates = db
        .artifacts()
        .list_unreferenced(i64::MAX, 10)
        .await
        .expect("gc");
    assert_eq!(candidates.len(), 2);

    // stale query sees never-verified sha1 artifact
    let stale = db.artifacts().list_stale(ts(), 10).await.expect("stale");
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].id, "a3");

    // deleting the artifact cascades refs and verification history
    assert!(db.artifacts().delete("a1").await.expect("delete"));
    assert_eq!(
        db.artifacts().reference_count("a1").await.expect("count"),
        0
    );
    assert!(
        db.artifact_verifications()
            .list_for_artifact("a1", 10)
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn storage_root_priority_and_restrict_on_delete() {
    let db = Database::open_in_memory().expect("open");

    db.storage_roots()
        .insert(&root("slow", StorageCategory::Objects, 10, true))
        .await
        .expect("root");
    db.storage_roots()
        .insert(&root("fast", StorageCategory::Objects, 1, true))
        .await
        .expect("root");
    db.storage_roots()
        .insert(&root("mid", StorageCategory::Objects, 5, true))
        .await
        .expect("root");
    db.storage_roots()
        .insert(&root("off", StorageCategory::Objects, 0, false))
        .await
        .expect("root");
    db.storage_roots()
        .insert(&root("assets", StorageCategory::Assets, 0, true))
        .await
        .expect("root");

    let ordered: Vec<String> = db
        .storage_roots()
        .list_by_category(StorageCategory::Objects)
        .await
        .expect("category")
        .into_iter()
        .map(|root| root.id)
        .collect();
    assert_eq!(ordered, ["fast", "mid", "slow"]);
    assert_eq!(
        db.storage_roots()
            .best_for_category(StorageCategory::Objects)
            .await
            .expect("best")
            .expect("root")
            .id,
        "fast"
    );

    let mut stored = artifact("a1", "sha256", "cafe");
    stored.storage_root_id = Some("fast".to_owned());
    db.artifacts().insert(&stored).await.expect("artifact");

    let err = db
        .storage_roots()
        .delete("fast")
        .await
        .expect_err("root in use must not delete");
    assert!(err.is_foreign_key_violation(), "unexpected error: {err:?}");

    assert!(
        db.storage_roots()
            .set_enabled("fast", false)
            .await
            .expect("disable")
    );
    assert_eq!(
        db.storage_roots()
            .best_for_category(StorageCategory::Objects)
            .await
            .expect("best")
            .expect("root")
            .id,
        "mid"
    );
    assert_eq!(db.storage_roots().list().await.expect("all").len(), 5);

    // relocation journal
    db.storage_migrations()
        .insert(&StorageMigrationRecord {
            id: "m1".to_owned(),
            source_root_id: "fast".to_owned(),
            target_root_id: "mid".to_owned(),
            status: StorageMigrationState::Pending,
            moved_files: 0,
            moved_bytes: 0,
            created_at: ts(),
            started_at: None,
            finished_at: None,
            error: None,
        })
        .await
        .expect("migration");
    assert_eq!(
        db.storage_migrations()
            .list_resumable()
            .await
            .expect("resume")
            .len(),
        1
    );
    assert!(
        db.storage_migrations()
            .start("m1", ts() + 1)
            .await
            .expect("start")
    );
    assert!(
        db.storage_migrations()
            .set_progress("m1", 3, 300)
            .await
            .expect("progress")
    );
    assert!(
        db.storage_migrations()
            .complete("m1", ts() + 2)
            .await
            .expect("complete")
    );
    assert!(
        db.storage_migrations()
            .list_resumable()
            .await
            .expect("resume")
            .is_empty()
    );
    assert!(db.storage_migrations().delete("m1").await.expect("delete"));
    assert!(
        db.storage_migrations()
            .get("m1")
            .await
            .expect("get")
            .is_none()
    );
}

#[tokio::test]
async fn download_claim_is_atomic_under_contention() {
    let db = Arc::new(Database::open_in_memory().expect("open"));

    for index in 0..8 {
        let priority = if index % 2 == 0 {
            DownloadPriority::Critical
        } else {
            DownloadPriority::Background
        };
        db.download_tasks()
            .insert(&task(
                &format!("t{index}"),
                &format!("C:/dl/file{index}.jar"),
                priority,
            ))
            .await
            .expect("insert");
    }

    let mut handles = Vec::new();
    for _ in 0..8 {
        let db = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            db.download_tasks()
                .claim_next(ts() + 1)
                .await
                .expect("claim")
        }));
    }
    assert!(
        db.download_tasks()
            .get_by_destination("C:/dl/file3.jar")
            .await
            .expect("destination")
            .is_some()
    );

    let mut claimed = Vec::new();
    for handle in handles {
        if let Some(row) = handle.await.expect("join") {
            claimed.push(row);
        }
    }
    assert_eq!(
        claimed.len(),
        8,
        "every queued task must be claimed exactly once"
    );
    let unique: HashSet<&str> = claimed.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(unique.len(), 8);
    assert!(
        claimed
            .iter()
            .all(|row| row.state == DownloadState::Running && row.attempts == 1)
    );
    assert!(
        db.download_tasks()
            .claim_next(ts() + 2)
            .await
            .expect("empty")
            .is_none()
    );

    // pause one task and check the resume query
    db.download_tasks()
        .set_state(
            "t0",
            DownloadState::Paused,
            ts() + 3,
            Some("paused by user"),
        )
        .await
        .expect("pause");
    let resumable = db
        .download_tasks()
        .list_resumable(ts() + 1, 100)
        .await
        .expect("resume");
    assert_eq!(resumable.len(), 1);
    assert_eq!(resumable[0].id, "t0");

    db.download_tasks()
        .mark_progress("t1", 42, ts() + 4)
        .await
        .expect("progress");
    assert_eq!(
        db.download_tasks()
            .get("t1")
            .await
            .expect("get")
            .expect("row")
            .downloaded_bytes,
        42
    );
    assert_eq!(
        db.download_tasks()
            .count_by_state(DownloadState::Running)
            .await
            .expect("count"),
        7
    );

    db.download_tasks()
        .set_state("t2", DownloadState::Completed, ts() + 5, None)
        .await
        .expect("complete");
    let completed = db
        .download_tasks()
        .get("t2")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(completed.completed_at, Some(ts() + 5));

    db.download_tasks()
        .clear_finished(ts() + 10)
        .await
        .expect("clear");
    assert!(db.download_tasks().get("t2").await.expect("get").is_none());
}

#[tokio::test]
async fn download_session_aggregates() {
    let db = Database::open_in_memory().expect("open");

    db.download_sessions()
        .insert(&DownloadSessionRecord {
            id: "s1".to_owned(),
            owner_type: "installation".to_owned(),
            owner_id: "inst-1".to_owned(),
            status: DownloadSessionState::Running,
            total_tasks: 0,
            completed_tasks: 0,
            total_bytes: None,
            downloaded_bytes: 0,
            created_at: ts(),
            updated_at: ts(),
            finished_at: None,
        })
        .await
        .expect("session");

    let mut first = task("t1", "C:/dl/a.jar", DownloadPriority::Normal);
    first.session_id = Some("s1".to_owned());
    let mut second = task("t2", "C:/dl/b.jar", DownloadPriority::Normal);
    second.session_id = Some("s1".to_owned());
    db.download_tasks().insert(&first).await.expect("task");
    db.download_tasks().insert(&second).await.expect("task");

    assert!(
        db.download_sessions()
            .refresh_counts("s1", ts() + 1)
            .await
            .expect("refresh")
    );
    let session = db
        .download_sessions()
        .get("s1")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(session.total_tasks, 2);
    assert_eq!(session.completed_tasks, 0);
    assert_eq!(session.total_bytes, Some(200));

    db.download_tasks()
        .mark_progress("t1", 100, ts() + 1)
        .await
        .expect("progress");
    db.download_tasks()
        .set_state("t1", DownloadState::Completed, ts() + 2, None)
        .await
        .expect("complete");
    db.download_tasks()
        .mark_progress("t2", 30, ts() + 3)
        .await
        .expect("progress");
    db.download_sessions()
        .refresh_counts("s1", ts() + 4)
        .await
        .expect("refresh");
    let session = db
        .download_sessions()
        .get("s1")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(session.completed_tasks, 1);
    assert_eq!(session.downloaded_bytes, 130);

    assert!(
        db.download_sessions()
            .set_status("s1", DownloadSessionState::Completed, ts() + 5)
            .await
            .expect("status")
    );
    let session = db
        .download_sessions()
        .get("s1")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(session.finished_at, Some(ts() + 5));
    assert_eq!(
        db.download_sessions()
            .list_by_owner("installation", "inst-1")
            .await
            .expect("owner")
            .len(),
        1
    );

    // deleting the session keeps tasks but nulls their link
    assert!(db.download_sessions().delete("s1").await.expect("delete"));
    assert_eq!(
        db.download_tasks()
            .get("t1")
            .await
            .expect("get")
            .expect("row")
            .session_id,
        None
    );
}

#[tokio::test]
async fn runtime_identity_references_and_targeting() {
    let db = Database::open_in_memory().expect("open");

    let runtime = RuntimeRecord {
        id: "r1".to_owned(),
        vendor: "temurin".to_owned(),
        version: "21.0.2+13".to_owned(),
        major: 21,
        arch: "x64".to_owned(),
        os: "windows".to_owned(),
        image_type: RuntimeImageType::Jre,
        source: RuntimeSource::Managed,
        path: "C:/clyro/runtimes/temurin-21".to_owned(),
        storage_root_id: None,
        verification_status: VerificationStatus::Pending,
        verified_at: None,
        created_at: ts(),
    };
    db.runtimes().insert(&runtime).await.expect("insert");

    let mut replacement = runtime.clone();
    replacement.id = "r2".to_owned();
    replacement.path = "D:/runtimes/temurin-21".to_owned();
    let stored_id = db.runtimes().upsert(&replacement).await.expect("upsert");
    assert_eq!(stored_id, "r1");
    assert_eq!(db.runtimes().count().await.expect("count"), 1);

    let by_identity = db
        .runtimes()
        .get_by_identity("temurin", "21.0.2+13", "x64", "windows", "jre")
        .await
        .expect("identity")
        .expect("row");
    assert_eq!(by_identity.path, "D:/runtimes/temurin-21");

    db.runtimes()
        .set_verification("r1", VerificationStatus::Verified, ts() + 1)
        .await
        .expect("verify");
    assert_eq!(
        db.runtimes()
            .list_for_target(21, "x64", "windows")
            .await
            .expect("target")
            .len(),
        1
    );
    assert!(
        db.runtimes()
            .list_for_target(17, "x64", "windows")
            .await
            .expect("target")
            .is_empty()
    );
    assert_eq!(db.runtimes().list().await.expect("list").len(), 1);

    assert_eq!(
        db.runtime_references()
            .add("r1", "instance", "survival", "launch")
            .await
            .expect("add"),
        db.runtime_references()
            .add("r1", "instance", "survival", "launch")
            .await
            .expect("add")
    );
    assert_eq!(
        db.runtime_references()
            .count_for_runtime("r1")
            .await
            .expect("count"),
        1
    );
    assert_eq!(
        db.runtime_references()
            .list_for_runtime("r1")
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(
        db.runtime_references()
            .remove_owner("instance", "survival")
            .await
            .expect("owner"),
        1
    );
    assert_eq!(
        db.runtime_references()
            .count_for_runtime("r1")
            .await
            .expect("count"),
        0
    );
}

#[tokio::test]
async fn metadata_cache_expiry_and_purge() {
    let db = Database::open_in_memory().expect("open");

    let record = MetadataCacheRecord {
        cache_key: "mojang/version_manifest_v2".to_owned(),
        source: "mojang".to_owned(),
        payload_json: r#"{"latest":{"release":"1.21.1"}}"#.to_owned(),
        etag: Some("\"abc\"".to_owned()),
        last_modified: Some("Wed, 01 Jan 2026 00:00:00 GMT".to_owned()),
        fetched_at: ts(),
        expires_at: ts() + 100,
        size_bytes: Some(42),
    };
    db.metadata_cache().put(&record).await.expect("put");

    assert!(
        db.metadata_cache()
            .get_fresh(&record.cache_key, ts() + 50)
            .await
            .expect("fresh")
            .is_some()
    );
    assert!(
        db.metadata_cache()
            .get_fresh(&record.cache_key, ts() + 100)
            .await
            .expect("stale")
            .is_none()
    );
    assert!(
        db.metadata_cache()
            .get(&record.cache_key)
            .await
            .expect("offline")
            .is_some()
    );
    assert_eq!(
        db.metadata_cache()
            .list_expired(ts() + 100, 10)
            .await
            .expect("expired")
            .len(),
        1
    );

    // upsert replaces the body
    let mut updated = record.clone();
    updated.payload_json = r#"{"latest":{"release":"1.21.2"}}"#.to_owned();
    updated.expires_at = ts() + 500;
    db.metadata_cache().put(&updated).await.expect("put");
    assert_eq!(db.metadata_cache().count().await.expect("count"), 1);
    assert!(
        db.metadata_cache()
            .purge_expired(ts() + 200)
            .await
            .expect("purge")
            == 0
    );

    assert_eq!(
        db.metadata_cache()
            .purge_expired(ts() + 1000)
            .await
            .expect("purge"),
        1
    );
    assert_eq!(db.metadata_cache().count().await.expect("count"), 0);
}

#[tokio::test]
async fn gc_and_backup_job_lifecycle() {
    let db = Database::open_in_memory().expect("open");

    let gc = GcJobRecord {
        id: "gc1".to_owned(),
        kind: GcJobKind::Full,
        state: JobState::Queued,
        dry_run: false,
        grace_seconds: 86_400,
        candidate_count: 0,
        deleted_count: 0,
        reclaimed_bytes: 0,
        report_json: None,
        created_at: ts(),
        started_at: None,
        finished_at: None,
        error: None,
    };
    db.gc_jobs().insert(&gc).await.expect("gc");

    // two running jobs are rejected by the partial unique index
    let mut running_one = gc.clone();
    running_one.id = "gc-running-1".to_owned();
    running_one.state = JobState::Running;
    db.gc_jobs()
        .insert(&running_one)
        .await
        .expect("first running");
    let mut running_two = running_one.clone();
    running_two.id = "gc-running-2".to_owned();
    let err = db
        .gc_jobs()
        .insert(&running_two)
        .await
        .expect_err("second running must fail");
    assert!(err.is_unique_violation());

    // claim is blocked while one is running
    assert!(
        db.gc_jobs()
            .claim_next(ts() + 1)
            .await
            .expect("claim")
            .is_none()
    );
    assert!(
        db.gc_jobs()
            .cancel("gc-running-1", ts() + 2)
            .await
            .expect("cancel")
    );

    let claimed = db
        .gc_jobs()
        .claim_next(ts() + 3)
        .await
        .expect("claim")
        .expect("job");
    assert_eq!(claimed.id, "gc1");
    assert!(
        db.gc_jobs()
            .complete("gc1", ts() + 4, 10, 3, 4096, Some(r#"{"dry_run":false}"#))
            .await
            .expect("complete")
    );
    let stored = db.gc_jobs().get("gc1").await.expect("get").expect("row");
    assert_eq!(stored.state, JobState::Completed);
    assert_eq!(stored.deleted_count, 3);
    assert_eq!(stored.reclaimed_bytes, 4096);
    assert_eq!(
        db.gc_jobs()
            .list_by_state(JobState::Completed)
            .await
            .expect("state")
            .len(),
        1
    );
    assert_eq!(db.gc_jobs().list_recent(10).await.expect("recent").len(), 2);

    // backups
    let backup = BackupJobRecord {
        id: "b1".to_owned(),
        instance_id: None,
        kind: BackupKind::Full,
        state: JobState::Queued,
        destination: "C:/clyro/backups/b1.zip".to_owned(),
        size_bytes: None,
        created_at: ts(),
        started_at: None,
        finished_at: None,
        error: None,
    };
    db.backup_jobs().insert(&backup).await.expect("backup");
    assert!(db.backup_jobs().start("b1", ts() + 1).await.expect("start"));
    assert!(
        db.backup_jobs()
            .complete("b1", ts() + 2, 1234)
            .await
            .expect("complete")
    );
    let stored = db.backup_jobs().get("b1").await.expect("get").expect("row");
    assert_eq!(stored.size_bytes, Some(1234));
    assert_eq!(stored.state, JobState::Completed);

    let mut failing = backup.clone();
    failing.id = "b2".to_owned();
    db.backup_jobs().insert(&failing).await.expect("backup");
    assert!(
        db.backup_jobs()
            .fail("b2", ts() + 3, "disk full")
            .await
            .expect("fail")
    );
    assert_eq!(
        db.backup_jobs()
            .list_by_state(JobState::Failed)
            .await
            .expect("state")
            .len(),
        1
    );
}

#[tokio::test]
async fn pack_lifecycle_and_cascade() {
    let db = Database::open_in_memory().expect("open");
    db.instances()
        .insert(&instance("survival"))
        .await
        .expect("instance");

    let pack = PackRecord {
        id: "pack1".to_owned(),
        name: "Aether".to_owned(),
        slug: Some("aether".to_owned()),
        description: None,
        source_type: PackSourceType::Git,
        source_url: Some("https://example.invalid/aether.git".to_owned()),
        created_at: ts(),
        updated_at: ts(),
    };
    db.packs().insert(&pack).await.expect("pack");
    assert_eq!(
        db.packs()
            .get("pack1")
            .await
            .expect("get")
            .expect("row")
            .name,
        "Aether"
    );
    assert_eq!(
        db.packs()
            .list_by_source(PackSourceType::Git)
            .await
            .expect("source")
            .len(),
        1
    );

    let release = PackReleaseRecord {
        id: "rel1".to_owned(),
        pack_id: "pack1".to_owned(),
        version: "1.0.0".to_owned(),
        channel: PackChannel::Stable,
        commit_ref: Some("v1.0.0".to_owned()),
        lock_digest: Some("digest".to_owned()),
        manifest_json: Some(r#"{"schemaVersion":1}"#.to_owned()),
        published_at: Some(ts()),
        created_at: ts(),
    };
    db.pack_releases().insert(&release).await.expect("release");

    let mut duplicate = release.clone();
    duplicate.id = "rel-duplicate".to_owned();
    let err = db
        .pack_releases()
        .insert(&duplicate)
        .await
        .expect_err("duplicate version must fail");
    assert!(err.is_unique_violation());

    let mut replacement = release.clone();
    replacement.id = "rel2".to_owned();
    replacement.channel = PackChannel::Beta;
    let stored_release = db
        .pack_releases()
        .upsert(&replacement)
        .await
        .expect("upsert");
    assert_eq!(stored_release, "rel1");
    assert_eq!(
        db.pack_releases()
            .latest("pack1", PackChannel::Beta)
            .await
            .expect("latest")
            .expect("row")
            .id,
        "rel1"
    );

    let install = PackInstallRecord {
        id: "pi1".to_owned(),
        instance_id: "survival".to_owned(),
        pack_id: "pack1".to_owned(),
        release_id: Some("rel1".to_owned()),
        base_release_id: Some("rel1".to_owned()),
        mode: PackInstallMode::Track,
        state: PackInstallState::Ready,
        lock_digest: Some("digest".to_owned()),
        installed_at: ts(),
        updated_at: ts(),
    };
    db.pack_installs().insert(&install).await.expect("install");
    let mut duplicate_install = install.clone();
    duplicate_install.id = "pi2".to_owned();
    assert!(
        db.pack_installs()
            .insert(&duplicate_install)
            .await
            .expect_err("one pack per instance")
            .is_unique_violation()
    );

    db.pack_installs()
        .set_state("pi1", PackInstallState::Updating, ts() + 1)
        .await
        .expect("state");
    db.pack_installs()
        .set_mode("pi1", PackInstallMode::AutoUpdate, ts() + 2)
        .await
        .expect("mode");
    db.pack_installs()
        .record_release("pi1", Some("rel1"), Some("digest-2"), ts() + 3)
        .await
        .expect("release");
    let stored = db
        .pack_installs()
        .get_by_instance("survival")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(stored.mode, PackInstallMode::AutoUpdate);
    assert_eq!(stored.lock_digest.as_deref(), Some("digest-2"));

    let sync = PackSyncStateRecord {
        id: "sync1".to_owned(),
        pack_install_id: "pi1".to_owned(),
        file_path: "mods/example.jar".to_owned(),
        policy: FilePolicy::Managed,
        base_hash: Some("base".to_owned()),
        local_hash: Some("local".to_owned()),
        remote_hash: Some("remote".to_owned()),
        state: SyncState::Pending,
        updated_at: ts(),
    };
    db.pack_sync_states().insert(&sync).await.expect("sync");
    let mut changed = sync.clone();
    changed.id = "sync2".to_owned();
    changed.state = SyncState::Conflict;
    db.pack_sync_states()
        .upsert(&changed)
        .await
        .expect("upsert sync");
    assert_eq!(
        db.pack_sync_states()
            .list_for_install("pi1")
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(
        db.pack_sync_states()
            .list_conflicts("pi1")
            .await
            .expect("conflicts")
            .len(),
        1
    );
    assert!(
        db.pack_sync_states()
            .set_comparison(
                "sync1",
                Some("base"),
                Some("local"),
                Some("remote"),
                SyncState::InSync,
                ts() + 1
            )
            .await
            .expect("compare")
    );

    let repository = PackRepositoryRecord {
        id: "repo1".to_owned(),
        pack_id: "pack1".to_owned(),
        provider: RepositoryProviderKind::Git,
        url: "https://example.invalid/aether.git".to_owned(),
        default_branch: Some("main".to_owned()),
        credential_ref: Some("clyro/git/aether".to_owned()),
        last_synced_at: None,
        created_at: ts(),
    };
    db.pack_repositories()
        .insert(&repository)
        .await
        .expect("repo");
    let mut duplicate_repo = repository.clone();
    duplicate_repo.id = "repo2".to_owned();
    assert!(
        db.pack_repositories()
            .insert(&duplicate_repo)
            .await
            .expect_err("unique remote")
            .is_unique_violation()
    );
    assert!(
        db.pack_repositories()
            .touch_last_synced("repo1", ts() + 1)
            .await
            .expect("touch")
    );

    // deleting the pack removes releases, installs, sync rows and remotes
    assert!(db.packs().delete("pack1").await.expect("delete"));
    assert!(db.pack_releases().get("rel1").await.expect("get").is_none());
    assert!(
        db.pack_installs()
            .get_by_instance("survival")
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        db.pack_sync_states()
            .get("pi1", "mods/example.jar")
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        db.pack_repositories()
            .get("repo1")
            .await
            .expect("get")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_readers_and_writers_share_one_database() {
    let db = Arc::new(Database::open_in_memory().expect("open"));
    db.instances()
        .insert(&instance("seed"))
        .await
        .expect("seed");

    let mut handles = Vec::new();

    for _ in 0..4 {
        let db = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            for _ in 0..25 {
                let rows = db.instances().list().await.expect("read");
                assert!(!rows.is_empty());
            }
        }));
    }

    for writer in 0..2 {
        let db = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            for index in 0..25 {
                let id = format!("w{writer}-{index}");
                db.instances().insert(&instance(&id)).await.expect("write");
            }
        }));
    }

    for handle in handles {
        handle.await.expect("join");
    }

    assert_eq!(db.instances().count().await.expect("count"), 51);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_artifact_upserts_collapse_to_one_row() {
    let db = Arc::new(Database::open_in_memory().expect("open"));

    let mut handles = Vec::new();
    for index in 0..8 {
        let db = Arc::clone(&db);
        handles.push(tokio::spawn(async move {
            let mut record = artifact(&format!("a{index}"), "sha256", "same-bytes");
            record.size = 100 + index;
            db.artifacts().upsert(&record).await.expect("upsert")
        }));
    }

    let mut ids = HashSet::new();
    for handle in handles {
        ids.insert(handle.await.expect("join"));
    }
    assert_eq!(
        ids.len(),
        1,
        "all writers must observe the same artifact id"
    );
    assert_eq!(db.artifacts().count().await.expect("count"), 1);
}

#[tokio::test]
async fn temp_file_reopen_persists_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nested/launcher.db");

    {
        let db = Database::open(&path).expect("open");
        db.instances()
            .insert(&instance("survival"))
            .await
            .expect("insert");
        db.instance_settings()
            .put("survival", "theme", "\"dark\"", ts())
            .await
            .expect("put");
    }

    let db = Database::open(&path).expect("reopen");
    let stored = db
        .instances()
        .get("survival")
        .await
        .expect("get")
        .expect("row");
    assert_eq!(stored.name, "Instance survival");
    assert_eq!(
        db.instance_settings()
            .get("survival", "theme")
            .await
            .expect("get")
            .as_deref(),
        Some("\"dark\"")
    );
}

#[tokio::test]
async fn health_optimize_and_vacuum_are_callable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open(dir.path().join("launcher.db")).expect("open");

    db.instances()
        .insert(&instance("survival"))
        .await
        .expect("insert");
    db.health_check().await.expect("health");
    db.optimize().await.expect("optimize");
    let freed = db.vacuum().await.expect("vacuum");
    assert!(
        freed <= 4096,
        "empty-ish database should not report giant gains"
    );
    db.instances().delete("survival").await.expect("delete");
    db.health_check().await.expect("health after delete");
}

#[test]
fn with_connection_is_usable_outside_tokio() {
    let db = Database::open_in_memory().expect("open");
    let count = db
        .with_connection(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM instances", [], |row| row.get(0))?;
            Ok(count)
        })
        .expect("query");
    assert_eq!(count, 0);
}

#[test]
fn enum_wire_forms_match_serde_and_sql() {
    macro_rules! check {
        ($ty:ty) => {
            for value in <$ty>::ALL {
                let text = value.as_str();
                assert_eq!(
                    serde_json::to_string(value).expect("serde"),
                    format!("\"{text}\"")
                );
                assert_eq!(text.parse::<$ty>().expect("parse"), *value);
                assert_eq!(value.to_string(), text);
            }
            let err = "definitely-not-a-value"
                .parse::<$ty>()
                .expect_err("unknown value");
            assert!(matches!(err, DbError::InvalidValue { .. }));
        };
    }

    check!(InstanceState);
    check!(InstallationState);
    check!(InstallationStepKind);
    check!(InstallationStepState);
    check!(InstallationTransactionState);
    check!(VerificationStatus);
    check!(StorageCategory);
    check!(StorageMigrationState);
    check!(DownloadPriority);
    check!(DownloadState);
    check!(DownloadSessionState);
    check!(RuntimeSource);
    check!(RuntimeImageType);
    check!(JobState);
    check!(GcJobKind);
    check!(BackupKind);
    check!(PackSourceType);
    check!(PackChannel);
    check!(PackInstallMode);
    check!(PackInstallState);
    check!(FilePolicy);
    check!(SyncState);
    check!(RepositoryProviderKind);
}
