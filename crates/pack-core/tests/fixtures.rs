//! Fixture-driven tests: the documents in `fixtures/` are the contract.

use pack_core::digest;
use pack_core::io;
use pack_core::model::{ArtifactSource, Environment, EnvironmentSupport, Side};
use pack_core::validation;

const MINIMAL_MANIFEST: &str = include_str!("../fixtures/minimal/pack.toml");
const MINIMAL_LOCK: &str = include_str!("../fixtures/minimal/pack.lock.json");
const FULL_MANIFEST: &str = include_str!("../fixtures/full/pack.toml");
const FULL_LOCK: &str = include_str!("../fixtures/full/pack.lock.json");
const LEGACY_MANIFEST: &str = include_str!("../fixtures/legacy/pack.v0.toml");
const LEGACY_LOCK: &str = include_str!("../fixtures/legacy/pack.lock.v0.json");
const UNSAFE_MANIFEST: &str = include_str!("../fixtures/invalid/unsafe-path.toml");
const UNKNOWN_FEATURE: &str = include_str!("../fixtures/invalid/unknown-feature.toml");
const MISSING_HASH: &str = include_str!("../fixtures/invalid/missing-hash.lock.json");
const DUPLICATE_TARGETS: &str = include_str!("../fixtures/invalid/duplicate-targets.lock.json");
const FLOATING_VERSION: &str = include_str!("../fixtures/invalid/floating-version.lock.json");
const UNKNOWN_SOURCE: &str = include_str!("../fixtures/invalid/unknown-source.lock.json");

fn sorted_manifest(mut manifest: pack_core::PackManifest) -> pack_core::PackManifest {
    manifest
        .dependencies
        .sort_by(|left, right| left.id.cmp(&right.id));
    manifest
}

#[test]
fn minimal_pack_parses_and_validates() {
    let parsed = io::parse_manifest(MINIMAL_MANIFEST).expect("manifest");
    assert!(parsed.migrations.is_noop());
    validation::validate_manifest(&parsed.manifest).expect("valid manifest");

    let lock = io::parse_lock(MINIMAL_LOCK).expect("lock").lock;
    validation::validate_lock(&lock).expect("valid lock");
    validation::validate_pair(&parsed.manifest, &lock).expect("consistent pair");
}

#[test]
fn minimal_pack_roundtrips() {
    let parsed = io::parse_manifest(MINIMAL_MANIFEST).expect("manifest");
    let text = io::serialize_manifest(&parsed.manifest).expect("serialize");
    let again = io::parse_manifest(&text).expect("reparse");
    assert_eq!(
        sorted_manifest(parsed.manifest),
        sorted_manifest(again.manifest.clone())
    );
    assert_eq!(
        text,
        io::serialize_manifest(&again.manifest).expect("stable")
    );

    let lock = io::parse_lock(MINIMAL_LOCK).expect("lock").lock;
    let text = io::serialize_lock(&lock).expect("serialize");
    let again = io::parse_lock(&text).expect("reparse").lock;
    assert_eq!(lock, again);
    assert_eq!(
        digest::compute(&lock).expect("digest"),
        digest::compute(&again).expect("digest")
    );
}

#[test]
fn full_pack_covers_every_source_kind() {
    let parsed = io::parse_manifest(FULL_MANIFEST).expect("manifest");
    validation::validate_manifest(&parsed.manifest).expect("valid manifest");
    let lock = io::parse_lock(FULL_LOCK).expect("lock").lock;
    validation::validate_lock(&lock).expect("valid lock");
    validation::validate_pair(&parsed.manifest, &lock).expect("consistent pair");

    let mut kinds: Vec<&str> = lock
        .artifacts
        .iter()
        .map(|artifact| artifact.source.kind_tag())
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    assert_eq!(
        kinds,
        [
            "artifact_store",
            "curseforge",
            "direct",
            "embedded",
            "git",
            "modrinth"
        ]
    );

    let optional = lock.artifact("modrinth-mod").expect("artifact");
    assert_eq!(
        optional.side.support_for(Environment::Client),
        EnvironmentSupport::Required
    );
    assert_eq!(
        optional.side.support_for(Environment::Server),
        EnvironmentSupport::Optional
    );
    assert!(matches!(optional.side, Side::Optional(_)));
    assert_eq!(lock.overrides.client.len(), 1);

    let release = lock.release.as_ref().expect("release");
    assert!(release.min_launcher_version.is_some());
    assert!(release.git_tag.is_some());
}

