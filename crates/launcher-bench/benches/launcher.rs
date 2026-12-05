//! Criterion benchmarks for the hot paths of the launcher crates.
//!
//! Every fixture is deterministic and lives in a temp dir: no network, no JVM, no
//! real Minecraft install. Run with `cargo bench -p launcher-bench` (or
//! `-- --quick` for a short smoke pass).
//!
//! `launcher-download` has no benchmark here on purpose. Its dedup decision lives
//! inside the private `ManagerInner`: the key type and the "primary vs waiter"
//! choice are not reachable from outside, and the only public entry point
//! (`DownloadManager::enqueue`) writes a row to SQLite, runs a disk-space
//! preflight and schedules a real transfer. A benchmark through that door would
//! measure the database and the transport, not the dedup structure, so it is
//! skipped rather than faked.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::io::Cursor;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

use launcher_db::Database;
use launcher_metadata::{Architecture, Os, VersionJson};
use launcher_resolver::{DependencyResolver, ResolveContext, resolve_version};
use launcher_storage::{CasStore, LinkPolicy, StorageConfig};
use launcher_utils::{ContentHash, HashAlgorithm, atomic_write_json, hash_reader, safe_join};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, ContentProvider,
    Dependency, DependencyKind, DependencyOrigin, DependencyRelation, Distribution, GameRef,
    JavaRequirement, Links, LoaderRef, LoaderType, LockedRuntime, OverrideEntry, OverrideLayout,
    OverrideSet, PackManifest, ReleaseChannel, ReleaseMetadata, Side,
};
use pack_lock::LockBuilder;
use pack_sync::{
    FilePolicy, InstanceSnapshot, PolicyRule, SnapshotFile, SnapshotFileKind, SyncPolicy, plan,
    plan_with_compiled,
};

/// Deterministic byte pattern that is cheap to rebuild and hard to compress away.
fn patterned_bytes(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u8).wrapping_mul(31).wrapping_add(salt))
        .collect()
}

// ---------------------------------------------------------------------------
// launcher-utils
// ---------------------------------------------------------------------------

