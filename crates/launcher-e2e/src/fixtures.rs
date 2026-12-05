//! Generated Mojang and Fabric metadata served from the fixture origin.
//!
//! The shapes mirror the real documents closely enough to exercise the production
//! parsers, rule engine, Maven sidecar path and asset planner. Files are tiny; no game
//! or JVM is ever started.

use launcher_utils::{HashAlgorithm, hash_reader};
use serde_json::{Value, json};

use crate::fixture::FixtureServer;

/// One library the vanilla fixture publishes.
#[derive(Clone, Debug)]
pub struct FixtureLibrary {
    /// Maven coordinate.
    pub name: String,
    /// Path relative to the libraries root.
    pub relative: String,
    /// SHA-1 in the version metadata.
    pub sha1: String,
    /// Size in bytes.
    pub size: u64,
    /// Fixture route serving the jar.
    pub route: String,
}

/// One asset object the fixture publishes.
#[derive(Clone, Debug)]
pub struct FixtureAsset {
    /// Logical index key.
    pub logical: String,
    /// SHA-1 content id.
    pub sha1: String,
    /// Size in bytes.
    pub size: u64,
    /// Fixture route (`/<2>/<hash>`).
    pub route: String,
}

/// Everything the vanilla fixture generated.
#[derive(Clone, Debug)]
pub struct VanillaFixture {
    /// Game version id.
    pub version: String,
    /// Client jar SHA-1.
    pub client_sha1: String,
    /// Client jar route.
    pub client_route: String,
    /// Libraries on the launch classpath.
    pub libraries: Vec<FixtureLibrary>,
    /// Asset index id.
    pub asset_index_id: String,
    /// Asset index SHA-1.
    pub asset_index_sha1: String,
    /// Asset index route.
    pub asset_index_route: String,
    /// Asset objects.
    pub assets: Vec<FixtureAsset>,
}

/// Fabric metadata generated on top of a vanilla fixture.
#[derive(Clone, Debug)]
pub struct FabricFixture {
    /// Derived profile id.
    pub profile_id: String,
    /// Loader version.
    pub loader_version: String,
    /// Loader jar route.
    pub loader_route: String,
    /// Loader jar SHA-1.
    pub loader_sha1: String,
    /// Loader `.sha1` sidecar route.
    pub loader_sidecar_route: String,
    /// ASM jar route.
    pub asm_route: String,
    /// ASM jar SHA-1.
    pub asm_sha1: String,
    /// ASM jar relative Maven path.
    pub asm_relative: String,
}

/// SHA-1 helper.
pub fn sha1(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha1, bytes).expect("sha1")
}

/// SHA-256 helper.
pub fn sha256(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha256, bytes).expect("sha256")
}

/// SHA-512 helper.
pub fn sha512(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha512, bytes).expect("sha512")
}

fn library(
    name: &str,
    relative: &str,
    route: &str,
    url: &str,
    bytes: &[u8],
) -> (FixtureLibrary, Value) {
    let sha1 = sha1(bytes);
    let value = json!({
        "name": name,
        "downloads": {
            "artifact": {
                "path": relative,
                "sha1": sha1,
                "size": bytes.len() as u64,
                "url": url,
            }
        }
    });
    (
        FixtureLibrary {
            name: name.to_owned(),
            relative: relative.to_owned(),
            sha1,
            size: bytes.len() as u64,
            route: route.to_owned(),
        },
        value,
    )
}