#[test]
fn full_pack_roundtrips_and_keeps_the_digest() {
    let lock = io::parse_lock(FULL_LOCK).expect("lock").lock;
    let digest = digest::compute(&lock).expect("digest");
    let text = io::serialize_lock(&lock).expect("serialize");
    let again = io::parse_lock(&text).expect("reparse").lock;
    assert_eq!(lock, again);
    assert_eq!(digest, digest::compute(&again).expect("digest"));

    let manifest = io::parse_manifest(FULL_MANIFEST)
        .expect("manifest")
        .manifest;
    let text = io::serialize_manifest(&manifest).expect("serialize");
    let again = io::parse_manifest(&text).expect("reparse").manifest;
    assert_eq!(sorted_manifest(manifest), sorted_manifest(again));
}

#[test]
fn full_lock_digest_matches_the_fixture() {
    let lock = io::parse_lock(FULL_LOCK).expect("lock").lock;
    let actual = digest::compute(&lock).expect("digest");
    digest::verify(&lock).unwrap_or_else(|error| {
        panic!("fixture digest is stale: {error}; computed {actual}");
    });
}

#[test]
fn legacy_manifest_migrates() {
    let parsed = io::parse_manifest(LEGACY_MANIFEST).expect("manifest");
    assert_eq!(parsed.migrations.from, 0);
    assert_eq!(parsed.migrations.to, 1);
    assert_eq!(parsed.migrations.applied, ["manifest-v0-to-v1"]);
    validation::validate_manifest(&parsed.manifest).expect("valid after migration");
    assert_eq!(parsed.manifest.version.to_string(), "0.9.0");
    assert_eq!(parsed.manifest.dependencies.len(), 2);
}

#[test]
fn legacy_lock_migrates() {
    let parsed = io::parse_lock(LEGACY_LOCK).expect("lock");
    assert_eq!(parsed.migrations.applied, ["lock-v0-to-v1"]);
    validation::validate_lock(&parsed.lock).expect("valid after migration");
    assert_eq!(parsed.lock.runtime.game.version, "1.20.1");
    assert_eq!(parsed.lock.artifacts.len(), 1);
    assert_eq!(parsed.lock.overrides.common.len(), 1);
}

#[test]
fn migrated_legacy_documents_are_deterministic() {
    let first = io::parse_lock(LEGACY_LOCK).expect("lock").lock;
    let second = io::parse_lock(LEGACY_LOCK).expect("lock").lock;
    assert_eq!(first, second);
    assert_eq!(
        io::serialize_lock(&first).expect("serialize"),
        io::serialize_lock(&second).expect("serialize")
    );
}

#[test]
fn unsafe_target_is_rejected_by_validation() {
    let parsed = io::parse_manifest(UNSAFE_MANIFEST).expect("manifest parses");
    let error = validation::validate_manifest(&parsed.manifest).expect_err("unsafe");
    assert_eq!(error.code(), "unsafe_path");
}

#[test]
fn unknown_capability_fails_at_parse_time() {
    let error = io::parse_manifest(UNKNOWN_FEATURE).expect_err("unknown feature");
    assert_eq!(error.code(), "unknown_required_feature");
    assert!(error.to_string().contains("teleporters"));
}

#[test]
fn missing_hash_is_rejected_by_validation() {
    let lock = io::parse_lock(MISSING_HASH).expect("lock parses").lock;
    let error = validation::validate_lock(&lock).expect_err("missing hash");
    assert_eq!(error.code(), "missing_hash");
}

#[test]
fn duplicate_targets_are_rejected_case_insensitively() {
    let lock = io::parse_lock(DUPLICATE_TARGETS).expect("lock parses").lock;
    let error = validation::validate_lock(&lock).expect_err("duplicate");
    assert_eq!(error.code(), "duplicate_target");
}

#[test]
fn floating_loader_version_is_rejected() {
    let lock = io::parse_lock(FLOATING_VERSION).expect("lock parses").lock;
    let error = validation::validate_lock(&lock).expect_err("floating");
    assert_eq!(error.code(), "floating_version");
}

