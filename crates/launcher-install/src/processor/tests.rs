//! Processor engine tests.
//!
//! Every fixture is a real zip built at test time; every run goes through the
//! real resolution and verification code. Only the process spawn is replaced,
//! because that is the external boundary.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use launcher_metadata::{InstallProfile, InstallerArchive, ProcessorSide};
use launcher_utils::{HashAlgorithm, hash_reader};
use serde_json::{Value, json};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;
use crate::events::CancelToken;

const VERSION_JSON: &str = r#"{"id":"1.20.1-forge-47.4.10","inheritsFrom":"1.20.1","mainClass":"cpw.mods.modlauncher.Launcher","arguments":{"game":[],"jvm":[]}}"#;
const PROC_JAR: &str = "net/example/proc/1.0/proc-1.0.jar";
const PROC_COORD: &str = "net.example:proc:1.0";
const EXTRA_JAR: &str = "net/example/extra/2.0/extra-2.0.jar";
const EXTRA_COORD: &str = "net.example:extra:2.0";
const MAIN_CLASS: &str = "com.example.Main";

fn options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

fn jar_with_manifest(main_class: &str) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer
            .start_file("META-INF/MANIFEST.MF", options())
            .unwrap();
        writer
            .write_all(
                format!("Manifest-Version: 1.0\r\nMain-Class: {main_class}\r\n\r\n").as_bytes(),
            )
            .unwrap();
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

fn build_installer(
    profile: &str,
    extra: Vec<(String, Vec<u8>)>,
) -> (TempDir, InstallerArchive, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer
            .start_file("install_profile.json", options())
            .unwrap();
        writer.write_all(profile.as_bytes()).unwrap();
        writer.start_file("version.json", options()).unwrap();
        writer.write_all(VERSION_JSON.as_bytes()).unwrap();
        for (name, bytes) in extra {
            writer.start_file(name, options()).unwrap();
            writer.write_all(&bytes).unwrap();
        }
        writer.finish().unwrap();
    }
    let bytes = cursor.into_inner();
    let path = temp.path().join("installer.jar");
    fs::write(&path, &bytes).unwrap();
    let archive = InstallerArchive::open(&bytes).unwrap();
    (temp, archive, path)
}

fn profile_json(processors: Vec<Value>, data: Value, libraries: Vec<Value>) -> String {
    json!({
        "spec": 0,
        "profile": "forge",
        "version": "1.20.1-forge-47.4.10",
        "minecraft": "1.20.1",
        "json": "/version.json",
        "data": data,
        "processors": processors,
        "libraries": libraries,
    })
    .to_string()
}

fn processor(
    jar: &str,
    classpath: Vec<&str>,
    args: Vec<&str>,
    outputs: Value,
    sides: Vec<&str>,
) -> Value {
    json!({
        "jar": jar,
        "classpath": classpath,
        "args": args,
        "outputs": outputs,
        "sides": sides,
    })
}

fn output_map(path: &str, sha1: &str) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(path.to_owned(), Value::String(sha1.to_owned()));
    Value::Object(map)
}

fn data_entry(value: &str) -> Value {
    json!({"client": value, "server": value})
}

fn library_entry(name: &str, url: &str, sha1: &str, size: u64) -> Value {
    json!({
        "name": name,
        "downloads": {
            "artifact": {
                "url": url,
                "sha1": sha1,
                "size": size,
            }
        }
    })
}

fn sha1_hex(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha1, bytes).unwrap()
}

fn input(archive: InstallerArchive, installer_path: &Path, staging: &TempDir) -> ProcessorInput {
    ProcessorInput::new(
        archive,
        installer_path,
        ProcessorSide::Client,
        staging.path(),
        "/game/minecraft.jar",
        "1.20.1",
        "/java/bin/java",
    )
    .with_policy(ProcessorPolicy::consent())
}

#[derive(Default)]
struct TestInner {
    outcomes: Mutex<VecDeque<ProcessOutcome>>,
    requests: Mutex<Vec<ProcessRequest>>,
    writes: Mutex<Vec<(PathBuf, Vec<u8>)>>,
}

#[derive(Clone, Default)]
struct TestRunner {
    inner: Arc<TestInner>,
}