/// Publish a fake Mojang manifest, version JSON, client jar, two libraries and two
/// content-addressed assets. `base` is the fixture origin, used for absolute URLs.
pub fn publish_vanilla(server: &FixtureServer, base: &str, version: &str) -> VanillaFixture {
    let client = b"e2e-client-jar-bytes".to_vec();
    let lib1 = b"e2e-library-one".to_vec();
    let lib2 = b"e2e-library-two-bytes".to_vec();
    let asset_a = b"e2e-asset-alpha".to_vec();
    let asset_b = b"e2e-asset-beta-bytes".to_vec();

    let (lib1_fixture, lib1_json) = library(
        "com.example:lib1:1.0",
        "com/example/lib1/1.0/lib1-1.0.jar",
        "/lib1.jar",
        &format!("{base}/lib1.jar"),
        &lib1,
    );
    let (lib2_fixture, lib2_json) = library(
        "com.example:lib2:1.0",
        "com/example/lib2/1.0/lib2-1.0.jar",
        "/lib2.jar",
        &format!("{base}/lib2.jar"),
        &lib2,
    );

    let asset_a_sha1 = sha1(&asset_a);
    let asset_b_sha1 = sha1(&asset_b);
    let asset_a_route = format!("/{}/{}", &asset_a_sha1[..2], asset_a_sha1);
    let asset_b_route = format!("/{}/{}", &asset_b_sha1[..2], asset_b_sha1);
    let index = json!({
        "objects": {
            "minecraft/lang/en_us.json": {"hash": asset_a_sha1, "size": asset_a.len() as u64},
            "minecraft/sounds/a.ogg": {"hash": asset_b_sha1, "size": asset_b.len() as u64},
        }
    });
    let index_bytes = serde_json::to_vec(&index).expect("asset index should serialize");
    let index_sha1 = sha1(&index_bytes);
    let total = (asset_a.len() + asset_b.len()) as u64;

    let version_json = json!({
        "id": version,
        "type": "release",
        "time": "2024-01-01T00:00:00+00:00",
        "releaseTime": "2024-01-01T00:00:00+00:00",
        "mainClass": "net.minecraft.client.main.Main",
        "assets": "e2e",
        "assetIndex": {
            "id": "e2e",
            "sha1": index_sha1,
            "size": index_bytes.len() as u64,
            "totalSize": total,
            "url": format!("{base}/asset_index.json"),
        },
        "downloads": {
            "client": {
                "sha1": sha1(&client),
                "size": client.len() as u64,
                "url": format!("{base}/client.jar"),
            }
        },
        "javaVersion": {"component": "java-runtime-gamma", "majorVersion": 17},
        "arguments": {
            "game": [
                "--username", "${auth_player_name}",
                "--version", "${version_name}",
                "--gameDir", "${game_directory}",
                "--assetsDir", "${assets_root}",
                "--assetIndex", "${assets_index_name}",
                "--uuid", "${auth_uuid}",
                "--accessToken", "${auth_access_token}",
                "--versionType", "${version_type}"
            ],
            "jvm": [
                "-Djava.library.path=${natives_directory}",
                "-cp", "${classpath}"
            ]
        },
        "libraries": [lib1_json, lib2_json],
    });
    let version_bytes = serde_json::to_vec(&version_json).expect("version json should serialize");

    let manifest = json!({
        "latest": {"release": version, "snapshot": version},
        "versions": [
            {
                "id": version,
                "type": "release",
                "url": format!("{base}/version.json"),
                "time": "2024-01-01T00:00:00+00:00",
                "releaseTime": "2024-01-01T00:00:00+00:00",
                "sha1": sha1(&version_bytes),
                "complianceLevel": 1,
            }
        ]
    });
    let manifest_bytes = serde_json::to_vec(&manifest).expect("manifest should serialize");

    server.set_json("/version_manifest_v2.json", manifest_bytes);
    server.set_json("/version.json", version_bytes);
    server.set_bytes("/client.jar", client.clone());
    server.set_bytes("/lib1.jar", lib1.clone());
    server.set_bytes("/lib2.jar", lib2.clone());
    server.set_json("/asset_index.json", index_bytes);
    server.set_bytes(&asset_a_route, asset_a.clone());
    server.set_bytes(&asset_b_route, asset_b.clone());

    VanillaFixture {
        version: version.to_owned(),
        client_sha1: sha1(&client),
        client_route: "/client.jar".to_owned(),
        libraries: vec![lib1_fixture, lib2_fixture],
        asset_index_id: "e2e".to_owned(),
        asset_index_sha1: index_sha1,
        asset_index_route: "/asset_index.json".to_owned(),
        assets: vec![
            FixtureAsset {
                logical: "minecraft/lang/en_us.json".to_owned(),
                sha1: asset_a_sha1,
                size: asset_a.len() as u64,
                route: asset_a_route,
            },
            FixtureAsset {
                logical: "minecraft/sounds/a.ogg".to_owned(),
                sha1: asset_b_sha1,
                size: asset_b.len() as u64,
                route: asset_b_route,
            },
        ],
    }
}