#[test]
fn unknown_source_type_fails_at_parse_time() {
    let error = io::parse_lock(UNKNOWN_SOURCE).expect_err("unknown source");
    assert_eq!(error.code(), "unknown_artifact_source");
}

#[test]
fn unknown_optional_fields_are_ignored() {
    let with_extra = MINIMAL_MANIFEST.replace(
        "[game]",
        "future_flag = true\n\n[game]\nfuture_sub_field = \"ignored\"\n",
    );
    let parsed = io::parse_manifest(&with_extra).expect("forward compatible");
    validation::validate_manifest(&parsed.manifest).expect("still valid");

    let lock = MINIMAL_LOCK.replace(
        "\"schemaVersion\": 1,",
        "\"schemaVersion\": 1,\n  \"futureOptional\": { \"anything\": true },",
    );
    let parsed = io::parse_lock(&lock).expect("forward compatible lock");
    validation::validate_lock(&parsed.lock).expect("still valid");
}

#[test]
fn future_schema_versions_are_rejected() {
    let manifest = MINIMAL_MANIFEST.replace("schema_version = 1", "schema_version = 2");
    let error = io::parse_manifest(&manifest).expect_err("future manifest");
    assert_eq!(error.code(), "unsupported_format_version");

    let lock = MINIMAL_LOCK.replace("\"schemaVersion\": 1", "\"schemaVersion\": 2");
    let error = io::parse_lock(&lock).expect_err("future lock");
    assert_eq!(error.code(), "unsupported_format_version");
}

#[test]
fn unknown_optional_fields_inside_nested_objects_are_ignored() {
    let lock = MINIMAL_LOCK.replace(
        "\"type\": \"embedded\"",
        "\"type\": \"embedded\", \"futureTransport\": \"ftp\"",
    );
    // the minimal fixture has no artifacts, so add a nested field through the full one
    let full = FULL_LOCK.replace(
        "\"store\": \"r2\",",
        "\"store\": \"r2\",\n        \"futureAuth\": { \"mode\": \"none\" },",
    );
    let parsed = io::parse_lock(&full).expect("nested unknown field is optional");
    validation::validate_lock(&parsed.lock).expect("still valid");
    let unchanged = io::parse_lock(&lock).expect("minimal lock still parses");
    validation::validate_lock(&unchanged.lock).expect("still valid");
}

#[test]
fn digest_ignores_artifact_order_in_the_file() {
    let value: serde_json::Value = serde_json::from_str(FULL_LOCK).expect("json");
    let mut reversed = value.clone();
    let artifacts = reversed["artifacts"].as_array_mut().expect("artifacts");
    artifacts.reverse();

    let original: pack_core::PackLock = serde_json::from_value(value).expect("lock");
    let shuffled: pack_core::PackLock = serde_json::from_value(reversed).expect("lock");
    assert_eq!(
        digest::compute(&original).expect("digest"),
        digest::compute(&shuffled).expect("digest")
    );
}

#[test]
fn validation_rejects_artifact_array_that_is_not_sorted() {
    let value: serde_json::Value = serde_json::from_str(FULL_LOCK).expect("json");
    let mut reversed = value;
    reversed["artifacts"]
        .as_array_mut()
        .expect("artifacts")
        .reverse();
    let lock: pack_core::PackLock = serde_json::from_value(reversed).expect("lock");
    let error = validation::validate_lock(&lock).expect_err("order");
    assert_eq!(error.code(), "non_deterministic_ordering");
}

#[test]
fn serialized_full_lock_is_canonical() {
    let lock = io::parse_lock(FULL_LOCK).expect("lock").lock;
    let text = io::serialize_lock(&lock).expect("serialize");
    let ids: Vec<&str> = lock.artifacts.iter().map(|a| a.id.as_str()).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted);
    let first_newline = text.find('\n').expect("multiline");
    assert!(first_newline > 0);
}

#[test]
fn sources_are_compared_by_value() {
    let lock = io::parse_lock(FULL_LOCK).expect("lock").lock;
    let sources: Vec<&ArtifactSource> = lock.artifacts.iter().map(|a| &a.source).collect();
    let embedded = sources
        .iter()
        .find(|source| matches!(source, ArtifactSource::Embedded { .. }))
        .expect("embedded");
    assert!(embedded.relative_paths().len() == 1);
    assert!(!embedded.is_network());
}