impl TestRunner {
    fn with_outcomes(outcomes: Vec<ProcessOutcome>) -> Self {
        let runner = Self::default();
        runner.inner.outcomes.lock().unwrap().extend(outcomes);
        runner
    }

    fn writing(self, path: PathBuf, bytes: Vec<u8>) -> Self {
        self.inner.writes.lock().unwrap().push((path, bytes));
        self
    }

    fn requests(&self) -> Vec<ProcessRequest> {
        self.inner.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProcessRunner for TestRunner {
    async fn run(&self, request: ProcessRequest) -> Result<ProcessOutcome, ProcessorError> {
        for (path, bytes) in self.inner.writes.lock().unwrap().iter() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, bytes).unwrap();
        }
        self.inner.requests.lock().unwrap().push(request);
        Ok(self
            .inner
            .outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(success))
    }
}

fn success() -> ProcessOutcome {
    ProcessOutcome {
        exit_code: Some(0),
        timed_out: false,
        cancelled: false,
        duration: Duration::from_millis(1),
        stdout: ProcessText::default(),
        stderr: ProcessText::default(),
    }
}

async fn run_with(
    input: ProcessorInput,
    runner: TestRunner,
) -> Result<ProcessorReport, ProcessorError> {
    engine(runner).run(input, CancelToken::new()).await
}

fn engine(runner: TestRunner) -> ProcessorEngine {
    ProcessorEngine::with_runner(Arc::new(runner))
}

#[tokio::test]
async fn resolves_literals_data_and_library_entries() {
    let data = json!({
        "LITERAL": data_entry("'hello'"),
        "MC_JAR": data_entry("[net.minecraft:client:1.20.1]"),
        "MAP": data_entry("/data/mappings.txt"),
    });
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![EXTRA_COORD],
            vec![
                "--literal",
                "{LITERAL}",
                "--jar",
                "{MC_JAR}",
                "--map",
                "{MAP}",
            ],
            json!({}),
            vec![],
        )],
        data,
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![
            (format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS)),
            (format!("maven/{EXTRA_JAR}"), b"extra".to_vec()),
            (
                "maven/net/minecraft/client/1.20.1/client-1.20.1.jar".to_owned(),
                b"minecraft".to_vec(),
            ),
            ("data/mappings.txt".to_owned(), b"mappings".to_vec()),
        ],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    let report = run_with(input(archive, &installer_path, &staging), runner.clone())
        .await
        .unwrap();

    assert_eq!(report.executed, 1);
    let requests = runner.requests();
    assert_eq!(requests.len(), 1);
    let args = requests[0]
        .args
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let literal = args.iter().position(|value| value == "--literal").unwrap();
    assert_eq!(args[literal + 1], "hello");
    assert!(
        args[literal + 3].ends_with("libraries/net/minecraft/client/1.20.1/client-1.20.1.jar"),
        "{}",
        args[literal + 3]
    );
    assert!(
        args[literal + 5].ends_with("installer/data/mappings.txt"),
        "{}",
        args[literal + 5]
    );
    assert_eq!(
        fs::read(staging.path().join("installer/data/mappings.txt")).unwrap(),
        b"mappings".to_vec()
    );
    assert!(
        staging
            .path()
            .join("libraries/net/minecraft/client/1.20.1/client-1.20.1.jar")
            .is_file()
    );
}

#[tokio::test]
async fn data_path_traversal_is_rejected_by_the_profile_parser() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({"EVIL": data_entry("/data/../../evil")}),
        vec![],
    );
    assert!(InstallProfile::parse(&profile).is_err());
}

#[tokio::test]
async fn interpolates_library_variables_and_inline_coordinates() {
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec![
                "--explicit",
                "{LIBRARY:net.example:extra:2.0}",
                "--inline",
                "[net.example:extra:2.0]",
            ],
            json!({}),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![
            (format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS)),
            (format!("maven/{EXTRA_JAR}"), b"extra".to_vec()),
        ],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    run_with(input(archive, &installer_path, &staging), runner.clone())
        .await
        .unwrap();

    let args = runner.requests()[0]
        .args
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let explicit = args.iter().position(|value| value == "--explicit").unwrap();
    assert_eq!(args[explicit + 1], args[explicit + 3]);
    assert!(
        args[explicit + 1].ends_with("libraries/net/example/extra/2.0/extra-2.0.jar"),
        "{}",
        args[explicit + 1]
    );
}