/// Publish fake Fabric meta v2 endpoints and a Maven repository for the loader and
/// ASM. The loader library is deliberately hashless, so the adapter must verify it
/// through the `.sha1` sidecar exactly like the real Fabric profile.
pub fn publish_fabric(
    server: &FixtureServer,
    base: &str,
    game: &str,
    loader_version: &str,
) -> FabricFixture {
    let loader_jar = b"e2e-fabric-loader-jar".to_vec();
    let asm_jar = b"e2e-asm-jar-bytes".to_vec();
    let loader_sha1 = sha1(&loader_jar);
    let asm_sha1 = sha1(&asm_jar);
    let asm_relative = "org/ow2/asm/asm/9.10.1/asm-9.10.1.jar".to_owned();
    let profile_id = format!("fabric-loader-{loader_version}-{game}");

    let loader_route = format!(
        "/maven/net/fabricmc/fabric-loader/{loader_version}/fabric-loader-{loader_version}.jar"
    );
    let asm_route = format!("/maven/{asm_relative}");
    let loader_sidecar_route = format!("{loader_route}.sha1");

    let profile = json!({
        "id": profile_id.clone(),
        "inheritsFrom": game,
        "type": "release",
        "time": "2024-01-02T00:00:00+00:00",
        "releaseTime": "2024-01-02T00:00:00+00:00",
        "mainClass": "net.fabricmc.loader.impl.launch.knot.KnotClient",
        "arguments": {
            "game": [],
            "jvm": ["-DFabricMcEmu= net.minecraft.client.main.Main"]
        },
        "libraries": [
            {
                "name": format!("net.fabricmc:fabric-loader:{loader_version}"),
                "url": format!("{base}/maven/")
            },
            {
                "name": "org.ow2.asm:asm:9.10.1",
                "url": format!("{base}/maven/"),
                "md5": hash_reader(HashAlgorithm::Md5, asm_jar.as_slice()).expect("md5"),
                "sha1": asm_sha1.clone(),
                "sha256": sha256(&asm_jar),
                "sha512": sha512(&asm_jar),
                "size": asm_jar.len() as u64,
            }
        ]
    });
    let games = json!([{"version": game, "stable": true}]);
    let loaders = json!([{
        "separator": ".",
        "build": 1,
        "maven": format!("net.fabricmc:fabric-loader:{loader_version}"),
        "version": loader_version,
        "stable": true,
    }]);

    server.set_json(
        "/v2/versions/game",
        serde_json::to_vec(&games).expect("games json"),
    );
    server.set_json(
        "/v2/versions/loader",
        serde_json::to_vec(&loaders).expect("loaders json"),
    );
    server.set_json(
        &format!("/v2/versions/loader/{game}/{loader_version}/profile/json"),
        serde_json::to_vec(&profile).expect("profile json"),
    );
    server.set_bytes(&loader_route, loader_jar);
    server.set_bytes(&loader_sidecar_route, format!("{loader_sha1}\n"));
    server.set_bytes(&asm_route, asm_jar);

    FabricFixture {
        profile_id,
        loader_version: loader_version.to_owned(),
        loader_route,
        loader_sha1,
        loader_sidecar_route,
        asm_route,
        asm_sha1,
        asm_relative,
    }
}