fn utils_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("launcher-utils/hash");
    for (label, len) in [("1MiB", 1024 * 1024usize), ("16MiB", 16 * 1024 * 1024usize)] {
        let buffer = patterned_bytes(len, 0x5a);
        group.throughput(Throughput::Bytes(len as u64));
        for algorithm in [HashAlgorithm::Sha256, HashAlgorithm::Sha1] {
            group.bench_function(BenchmarkId::new(algorithm.as_str(), label), |bencher| {
                bencher.iter(|| {
                    black_box(
                        hash_reader(algorithm, Cursor::new(buffer.as_slice()))
                            .expect("hash buffer"),
                    )
                })
            });
        }
    }
    group.finish();

    let directory = tempfile::tempdir().expect("temp dir for utils benchmarks");
    let json_path = directory.path().join("config.json");
    let document = serde_json::json!({
        "schemaVersion": 1,
        "id": "com.example.benchmark",
        "name": "Benchmark config",
        "entries": (0..16)
            .map(|index| format!("entry-{index:02}"))
            .collect::<Vec<_>>(),
        "enabled": true,
    });
    let mut group = c.benchmark_group("launcher-utils/atomic_write_json");
    group
        .sample_size(20)
        .measurement_time(Duration::from_secs(3));
    group.bench_function("small_json", |bencher| {
        bencher.iter(|| atomic_write_json(&json_path, &document).expect("write json"))
    });
    group.finish();

    let root = directory.path();
    let mut group = c.benchmark_group("launcher-utils/safe_join");
    group.bench_function("valid_nested", |bencher| {
        bencher.iter(|| {
            black_box(
                safe_join(root, "mods/example/sodium-0.6.13.jar").expect("valid relative path"),
            )
        })
    });
    group.bench_function("reject_traversal", |bencher| {
        bencher.iter(|| black_box(safe_join(root, "mods/../../../etc/passwd").is_err()))
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// launcher-storage
// ---------------------------------------------------------------------------

fn storage_benchmarks(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("benchmark runtime");
    let directory = tempfile::tempdir().expect("temp dir for storage benchmarks");
    let config = StorageConfig::default_layout(directory.path()).expect("storage config");
    let database = Database::open_in_memory().expect("in-memory database");
    let cas = CasStore::new(config, database).expect("cas store");

    let small = patterned_bytes(4 * 1024, 0x11);
    let medium = patterned_bytes(1024 * 1024, 0x22);

    for (label, bytes) in [("4KiB", &small), ("1MiB", &medium)] {
        let mut group = c.benchmark_group(format!("launcher-storage/put_file/{label}"));
        group
            .sample_size(10)
            .warm_up_time(Duration::from_secs(1))
            .measurement_time(Duration::from_secs(2));
        let mut buffer = bytes.clone();
        let input_path = directory.path().join(format!("input-{label}.bin"));
        let mut counter = 0u64;
        group.bench_function("cas_ingest", |bencher| {
            bencher.iter_batched(
                || {
                    // unique bytes per iteration: otherwise the second put is a
                    // dedup hit and the ingest path never runs
                    counter += 1;
                    buffer[..8].copy_from_slice(&counter.to_le_bytes());
                    std::fs::write(&input_path, &buffer).expect("write fixture");
                    input_path.clone()
                },
                |path| {
                    black_box(
                        runtime
                            .block_on(cas.put_file(&path, None))
                            .expect("put file"),
                    )
                },
                BatchSize::PerIteration,
            )
        });
        group.finish();
    }

    let mut stored: Vec<(&str, ContentHash)> = Vec::new();
    for (label, bytes) in [("4KiB", &small), ("1MiB", &medium)] {
        let input_path = directory.path().join(format!("stored-{label}.bin"));
        std::fs::write(&input_path, bytes).expect("write stored fixture");
        let record = runtime
            .block_on(cas.put_file(&input_path, None))
            .expect("put stored fixture");
        let hash = ContentHash::new(HashAlgorithm::Sha256, record.hash).expect("stored digest");
        stored.push((label, hash));
    }

    let mut group = c.benchmark_group("launcher-storage/verify");
    group
        .sample_size(20)
        .measurement_time(Duration::from_secs(2));
    for (label, hash) in &stored {
        group.bench_function(BenchmarkId::new("cache_hit", label), |bencher| {
            bencher.iter(|| black_box(runtime.block_on(cas.verify(hash)).expect("verify object")))
        });
    }
    group.finish();

    let large_hash = stored
        .iter()
        .find(|(label, _)| *label == "1MiB")
        .map(|(_, hash)| hash)
        .expect("1MiB object was stored");
    let destination = directory.path().join("materialized.jar");
    let mut group = c.benchmark_group("launcher-storage/link_into");
    group
        .sample_size(20)
        .measurement_time(Duration::from_secs(2));
    group.bench_function("hardlink_1MiB", |bencher| {
        bencher.iter_batched(
            || {
                let _ = std::fs::remove_file(&destination);
                destination.clone()
            },
            |destination| {
                black_box(
                    runtime
                        .block_on(cas.link_into(large_hash, &destination, LinkPolicy::HardLink))
                        .expect("link object"),
                )
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();

    // The install engine materializes one logical file per CAS object and used
    // to pay a database lookup + a blocking hop for the verify and again for the
    // link. These two benches are that exact cache-hit path, old vs batch.
    let batch_destinations: Vec<std::path::PathBuf> = (0..16)
        .map(|index| directory.path().join(format!("batch-{index:02}.jar")))
        .collect();
    let mut group = c.benchmark_group("launcher-storage/verify_and_link_16");
    group
        .sample_size(10)
        .measurement_time(Duration::from_secs(2));
    group.bench_function("verify_plus_link_into_loop", |bencher| {
        bencher.iter_batched(
            || {
                for path in &batch_destinations {
                    let _ = std::fs::remove_file(path);
                }
            },
            |()| {
                runtime.block_on(async {
                    if cas.verify(large_hash).await.expect("verify object") {
                        for path in &batch_destinations {
                            cas.link_into(large_hash, path, LinkPolicy::HardLink)
                                .await
                                .expect("link object");
                        }
                    }
                })
            },
            BatchSize::PerIteration,
        )
    });
    group.bench_function("verify_and_link_many", |bencher| {
        bencher.iter_batched(
            || {
                for path in &batch_destinations {
                    let _ = std::fs::remove_file(path);
                }
            },
            |()| {
                runtime.block_on(async {
                    cas.verify_and_link_many(
                        large_hash,
                        batch_destinations.iter(),
                        LinkPolicy::HardLink,
                    )
                    .await
                    .expect("batch link")
                })
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();

    let record = runtime
        .block_on(cas.get(large_hash))
        .expect("lookup object")
        .expect("object is registered");
    let mut group = c.benchmark_group("launcher-storage/link_record");
    group
        .sample_size(20)
        .measurement_time(Duration::from_secs(2));
    group.bench_function("hardlink_1MiB", |bencher| {
        bencher.iter_batched(
            || {
                let _ = std::fs::remove_file(&destination);
                destination.clone()
            },
            |destination| {
                black_box(
                    runtime
                        .block_on(cas.link_record_many(
                            &record,
                            std::slice::from_ref(&destination),
                            LinkPolicy::HardLink,
                        ))
                        .expect("link record"),
                )
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// pack-core / pack-lock
// ---------------------------------------------------------------------------

const PACK_DEPENDENCIES: usize = 40;

fn digest_seed(seed: u8) -> String {
    format!("{seed:02x}").repeat(32)
}

/// Builds a consistent `pack.toml` + `pack.lock.json` pair through the production
/// writer, so parsing and verification bench real documents rather than a
/// hand-maintained fixture that can drift from the schema.
fn pack_documents() -> (String, String) {
    let version = semver::Version::new(1, 2, 3);
    let mut manifest = PackManifest {
        schema_version: 1,
        id: "com.example.bench".parse().expect("pack id"),
        name: "Benchmark Pack".to_owned(),
        version: version.clone(),
        summary: Some("Representative pack for benchmarks".to_owned()),
        description: Some("Forty mods, overrides on every layer and a stable release.".to_owned()),
        authors: vec!["Benchmark Author".to_owned()],
        license: Some("MIT".to_owned()),
        links: Links {
            homepage: Some("https://example.org/bench".to_owned()),
            source: None,
            issues: None,
        },
        game: GameRef::minecraft("1.21.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
        java: Some(JavaRequirement::exact(21)),
        distribution: Distribution {
            default_channel: ReleaseChannel::Stable,
            allow_fork: true,
        },
        requires: Vec::new(),
        dependencies: Vec::new(),
        overrides: OverrideLayout::default(),
        icon: None,
        screenshots: Vec::new(),
    };

    let mut artifacts = Vec::with_capacity(PACK_DEPENDENCIES);
    for index in 0..PACK_DEPENDENCIES {
        let id = format!("bench-mod-{index:03}");
        let target = format!("mods/bench-mod-{index:03}.jar");
        let project_id = format!("bench-project-{index:03}");
        manifest.dependencies.push(Dependency {
            id: id.parse().expect("dependency id"),
            kind: DependencyKind::Mod,
            origin: DependencyOrigin::Provider {
                provider: ContentProvider::Modrinth,
                project_id: project_id.clone(),
            },
            version: None,
            target: target.clone(),
            side: Side::Both,
            relation: DependencyRelation::Required,
            size: None,
            hashes: ArtifactHashes::default(),
        });
        artifacts.push(Artifact {
            id: ArtifactId::new(&id).expect("artifact id"),
            kind: ArtifactKind::Mod,
            target,
            side: Side::Both,
            required: true,
            size: 16_384 + index as u64 * 1_024,
            hashes: ArtifactHashes::from_sha256(digest_seed((index + 1) as u8)),
            source: ArtifactSource::Modrinth {
                project_id,
                version_id: format!("v{index:03}"),
                file_id: format!("bench-mod-{index:03}.jar"),
            },
            metadata: None,
        });
    }

    let mut overrides = OverrideSet::default();
    for index in 0..6u8 {
        overrides.common.push(OverrideEntry {
            path: format!("config/bench-{index}.json"),
            size: 128 + u64::from(index),
            hashes: ArtifactHashes::from_sha256(digest_seed(100 + index)),
        });
    }
    overrides.client.push(OverrideEntry {
        path: "options.txt".to_owned(),
        size: 512,
        hashes: ArtifactHashes::from_sha256(digest_seed(200)),
    });
    overrides.server.push(OverrideEntry {
        path: "server.properties".to_owned(),
        size: 64,
        hashes: ArtifactHashes::from_sha256(digest_seed(201)),
    });

    let runtime = LockedRuntime {
        game: GameRef::minecraft("1.21.1"),
        loader: Some(LoaderRef::new(LoaderType::Fabric, "0.16.9")),
        java: Some(JavaRequirement::exact(21)),
    };

    let mut lock = LockBuilder::new(manifest.clone())
        .runtime(runtime)
        .artifacts(artifacts)
        .overrides(overrides)
        .release(ReleaseMetadata::draft(
            manifest.version.clone(),
            ReleaseChannel::Stable,
        ))
        .build()
        .expect("build lock");
    pack_lock::stamp_lock_release(&mut lock, ReleaseChannel::Stable).expect("stamp lock");

    let manifest_text = pack_core::io::serialize_manifest(&manifest).expect("serialize manifest");
    let lock_text = pack_core::io::serialize_lock(&lock).expect("serialize lock");
    (manifest_text, lock_text)
}

fn pack_benchmarks(c: &mut Criterion) {
    let (manifest_text, lock_text) = pack_documents();
    let parsed_manifest = pack_core::io::parse_manifest(&manifest_text).expect("parse manifest");
    let parsed_lock = pack_core::io::parse_lock(&lock_text).expect("parse lock");
    let manifest = parsed_manifest.manifest;
    let lock = parsed_lock.lock;

    let mut group = c.benchmark_group("pack/parse");
    group.bench_function("manifest_40_deps", |bencher| {
        bencher.iter(|| black_box(pack_core::io::parse_manifest(&manifest_text).expect("parse")))
    });
    group.bench_function("lock_40_artifacts", |bencher| {
        bencher.iter(|| black_box(pack_core::io::parse_lock(&lock_text).expect("parse")))
    });
    group.finish();

    let mut group = c.benchmark_group("pack/lock");
    group.bench_function("digest_40_artifacts", |bencher| {
        bencher.iter(|| black_box(pack_lock::compute_digest(&lock).expect("digest")))
    });
    group.bench_function("verify_40_artifacts", |bencher| {
        bencher.iter(|| black_box(pack_lock::verify_lock(&manifest, &lock)))
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// launcher-resolver
// ---------------------------------------------------------------------------

const LIBRARIES_PER_LAYER: usize = 100;

fn version_document(id: &str, inherits_from: Option<&str>, prefix: &str) -> String {
    let libraries: Vec<serde_json::Value> = (0..LIBRARIES_PER_LAYER)
        .map(|index| {
            let name = format!("org.example:{prefix}{index:03}:1.0.0");
            let file = format!("{prefix}{index:03}-1.0.0.jar");
            serde_json::json!({
                "name": name,
                "downloads": {
                    "artifact": {
                        "url": format!(
                            "https://maven.example.org/org/example/{prefix}{index:03}/1.0.0/{file}"
                        ),
                        "path": format!("org/example/{prefix}{index:03}/1.0.0/{file}"),
                        "sha1": format!("{:040x}", index + 1),
                        "size": 4096
                    }
                }
            })
        })
        .collect();

    serde_json::json!({
        "id": id,
        "type": "release",
        "mainClass": "net.minecraft.client.main.Main",
        "inheritsFrom": inherits_from,
        "downloads": {
            "client": {
                "url": "https://piston.example.org/versions/1.21.1/client.jar",
                "sha1": "0".repeat(40),
                "size": 26_000_000u64
            }
        },
        "arguments": {
            "game": ["--username", "${auth_player_name}"],
            "jvm": ["-Djava.library.path=${natives_directory}"]
        },
        "libraries": libraries
    })
    .to_string()
}

fn resolver_benchmarks(c: &mut Criterion) {
    let parent_document = version_document("bench-parent", None, "parent-lib-");
    let child_document = version_document("bench-child", Some("bench-parent"), "child-lib-");
    let parent: VersionJson = serde_json::from_str(&parent_document).expect("parent version json");
    let child: VersionJson = serde_json::from_str(&child_document).expect("child version json");

    let merged = resolve_version(&child, None, |requested| {
        (requested == "bench-parent").then(|| parent.clone())
    })
    .expect("merge inheritance chain");
    assert_eq!(
        merged.library_count(),
        LIBRARIES_PER_LAYER * 2,
        "every library from both layers must survive the merge"
    );

    let context = ResolveContext::new(Os::Windows, Architecture::X86_64);

    let mut group = c.benchmark_group("launcher-resolver");
    group.bench_function("merge_200_libraries", |bencher| {
        bencher.iter(|| {
            black_box(
                resolve_version(&child, None, |requested| {
                    (requested == "bench-parent").then(|| parent.clone())
                })
                .expect("merge"),
            )
        })
    });
    group.bench_function("resolve_200_libraries", |bencher| {
        let request = launcher_resolver::ResolveRequest::new(&merged, context.clone());
        bencher.iter(|| {
            black_box(
                DependencyResolver::new()
                    .resolve(&request)
                    .expect("resolve dependencies"),
            )
        })
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// pack-sync
// ---------------------------------------------------------------------------

fn snapshot_file(path: &str, size: u64, seed: u32, kind: SnapshotFileKind) -> SnapshotFile {
    SnapshotFile {
        path: path.to_owned(),
        size,
        sha256: Some(format!("{seed:064x}")),
        kind,
        source: None,
        override_scope: None,
    }
}

/// 1000 files split over the nine three-way cases the planner cares about.
fn sync_snapshots() -> (InstanceSnapshot, InstanceSnapshot, InstanceSnapshot) {
    let mut base = BTreeMap::new();
    let mut local = BTreeMap::new();
    let mut remote = BTreeMap::new();

    let add_base = |files: &mut BTreeMap<String, SnapshotFile>, path: String, seed: u32| {
        files.insert(
            path.clone(),
            snapshot_file(
                &path,
                1_024 + u64::from(seed),
                seed,
                SnapshotFileKind::Artifact,
            ),
        );
    };
    let add_local = |files: &mut BTreeMap<String, SnapshotFile>, path: String, seed: u32| {
        files.insert(
            path.clone(),
            snapshot_file(
                &path,
                1_024 + u64::from(seed),
                seed,
                SnapshotFileKind::Local,
            ),
        );
    };
    let add_remote = |files: &mut BTreeMap<String, SnapshotFile>, path: String, seed: u32| {
        files.insert(
            path.clone(),
            snapshot_file(
                &path,
                1_024 + u64::from(seed),
                seed,
                SnapshotFileKind::Artifact,
            ),
        );
    };

    // unchanged
    for index in 0..600u32 {
        let path = format!("mods/stable-{index:04}.jar");
        add_base(&mut base, path.clone(), index);
        add_local(&mut local, path.clone(), index);
        add_remote(&mut remote, path, index);
    }
    // remote-only change
    for index in 0..120u32 {
        let path = format!("mods/remote-{index:04}.jar");
        add_base(&mut base, path.clone(), index);
        add_local(&mut local, path.clone(), index);
        add_remote(&mut remote, path, index + 10_000);
    }
    // local-only edit of a mergeable config
    for index in 0..120u32 {
        let path = format!("config/edited-{index:04}.json");
        add_base(&mut base, path.clone(), index);
        add_local(&mut local, path.clone(), index + 20_000);
        add_remote(&mut remote, path, index);
    }
    // both sides changed the same way
    for index in 0..60u32 {
        let path = format!("mods/same-{index:04}.jar");
        add_base(&mut base, path.clone(), index);
        add_local(&mut local, path.clone(), index + 30_000);
        add_remote(&mut remote, path, index + 30_000);
    }
    // both sides changed differently: managed jars conflict
    for index in 0..50u32 {
        let path = format!("mods/conflict-{index:04}.jar");
        add_base(&mut base, path.clone(), index);
        add_local(&mut local, path.clone(), index + 40_000);
        add_remote(&mut remote, path, index + 50_000);
    }
    // remote added
    for index in 0..20u32 {
        let path = format!("mods/new-{index:04}.jar");
        add_remote(&mut remote, path, index + 60_000);
    }
    // local deleted, remote kept
    for index in 0..15u32 {
        let path = format!("mods/deleted-{index:04}.jar");
        add_base(&mut base, path.clone(), index);
        add_remote(&mut remote, path, index);
    }
    // local added
    for index in 0..15u32 {
        let path = format!("config/user-{index:04}.json");
        add_local(&mut local, path, index + 70_000);
    }

    (
        InstanceSnapshot {
            files: base.into_values().collect(),
            ..InstanceSnapshot::default()
        },
        InstanceSnapshot {
            files: local.into_values().collect(),
            ..InstanceSnapshot::default()
        },
        InstanceSnapshot {
            files: remote.into_values().collect(),
            ..InstanceSnapshot::default()
        },
    )
}

fn sync_benchmarks(c: &mut Criterion) {
    let (base, local, remote) = sync_snapshots();
    let policy = SyncPolicy {
        rules: vec![
            PolicyRule {
                pattern: "config/**".to_owned(),
                policy: FilePolicy::Mergeable,
            },
            PolicyRule {
                pattern: "mods/**".to_owned(),
                policy: FilePolicy::Managed,
            },
        ],
        ..SyncPolicy::default()
    };

    let mut group = c.benchmark_group("pack-sync");
    group.bench_function("compile_policy", |bencher| {
        bencher.iter(|| black_box(policy.compile().expect("compile policy")))
    });
    group.bench_function("plan_1000_files", |bencher| {
        bencher.iter(|| black_box(plan(&base, &local, &remote, &policy).expect("sync plan")))
    });
    let compiled = policy.compile().expect("compile policy");
    group.bench_function("plan_1000_files_precompiled", |bencher| {
        bencher.iter(|| {
            black_box(
                plan_with_compiled(&base, &local, &remote, &compiled, None).expect("sync plan"),
            )
        })
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// pack-diff
// ---------------------------------------------------------------------------

/// Roughly 256 KiB of `option.<n> = value` lines, with edits, deletions and
/// insertions spread through the middle so Myers has real work to do.
fn config_pair() -> (String, String) {
    let mut base = String::with_capacity(300 * 1024);
    let mut local = String::with_capacity(300 * 1024);
    for index in 0..10_000usize {
        let line = format!("option.{index:05} = value-{index}\n");
        base.push_str(&line);
        if index % 127 == 0 {
            local.push_str(&format!("option.{index:05} = changed-{index}\n"));
        } else if index % 251 == 0 {
            // line removed by the local edit
        } else {
            local.push_str(&line);
        }
        if index % 333 == 0 {
            local.push_str(&format!("extra.{index:05} = inserted-{index}\n"));
        }
    }
    (base, local)
}

fn diff_benchmarks(c: &mut Criterion) {
    let (base, local) = config_pair();
    let mut group = c.benchmark_group("pack-diff");
    group.throughput(Throughput::Bytes((base.len() + local.len()) as u64));
    group.bench_function("text_256KiB", |bencher| {
        bencher.iter(|| {
            black_box(pack_diff::diff_bytes(
                black_box(base.as_bytes()),
                black_box(local.as_bytes()),
                &pack_diff::ContentLimits::default(),
            ))
        })
    });
    group.finish();
}

// ---------------------------------------------------------------------------
// launcher-download: intentionally absent, see the module docs.
// ---------------------------------------------------------------------------

criterion_group!(
    benchmarks,
    utils_benchmarks,
    storage_benchmarks,
    pack_benchmarks,
    resolver_benchmarks,
    sync_benchmarks,
    diff_benchmarks
);
criterion_main!(benchmarks);