#[tokio::test]
async fn unknown_variable_is_a_typed_error() {
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec!["{NOT_DEFINED}"],
            json!({}),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let error = run_with(
        input(archive, &installer_path, &staging),
        TestRunner::default(),
    )
    .await
    .unwrap_err();
    match error {
        ProcessorError::Variable {
            processor, message, ..
        } => {
            assert_eq!(processor, 0);
            assert!(message.contains("undefined data key"), "{message}");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn interpolates_every_builtin_variable() {
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec![
                "--side",
                "{SIDE}",
                "--mc",
                "{MINECRAFT_JAR}",
                "--ver",
                "{MINECRAFT_VERSION}",
                "--root",
                "{ROOT}",
                "--installer",
                "{INSTALLER}",
                "--libs",
                "{LIBRARY_DIR}",
            ],
            json!({}),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    run_with(input(archive, &installer_path, &staging), runner.clone())
        .await
        .unwrap();

    let args = runner.requests()[0]
        .args
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let value = |flag: &str| {
        let position = args.iter().position(|item| item == flag).unwrap();
        args[position + 1].clone()
    };
    assert_eq!(value("--side"), "client");
    assert_eq!(value("--mc"), "/game/minecraft.jar");
    assert_eq!(value("--ver"), "1.20.1");
    assert_eq!(
        value("--root"),
        staging.path().to_string_lossy().to_string()
    );
    assert_eq!(
        value("--installer"),
        installer_path.to_string_lossy().to_string()
    );
    assert!(
        value("--libs").ends_with("libraries"),
        "{}",
        value("--libs")
    );
}

#[tokio::test]
async fn non_zero_exit_names_the_processor() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let mut failed = success();
    failed.exit_code = Some(7);
    failed.stderr = ProcessText {
        text: "boom".to_owned(),
        truncated: false,
    };
    let error = run_with(
        input(archive, &installer_path, &staging),
        TestRunner::with_outcomes(vec![failed]),
    )
    .await
    .unwrap_err();
    match error {
        ProcessorError::ExitFailure {
            processor, stderr, ..
        } => {
            assert_eq!(processor, 0);
            assert!(stderr.contains("boom"));
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn embedded_library_digest_mismatch_is_rejected() {
    let zero_sha1 = "0000000000000000000000000000000000000000";
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![library_entry(PROC_COORD, "", zero_sha1, 1)],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let error = run_with(
        input(archive, &installer_path, &staging),
        TestRunner::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::LibraryHashMismatch { processor: 0, .. }
    ));
}

#[tokio::test]
async fn disabled_policy_denies_before_any_process() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    let mut request = input(archive, &installer_path, &staging);
    request.policy = ProcessorPolicy::disabled();
    let error = run_with(request, runner.clone()).await.unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::Denied(ProcessorDenied::PolicyDisabled)
    ));
    assert!(runner.requests().is_empty());
}

#[tokio::test]
async fn explicit_allowlist_permits_the_manifest_main_class() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let mut request = input(archive, &installer_path, &staging);
    request.policy = ProcessorPolicy::consent()
        .without_derivation()
        .allow_main_class(MAIN_CLASS);
    let report = run_with(request, TestRunner::default()).await.unwrap();
    assert_eq!(report.executed, 1);
}

#[tokio::test]
async fn disallowed_main_class_is_denied() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    let mut request = input(archive, &installer_path, &staging);
    request.policy = ProcessorPolicy::consent()
        .without_derivation()
        .allow_main_class("com.example.Other");
    let error = run_with(request, runner.clone()).await.unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::Denied(ProcessorDenied::MainClassNotAllowed { processor: 0, .. })
    ));
    assert!(runner.requests().is_empty());
}

