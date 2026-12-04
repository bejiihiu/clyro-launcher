//! Deterministic migrations from older schema versions to the current one.
//!
//! Every migration is a pure function over the parsed document value: no clock, no
//! randomness, no iteration over unordered maps. A v0 document always migrates to
//! exactly the same v1 document, which is what makes the fixtures and the digest
//! meaningful.
//!
//! Migrations run before typed deserialization on purpose. Adding a new required
//! field later means writing one step here instead of teaching every model type to
//! accept two shapes forever.

use crate::error::{FormatKind, PackError};
use crate::schema::{
    LOCK_SCHEMA_VERSION, MANIFEST_SCHEMA_VERSION, SUPPORTED_LOCK_VERSIONS,
    SUPPORTED_MANIFEST_VERSIONS, lock_schema_version, manifest_schema_version,
};

/// What a migration run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Version the document started at.
    pub from: u32,
    /// Version the document is at now.
    pub to: u32,
    /// Names of the applied steps, in order.
    pub applied: Vec<&'static str>,
}

impl MigrationReport {
    /// True when the document was already current.
    pub fn is_noop(&self) -> bool {
        self.applied.is_empty()
    }
}

struct ManifestStep {
    from: u32,
    to: u32,
    name: &'static str,
    apply: fn(&mut toml::Value) -> Result<(), PackError>,
}

struct LockStep {
    from: u32,
    to: u32,
    name: &'static str,
    apply: fn(&mut serde_json::Value) -> Result<(), PackError>,
}

const MANIFEST_STEPS: &[ManifestStep] = &[ManifestStep {
    from: 0,
    to: 1,
    name: "manifest-v0-to-v1",
    apply: manifest_v0_to_v1,
}];

const LOCK_STEPS: &[LockStep] = &[LockStep {
    from: 0,
    to: 1,
    name: "lock-v0-to-v1",
    apply: lock_v0_to_v1,
}];

fn manifest_table_mut(value: &mut toml::Value) -> Result<&mut toml::Table, PackError> {
    value
        .as_table_mut()
        .ok_or_else(|| PackError::InvalidManifest {
            detail: "document root must be a table".to_owned(),
        })
}

fn take_string(table: &mut toml::Table, key: &str) -> Option<String> {
    match table.remove(key) {
        Some(toml::Value::String(value)) => Some(value),
        Some(other) => {
            // put it back untouched; the typed parser will report it
            table.insert(key.to_owned(), other);
            None
        }
        None => None,
    }
}

fn manifest_v0_to_v1(value: &mut toml::Value) -> Result<(), PackError> {
    let table = manifest_table_mut(value)?;

    // `pack_version` -> `version`
    if !table.contains_key("version")
        && let Some(version) = take_string(table, "pack_version")
    {
        table.insert("version".to_owned(), toml::Value::String(version));
    }

    // flat game version keys -> [game]
    if !table.contains_key("game") {
        let version =
            take_string(table, "minecraft_version").or_else(|| take_string(table, "game_version"));
        if let Some(version) = version {
            let mut game = toml::Table::new();
            game.insert("id".to_owned(), toml::Value::String("minecraft".to_owned()));
            game.insert("version".to_owned(), toml::Value::String(version));
            table.insert("game".to_owned(), toml::Value::Table(game));
        }
    }

    // `loader = "fabric"` + `loader_version = "..."` -> [loader]
    let legacy_loader = table.remove("loader");
    match legacy_loader {
        Some(toml::Value::String(kind)) => {
            let legacy_version = take_string(table, "loader_version");
            if kind != "vanilla"
                && let Some(version) = legacy_version
            {
                let mut loader = toml::Table::new();
                loader.insert("type".to_owned(), toml::Value::String(kind));
                loader.insert("version".to_owned(), toml::Value::String(version));
                table.insert("loader".to_owned(), toml::Value::Table(loader));
            }
        }
        Some(existing @ toml::Value::Table(_)) => {
            table.insert("loader".to_owned(), existing);
        }
        Some(other) => {
            table.insert("loader".to_owned(), other);
        }
        None => {}
    }

    // `java_major = 17` -> [java]
    if !table.contains_key("java")
        && let Some(major) = table.remove("java_major")
    {
        let mut java = toml::Table::new();
        java.insert("major".to_owned(), major);
        table.insert("java".to_owned(), toml::Value::Table(java));
    }

    // legacy kind spellings and `path` in dependency tables
    if let Some(toml::Value::Array(dependencies)) = table.get_mut("dependencies") {
        for dependency in dependencies {
            let Some(dependency) = dependency.as_table_mut() else {
                continue;
            };
            normalize_kind(dependency);
            if !dependency.contains_key("target")
                && let Some(path) = take_string(dependency, "path")
            {
                dependency.insert("target".to_owned(), toml::Value::String(path));
            }
        }
    }

    table.insert(
        "schema_version".to_owned(),
        toml::Value::Integer(i64::from(MANIFEST_SCHEMA_VERSION)),
    );
    Ok(())
}