#[tokio::test]
async fn side_specific_processors_are_filtered() {
    let server_jar = "net/example/server/1.0/server-1.0.jar";
    let both_jar = "net/example/both/1.0/both-1.0.jar";
    let profile = profile_json(
        vec![
            processor(
                "net.example:server:1.0",
                vec![],
                vec![],
                json!({}),
                vec!["server"],
            ),
            processor("net.example:both:1.0", vec![], vec![], json!({}), vec![]),
        ],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![
            (
                format!("maven/{server_jar}"),
                jar_with_manifest("com.example.Server"),
            ),
            (
                format!("maven/{both_jar}"),
                jar_with_manifest("com.example.Both"),
            ),
        ],
    );
    let _keep = installer_temp;

    let client_staging = tempfile::tempdir().unwrap();
    let client = run_with(
        input(archive.clone(), &installer_path, &client_staging),
        TestRunner::default(),
    )
    .await
    .unwrap();
    assert_eq!(client.steps.len(), 1);
    assert_eq!(client.steps[0].index, 1);

    let server_staging = tempfile::tempdir().unwrap();
    let mut server_request = input(archive, &installer_path, &server_staging);
    server_request.side = ProcessorSide::Server;
    let server = run_with(server_request, TestRunner::default())
        .await
        .unwrap();
    assert_eq!(
        server
            .steps
            .iter()
            .map(|step| step.index)
            .collect::<Vec<_>>(),
        vec![0, 1]
    );
}

#[tokio::test]
async fn output_verification_success_missing_and_mismatch() {
    let good = b"good";
    let sha1 = sha1_hex(good);
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec![],
            output_map("{ROOT}/out/result.bin", &sha1),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;

    let success_staging = tempfile::tempdir().unwrap();
    let runner =
        TestRunner::default().writing(success_staging.path().join("out/result.bin"), good.to_vec());
    let report = run_with(
        input(archive.clone(), &installer_path, &success_staging),
        runner,
    )
    .await
    .unwrap();
    assert_eq!(report.outputs.len(), 1);
    assert_eq!(report.outputs[0].sha1, sha1);

    let missing_staging = tempfile::tempdir().unwrap();
    let error = run_with(
        input(archive.clone(), &installer_path, &missing_staging),
        TestRunner::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::OutputMissing { processor: 0, .. }
    ));

    let bad_staging = tempfile::tempdir().unwrap();
    let runner =
        TestRunner::default().writing(bad_staging.path().join("out/result.bin"), b"bad".to_vec());
    let error = run_with(input(archive, &installer_path, &bad_staging), runner)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::OutputHashMismatch { processor: 0, .. }
    ));
}

#[tokio::test]
async fn output_path_outside_staging_is_rejected() {
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec![],
            output_map("{ROOT}/../escape.bin", &sha1_hex(b"x")),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    let error = run_with(input(archive, &installer_path, &staging), runner.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::PathEscape { processor: 0, .. }
    ));
    assert!(runner.requests().is_empty());
}

#[tokio::test]
async fn timeout_and_cancel_are_typed_errors() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;

    let timeout_staging = tempfile::tempdir().unwrap();
    let mut timed_out = success();
    timed_out.timed_out = true;
    let error = run_with(
        input(archive.clone(), &installer_path, &timeout_staging),
        TestRunner::with_outcomes(vec![timed_out]),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::Timeout { processor: 0, .. }
    ));

    let cancel_staging = tempfile::tempdir().unwrap();
    let mut cancelled = success();
    cancelled.cancelled = true;
    let error = run_with(
        input(archive.clone(), &installer_path, &cancel_staging),
        TestRunner::with_outcomes(vec![cancelled]),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::Cancelled { processor: Some(0) }
    ));

    let token = CancelToken::new();
    token.cancel();
    let pre_cancel_staging = tempfile::tempdir().unwrap();
    let error = engine(TestRunner::default())
        .run(input(archive, &installer_path, &pre_cancel_staging), token)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ProcessorError::Cancelled { processor: Some(0) }
    ));
}

#[tokio::test]
async fn embedded_maven_library_is_extracted() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let report = run_with(
        input(archive, &installer_path, &staging),
        TestRunner::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.steps[0].main_class, MAIN_CLASS);
    assert!(staging.path().join("libraries").join(PROC_JAR).is_file());
}

#[tokio::test]
async fn command_is_an_os_string_argument_list() {
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec!["--task", "EXTRACT_FILES"],
            json!({}),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let runner = TestRunner::default();
    run_with(input(archive, &installer_path, &staging), runner.clone())
        .await
        .unwrap();

    let request = &runner.requests()[0];
    assert!(request.program.ends_with("java"));
    let args: Vec<&OsString> = request.args.iter().collect();
    assert!(args.iter().any(|value| value.as_os_str() == "-cp"));
    assert!(args.iter().any(|value| value.as_os_str() == MAIN_CLASS));
    assert!(args.iter().any(|value| value.as_os_str() == "--task"));
    assert!(
        args.iter()
            .any(|value| value.as_os_str() == "EXTRACT_FILES")
    );
    assert!(
        !args
            .iter()
            .any(|value| value.to_string_lossy().contains("java -cp"))
    );
}

#[tokio::test]
async fn a_second_run_skips_verified_outputs() {
    let good = b"good";
    let sha1 = sha1_hex(good);
    let profile = profile_json(
        vec![processor(
            PROC_COORD,
            vec![],
            vec![],
            output_map("{ROOT}/out/result.bin", &sha1),
            vec![],
        )],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let first = input(archive, &installer_path, &staging);
    let second = first.clone();

    let runner =
        TestRunner::default().writing(staging.path().join("out/result.bin"), good.to_vec());
    let report = run_with(first, runner).await.unwrap();
    assert_eq!(report.executed, 1);

    let runner = TestRunner::default();
    let report = run_with(second, runner.clone()).await.unwrap();
    assert_eq!(report.executed, 0);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.steps[0].status, ProcessorStepStatus::Skipped);
    assert!(runner.requests().is_empty());
}

#[tokio::test]
async fn journal_skips_outputless_neoforge_style_processor() {
    let profile = profile_json(
        vec![processor(PROC_COORD, vec![], vec![], json!({}), vec![])],
        json!({}),
        vec![],
    );
    let (installer_temp, archive, installer_path) = build_installer(
        &profile,
        vec![(format!("maven/{PROC_JAR}"), jar_with_manifest(MAIN_CLASS))],
    );
    let _keep = installer_temp;
    let staging = tempfile::tempdir().unwrap();
    let first = input(archive, &installer_path, &staging);
    let second = first.clone();

    let report = run_with(first, TestRunner::default()).await.unwrap();
    assert_eq!(report.executed, 1);
    let report = run_with(second, TestRunner::with_outcomes(vec![]))
        .await
        .unwrap();
    assert_eq!(report.skipped, 1);
}

#[tokio::test]
async fn system_runner_kills_a_long_process_on_timeout() {
    let working_dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let (program, args) = {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from("C:\\Windows"));
        // the runner clears the environment, so PATH cannot resolve ping
        let ping = PathBuf::from(root).join("System32").join("ping.exe");
        (
            ping,
            vec![
                OsString::from("-n"),
                OsString::from("30"),
                OsString::from("127.0.0.1"),
            ],
        )
    };
    #[cfg(unix)]
    let (program, args) = (
        PathBuf::from("/bin/sh"),
        vec![OsString::from("-c"), OsString::from("sleep 30")],
    );
    let request = ProcessRequest {
        processor: 0,
        program,
        args,
        working_dir: working_dir.path().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_millis(300),
        max_output_bytes: 4096,
        cancel: CancelToken::new(),
    };
    let started = std::time::Instant::now();
    let outcome = SystemProcessRunner.run(request).await.unwrap();
    assert!(outcome.timed_out);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "timeout kill hung for {:?}",
        started.elapsed()
    );
}

#[tokio::test]
#[ignore = "requires a real java executable on PATH"]
async fn real_java_version_runs_through_the_system_runner() {
    let working_dir = tempfile::tempdir().unwrap();
    let request = ProcessRequest {
        processor: 0,
        program: PathBuf::from("java"),
        args: vec![OsString::from("-version")],
        working_dir: working_dir.path().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(30),
        max_output_bytes: 64 * 1024,
        cancel: CancelToken::new(),
    };
    let outcome = SystemProcessRunner.run(request).await.unwrap();
    assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.stderr);
    assert!(!outcome.stderr.text.is_empty() || !outcome.stdout.text.is_empty());
}

#[test]
fn redacts_obvious_secrets() {
    let text = "Authorization: Bearer abc123\napi_key=deadbeef\nplain=value\n";
    let redacted = process::redact_text(text);
    assert!(!redacted.contains("abc123"));
    assert!(!redacted.contains("deadbeef"));
    assert!(redacted.contains("plain=value"));
}