fn normalize_kind(table: &mut toml::Table) {
    let Some(toml::Value::String(kind)) = table.get("type") else {
        return;
    };
    let normalized = match kind.as_str() {
        "resource_pack" => "resourcepack",
        "shader_pack" => "shaderpack",
        "data_pack" => "datapack",
        other => other,
    };
    if normalized != kind {
        table.insert(
            "type".to_owned(),
            toml::Value::String(normalized.to_owned()),
        );
    }
}

fn json_side(client: Option<bool>, server: Option<bool>) -> serde_json::Value {
    match (client.unwrap_or(false), server.unwrap_or(false)) {
        (true, true) => serde_json::json!("both"),
        (true, false) => serde_json::json!("client"),
        (false, true) => serde_json::json!("server"),
        (false, false) => serde_json::json!({
            "optional": { "client": "unsupported", "server": "unsupported" }
        }),
    }
}

fn take_json(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<serde_json::Value> {
    object.remove(key)
}

fn lock_v0_to_v1(value: &mut serde_json::Value) -> Result<(), PackError> {
    let root = value
        .as_object_mut()
        .ok_or_else(|| PackError::InvalidLock {
            detail: "document root must be an object".to_owned(),
        })?;

    // flat runtime -> runtime { game, loader, java }
    if !root.contains_key("runtime") {
        let mut runtime = serde_json::Map::new();
        if let Some(serde_json::Value::Object(minecraft)) = take_json(root, "minecraft") {
            let mut game = serde_json::Map::new();
            game.insert(
                "id".to_owned(),
                serde_json::Value::String("minecraft".to_owned()),
            );
            if let Some(version) = minecraft.get("version").cloned() {
                game.insert("version".to_owned(), version);
            }
            runtime.insert("game".to_owned(), serde_json::Value::Object(game));

            let loader_type = minecraft
                .get("loader")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let loader_version = minecraft.get("loaderVersion").cloned();
            if let (Some(loader_type), Some(loader_version)) = (loader_type, loader_version)
                && loader_type != "vanilla"
            {
                let mut loader = serde_json::Map::new();
                loader.insert("type".to_owned(), serde_json::Value::String(loader_type));
                loader.insert("version".to_owned(), loader_version);
                runtime.insert("loader".to_owned(), serde_json::Value::Object(loader));
            }
        }
        if let Some(major) = take_json(root, "javaMajor") {
            let mut java = serde_json::Map::new();
            java.insert("major".to_owned(), major);
            runtime.insert("java".to_owned(), serde_json::Value::Object(java));
        }
        root.insert("runtime".to_owned(), serde_json::Value::Object(runtime));
    }

    // `files` -> `artifacts`
    if !root.contains_key("artifacts")
        && let Some(serde_json::Value::Array(files)) = take_json(root, "files")
    {
        let mut artifacts = Vec::with_capacity(files.len());
        for file in files {
            let serde_json::Value::Object(mut file) = file else {
                continue;
            };
            if let Some(serde_json::Value::String(kind)) = file.get("type") {
                let normalized = match kind.as_str() {
                    "resource_pack" => "resourcepack",
                    "shader_pack" => "shaderpack",
                    "data_pack" => "datapack",
                    other => other,
                };
                file.insert(
                    "kind".to_owned(),
                    serde_json::Value::String(normalized.to_owned()),
                );
                file.remove("type");
            }
            if let Some(path) = take_json(&mut file, "path") {
                file.insert("target".to_owned(), path);
            }
            let client = take_json(&mut file, "client").and_then(|value| value.as_bool());
            let server = take_json(&mut file, "server").and_then(|value| value.as_bool());
            file.insert("side".to_owned(), json_side(client, server));

            let mut hashes = serde_json::Map::new();
            if let Some(sha256) = take_json(&mut file, "sha256") {
                hashes.insert("sha256".to_owned(), sha256);
            }
            if let Some(sha1) = take_json(&mut file, "sha1") {
                hashes.insert("sha1".to_owned(), sha1);
            }
            if let Some(sha512) = take_json(&mut file, "sha512") {
                hashes.insert("sha512".to_owned(), sha512);
            }
            if !hashes.is_empty() {
                file.insert("hashes".to_owned(), serde_json::Value::Object(hashes));
            }
            artifacts.push(serde_json::Value::Object(file));
        }
        root.insert("artifacts".to_owned(), serde_json::Value::Array(artifacts));
    }

    // override entries carried flat hashes
    if let Some(serde_json::Value::Object(overrides)) = root.get_mut("overrides") {
        for (_set, entries) in overrides.iter_mut() {
            let serde_json::Value::Array(entries) = entries else {
                continue;
            };
            for entry in entries {
                let serde_json::Value::Object(entry) = entry else {
                    continue;
                };
                if entry.contains_key("hashes") {
                    continue;
                }
                let mut hashes = serde_json::Map::new();
                if let Some(sha256) = take_json(entry, "sha256") {
                    hashes.insert("sha256".to_owned(), sha256);
                }
                if let Some(sha1) = take_json(entry, "sha1") {
                    hashes.insert("sha1".to_owned(), sha1);
                }
                if let Some(sha512) = take_json(entry, "sha512") {
                    hashes.insert("sha512".to_owned(), sha512);
                }
                if !hashes.is_empty() {
                    entry.insert("hashes".to_owned(), serde_json::Value::Object(hashes));
                }
            }
        }
    }

    root.insert(
        "schemaVersion".to_owned(),
        serde_json::Value::from(LOCK_SCHEMA_VERSION),
    );
    Ok(())
}

fn unsupported_manifest(found: u32) -> PackError {
    PackError::UnsupportedFormatVersion {
        format: FormatKind::Manifest,
        found,
        supported: SUPPORTED_MANIFEST_VERSIONS.to_vec(),
    }
}

fn unsupported_lock(found: u32) -> PackError {
    PackError::UnsupportedFormatVersion {
        format: FormatKind::Lock,
        found,
        supported: SUPPORTED_LOCK_VERSIONS.to_vec(),
    }
}

/// Migrates a manifest value to [`MANIFEST_SCHEMA_VERSION`] in place.
pub fn migrate_manifest(value: &mut toml::Value) -> Result<MigrationReport, PackError> {
    let from = manifest_schema_version(value)?;
    if from > MANIFEST_SCHEMA_VERSION {
        return Err(unsupported_manifest(from));
    }
    let mut current = from;
    let mut applied = Vec::new();
    while current < MANIFEST_SCHEMA_VERSION {
        let step = MANIFEST_STEPS
            .iter()
            .find(|step| step.from == current)
            .ok_or(PackError::MigrationUnavailable {
                format: FormatKind::Manifest,
                from: current,
                to: MANIFEST_SCHEMA_VERSION,
            })?;
        (step.apply)(value)?;
        current = step.to;
        applied.push(step.name);
    }
    Ok(MigrationReport {
        from,
        to: current,
        applied,
    })
}

/// Migrates a lock value to [`LOCK_SCHEMA_VERSION`] in place.
pub fn migrate_lock(value: &mut serde_json::Value) -> Result<MigrationReport, PackError> {
    let from = lock_schema_version(value)?;
    if from > LOCK_SCHEMA_VERSION {
        return Err(unsupported_lock(from));
    }
    let mut current = from;
    let mut applied = Vec::new();
    while current < LOCK_SCHEMA_VERSION {
        let step = LOCK_STEPS.iter().find(|step| step.from == current).ok_or(
            PackError::MigrationUnavailable {
                format: FormatKind::Lock,
                from: current,
                to: LOCK_SCHEMA_VERSION,
            },
        )?;
        (step.apply)(value)?;
        current = step.to;
        applied.push(step.name);
    }
    Ok(MigrationReport {
        from,
        to: current,
        applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const V0_MANIFEST: &str = r#"
schema_version = 0
id = "com.example.legacy"
name = "Legacy"
pack_version = "0.9.0"
minecraft_version = "1.20.1"
loader = "fabric"
loader_version = "0.15.0"
java_major = 17

[[dependencies]]
id = "sodium"
type = "mod"
provider = "modrinth"
project_id = "AANobbMI"
version = "0.5.11"
target = "mods/sodium.jar"
side = "client"
required = true

[[dependencies]]
id = "legacy-config"
type = "resource_pack"
provider = "modrinth"
project_id = "abc"
target = "resourcepacks/x.zip"
side = "both"
required = false
"#;

    #[test]
    fn v0_manifest_migrates_to_v1() {
        let mut value: toml::Value = toml::from_str(V0_MANIFEST).expect("toml");
        let report = migrate_manifest(&mut value).expect("migrate");
        assert_eq!(report.from, 0);
        assert_eq!(report.to, 1);
        assert_eq!(report.applied, ["manifest-v0-to-v1"]);

        let manifest: crate::model::PackManifest = value.try_into().expect("parse");
        assert_eq!(manifest.version, semver::Version::new(0, 9, 0));
        assert_eq!(manifest.game.version, "1.20.1");
        let loader = manifest.loader.expect("loader");
        assert_eq!(
            loader.loader_type,
            crate::model::runtime::LoaderType::Fabric
        );
        assert_eq!(loader.version, "0.15.0");
        assert_eq!(manifest.java.expect("java").major, 17);
        assert_eq!(manifest.dependencies.len(), 2);
        assert_eq!(
            manifest.dependencies[1].kind,
            crate::model::dependency::DependencyKind::ResourcePack
        );
        assert!(manifest.dependencies[0].is_required());
        assert!(!manifest.dependencies[1].is_required());
    }

    #[test]
    fn migration_is_idempotent() {
        let mut once: toml::Value = toml::from_str(V0_MANIFEST).expect("toml");
        migrate_manifest(&mut once).expect("first");
        let mut twice = once.clone();
        let report = migrate_manifest(&mut twice).expect("second");
        assert!(report.is_noop());
        assert_eq!(once, twice);
    }

    #[test]
    fn future_manifest_is_rejected() {
        let mut value: toml::Value = toml::from_str("schema_version = 7\n").expect("toml");
        assert!(matches!(
            migrate_manifest(&mut value),
            Err(PackError::UnsupportedFormatVersion { found: 7, .. })
        ));
    }

    const V0_LOCK: &str = r#"
{
  "schemaVersion": 0,
  "pack": { "id": "com.example.legacy", "version": "0.9.0" },
  "minecraft": { "version": "1.20.1", "loader": "fabric", "loaderVersion": "0.15.0" },
  "javaMajor": 17,
  "files": [
    {
      "id": "sodium",
      "type": "mod",
      "path": "mods/sodium.jar",
      "size": 1024,
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "sha1": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "client": true,
      "server": false,
      "required": true,
      "source": { "type": "embedded", "path": "objects/sodium.jar" }
    }
  ],
  "overrides": {
    "common": [
      { "path": "config/a.json", "size": 10, "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc" }
    ],
    "client": [],
    "server": []
  }
}
"#;

    #[test]
    fn v0_lock_migrates_to_v1() {
        let mut value: serde_json::Value = serde_json::from_str(V0_LOCK).expect("json");
        let report = migrate_lock(&mut value).expect("migrate");
        assert_eq!(report.applied, ["lock-v0-to-v1"]);

        let lock: crate::model::PackLock = serde_json::from_value(value).expect("parse");
        assert_eq!(lock.runtime.game.version, "1.20.1");
        assert_eq!(
            lock.runtime.loader.expect("loader").loader_type,
            crate::model::runtime::LoaderType::Fabric
        );
        assert_eq!(lock.runtime.java.expect("java").major, 17);
        assert_eq!(lock.artifacts.len(), 1);
        assert_eq!(lock.artifacts[0].target, "mods/sodium.jar");
        assert_eq!(lock.artifacts[0].side, crate::model::side::Side::Client);
        assert_eq!(lock.overrides.common.len(), 1);
        assert_eq!(
            lock.overrides.common[0].hashes.sha256(),
            Some("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc")
        );
    }

    #[test]
    fn v0_lock_with_no_environment_becomes_an_empty_matrix() {
        let source: serde_json::Value = serde_json::from_str(V0_LOCK).expect("json");
        let mut value = source.clone();
        value["files"][0]["client"] = serde_json::Value::Bool(false);
        let _ = migrate_lock(&mut value).expect("migrate");
        let side = &value["artifacts"][0]["side"];
        assert_eq!(
            side,
            &serde_json::json!({
                "optional": { "client": "unsupported", "server": "unsupported" }
            })
        );
    }
}
