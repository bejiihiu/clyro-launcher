//! Real Forge/NeoForge processor execution.
//!
//! Forge installers are not "download a JSON" loaders: `install_profile.json`
//! carries an ordered list of Java programs that split jars, merge mappings and
//! patch binaries. This module runs those programs for real, under an explicit
//! [`ProcessorPolicy`].
//!
//! # Pipeline
//!
//! ```text
//! ProcessorInput
//!   ├── policy gate (default deny)
//!   ├── data collapse (client/server) + processor-local overrides
//!   ├── extract maven/** and referenced data files from the installer jar
//!   ├── resolve processor jar + classpath (embedded maven first, then downloads)
//!   ├── read Main-Class from the processor jar manifest
//!   ├── render args/outputs with known variables only
//!   ├── java -cp <cp> <main> <args...> in a staging cwd, no shell
//!   └── verify declared SHA-1 outputs + journal
//! ```
//!
//! # Security
//!
//! [ProcessorPolicy] is checked before anything is spawned. Even with consent,
//! the main class must be on the allowlist, the working directory must stay
//! under staging, the environment is an allowlist, runtime/memory are bounded,
//! and networking is blocked on a best-effort basis. Processor metadata is
//! hostile input: every rendered path goes through the shared path gate and
//! every declared digest is verified.
//!
//! # What this module does not do
//!
//! It does not wire itself into `InstallEngine`. The engine still returns
//! `Unsupported` for `InstallStep::RunProcessor`; a loader adapter that has the
//! installer bytes and staging root can call [`ProcessorEngine::run`] directly.
//! It also cannot fully sandbox a hostile JVM: that needs OS-level isolation.

mod command;
mod data;
mod error;
mod journal;
mod libraries;
mod policy;
mod process;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use launcher_download::DownloadManager;
use launcher_metadata::{
    DataValue, InstallProfile, InstallProfileLibrary, InstallerArchive, MavenArtifact,
    ProcessorSide, ProcessorSpec, ProcessorVariable, Template, TemplateContext,
};
use launcher_storage::CasStore;
use launcher_utils::hash_file;

use crate::events::CancelToken;

pub use error::{ProcessorDenied, ProcessorError};
pub use policy::{DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_RUNTIME, ProcessorPolicy};
pub use process::{
    ProcessOutcome, ProcessRequest, ProcessRunner, ProcessText, SystemProcessRunner,
};

use journal::{JournalEntry, JournalOutput, JournalStatus};

/// Official Maven roots used when an installer library has no per-artifact URL.
pub const DEFAULT_PROCESSOR_REPOSITORIES: [&str; 2] = [
    "https://maven.minecraftforge.net/",
    "https://maven.neoforged.net/releases/",
];

/// Everything the engine needs for one installer pass.
#[derive(Clone)]
pub struct ProcessorInput {
    /// Validated view over the installer's metadata and central directory.
    pub installer: InstallerArchive,
    /// Parsed `install_profile.json`. Must be the same document as `installer`'s.
    pub install_profile: InstallProfile,

    /// Installer jar on disk; used to extract `maven/**` and `data/**`.
    pub installer_path: PathBuf,
    /// Client or server.
    pub side: ProcessorSide,
    /// Root that owns every write. Must be absolute.
    pub staging_root: PathBuf,
    /// Optional per-run temp directory for the JVM and scratch writes.
    ///
    /// The install engine points this at a leased `processor-staging` cache
    /// directory. `None` falls back to `<staging>/.clyro/tmp`.
    pub scratch_root: Option<PathBuf>,
    /// Downloaded Minecraft client/server jar for `{MINECRAFT_JAR}`.
    pub minecraft_jar: PathBuf,
    /// Minecraft version for `{MINECRAFT_VERSION}`.
    pub minecraft_version: String,
    /// Java executable (not a home directory).
    pub java: PathBuf,

    /// Shared downloader for libraries that are not embedded.
    pub downloads: Option<Arc<DownloadManager>>,
    /// CAS used to ingest downloaded libraries.
    pub storage: Option<CasStore>,

    /// Maven roots tried after the installer's own library URL.
    pub repositories: Vec<String>,
    /// Extra library roots checked before downloading (the global libraries tree).
    pub library_roots: Vec<PathBuf>,
    /// Optional filter: only run these installer processor indices.
    pub only: Option<BTreeSet<usize>>,
    /// Cached collapsed data map; `None` rebuilds it from the profile.
    pub data_mappings: Option<BTreeMap<String, DataValue>>,
    /// Execution policy. Disabled by default.
    pub policy: ProcessorPolicy,
}

impl ProcessorInput {
    /// Build an input with the safe policy and official Maven fallbacks.
    pub fn new(
        installer: InstallerArchive,
        installer_path: impl Into<PathBuf>,
        side: ProcessorSide,
        staging_root: impl Into<PathBuf>,
        minecraft_jar: impl Into<PathBuf>,
        minecraft_version: impl Into<String>,
        java: impl Into<PathBuf>,
    ) -> Self {
        let install_profile = installer.install_profile().clone();
        Self {
            installer,
            install_profile,
            installer_path: installer_path.into(),
            side,
            staging_root: staging_root.into(),
            scratch_root: None,
            minecraft_jar: minecraft_jar.into(),
            minecraft_version: minecraft_version.into(),
            java: java.into(),
            downloads: None,
            storage: None,
            repositories: DEFAULT_PROCESSOR_REPOSITORIES
                .iter()
                .map(|url| (*url).to_owned())
                .collect(),
            library_roots: Vec::new(),
            only: None,
            data_mappings: None,
            policy: ProcessorPolicy::disabled(),
        }
    }

    /// Attach the shared download manager and CAS.
    #[must_use]
    pub fn with_downloads(mut self, downloads: Arc<DownloadManager>, storage: CasStore) -> Self {
        self.downloads = Some(downloads);
        self.storage = Some(storage);
        self
    }

    /// Attach only a download manager (no CAS).
    #[must_use]
    pub fn with_downloader(mut self, downloads: Arc<DownloadManager>) -> Self {
        self.downloads = Some(downloads);
        self
    }

    /// Use a dedicated temp directory for this run.
    #[must_use]
    pub fn with_scratch(mut self, scratch_root: impl Into<PathBuf>) -> Self {
        self.scratch_root = Some(scratch_root.into());
        self
    }

    /// Replace the execution policy.
    #[must_use]
    pub fn with_policy(mut self, policy: ProcessorPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Replace the Maven fallback roots.
    #[must_use]
    pub fn with_repositories(mut self, repositories: impl IntoIterator<Item = String>) -> Self {
        self.repositories = repositories.into_iter().collect();
        self
    }

    /// Check these roots for already-installed libraries before downloading.
    #[must_use]
    pub fn with_library_roots(mut self, roots: impl IntoIterator<Item = PathBuf>) -> Self {
        self.library_roots = roots.into_iter().collect();
        self
    }

    /// Restrict the run to these installer processor indices.
    #[must_use]
    pub fn with_indices(mut self, indices: impl IntoIterator<Item = usize>) -> Self {
        self.only = Some(indices.into_iter().collect());
        self
    }

    /// Reuse a previously collapsed data map.
    #[must_use]
    pub fn with_data_mappings(mut self, data: BTreeMap<String, DataValue>) -> Self {
        self.data_mappings = Some(data);
        self
    }
}

/// Outcome of one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessorStepStatus {
    /// Ran and its outputs verified.
    Completed,
    /// Outputs already existed and verified (or the journal says it finished).
    Skipped,
}

/// One verified output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessorReportOutput {
    /// Absolute output path under staging.
    pub path: PathBuf,
    /// SHA-1 that was verified.
    pub sha1: String,
}

/// One processor's report.
#[derive(Debug, Clone)]
pub struct ProcessorStep {
    /// Position in the installer's processor array.
    pub index: usize,
    /// Main class read from the jar manifest.
    pub main_class: String,
    /// Processor jar.
    pub jar: PathBuf,
    /// Completed or skipped.
    pub status: ProcessorStepStatus,
    /// Wall-clock duration.
    pub duration: Duration,
    /// Exit code, when the process ran.
    pub exit_code: Option<i32>,
    /// Bounded, redacted stdout.
    pub stdout: ProcessText,
    /// Bounded, redacted stderr.
    pub stderr: ProcessText,
    /// Verified outputs.
    pub outputs: Vec<ProcessorReportOutput>,
}

/// Whole run report.
#[derive(Debug, Clone, Default)]
pub struct ProcessorReport {
    /// Steps in installer order.
    pub steps: Vec<ProcessorStep>,
    /// Flat list of verified outputs.
    pub outputs: Vec<ProcessorReportOutput>,
    /// Steps that actually spawned a process.
    pub executed: usize,
    /// Steps skipped because their outputs were already valid.
    pub skipped: usize,
    /// Total duration.
    pub duration: Duration,
}

/// Runs installer processors with a pluggable process seam.
#[derive(Clone)]
pub struct ProcessorEngine {
    runner: Arc<dyn ProcessRunner>,
}

impl Default for ProcessorEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessorEngine {
    /// Production engine backed by `tokio::process`.
    pub fn new() -> Self {
        Self {
            runner: Arc::new(SystemProcessRunner),
        }
    }

    /// Engine with an injected runner (tests or a future sandbox).
    pub fn with_runner(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }

    /// The runner in use.
    pub fn runner(&self) -> &Arc<dyn ProcessRunner> {
        &self.runner
    }

    /// Run every processor that applies to `input.side`, in installer order.
    pub async fn run(
        &self,
        input: ProcessorInput,
        cancel: CancelToken,
    ) -> Result<ProcessorReport, ProcessorError> {
        let staging = input.staging_root.clone();
        let result = run_inner(self.runner.as_ref(), input, cancel).await;
        // scratch is always ours; leaving half-downloaded jars behind is not useful
        let _ = tokio::fs::remove_dir_all(staging.join(".clyro").join("tmp")).await;
        result
    }
}

async fn run_inner(
    runner: &dyn ProcessRunner,
    input: ProcessorInput,
    cancel: CancelToken,
) -> Result<ProcessorReport, ProcessorError> {
    let started = Instant::now();
    validate_input(&input)?;

    let staging = input.staging_root.clone();
    prepare_staging(&staging).await?;
    let scratch = input
        .scratch_root
        .clone()
        .unwrap_or_else(|| staging.join(".clyro").join("tmp"));
    tokio::fs::create_dir_all(&scratch)
        .await
        .map_err(|error| error::io_error(&scratch, error))?;

    if input.installer.install_profile() != &input.install_profile {
        return Err(ProcessorError::ProfileMismatch {
            message: "the supplied install profile is not the archive's install_profile.json"
                .to_owned(),
        });
    }

    let mut specs = input.install_profile.processor_specs(input.side)?;
    if let Some(only) = &input.only {
        specs.retain(|spec| only.contains(&spec.index));
    }
    if specs.is_empty() {
        return Ok(ProcessorReport {
            duration: started.elapsed(),
            ..ProcessorReport::default()
        });
    }
    if !input.policy.enabled {
        return Err(ProcessorDenied::PolicyDisabled.into());
    }

    let data = match &input.data_mappings {
        Some(cached) => cached.clone(),
        None => input.install_profile.data_for(input.side)?,
    };

    let profile_libraries = input
        .install_profile
        .libraries
        .iter()
        .filter_map(|library| {
            MavenArtifact::parse(&library.name)
                .ok()
                .map(|coordinate| (coordinate, library.clone()))
        })
        .collect::<Vec<(MavenArtifact, InstallProfileLibrary)>>();

    let library_dir = staging.join("libraries");
    let installer_data_dir = staging.join("installer");
    let base_context = TemplateContext {
        side: input.side,
        root: staging.to_string_lossy().into_owned(),
        installer: input.installer_path.to_string_lossy().into_owned(),
        minecraft_jar: input.minecraft_jar.to_string_lossy().into_owned(),
        minecraft_version: input.minecraft_version.clone(),
        library_dir: library_dir.to_string_lossy().into_owned(),
        installer_data_dir: installer_data_dir.to_string_lossy().into_owned(),
        data: data.clone(),
    };

    // layer processor-local data on top of the collapsed side map and collect
    // every file/library any processor can reference
    let mut data_maps = Vec::with_capacity(specs.len());
    let mut installer_paths = BTreeSet::new();
    collect_installer_paths(&data, &mut installer_paths);
    for spec in &specs {
        let mut effective = data.clone();
        for (key, raw) in &spec.data {
            let value = DataValue::parse(raw).map_err(|error| ProcessorError::Variable {
                processor: spec.index,
                variable: format!("data[{key}]"),
                message: error.to_string(),
            })?;
            effective.insert(key.clone(), value);
        }
        collect_installer_paths(&effective, &mut installer_paths);
        data_maps.push(effective);
    }

    let installer_path = input.installer_path.clone();
    let staging_for_extract = staging.clone();
    let paths_for_extract = installer_paths.clone();
    tokio::task::spawn_blocking(move || {
        data::extract_installer_payload(&installer_path, &staging_for_extract, &paths_for_extract)
    })
    .await
    .map_err(join_error)??;

    // acquire in processor order so the error names the first consumer
    let mut resolved_libraries: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (position, spec) in specs.iter().enumerate() {
        let mut needed = BTreeMap::new();
        collect_spec_libraries(spec, &data_maps[position], &mut needed);
        for (key, coordinate) in needed {
            if resolved_libraries.contains_key(&key) {
                continue;
            }
            let path = libraries::ensure_library(
                spec.index,
                &coordinate,
                &staging,
                &input.library_roots,
                &profile_libraries,
                &input.repositories,
                input.downloads.as_deref(),
                input.storage.as_ref(),
                &cancel,
            )
            .await?;
            resolved_libraries.insert(key, path);
        }
    }

    let mut main_classes = Vec::with_capacity(specs.len());
    for spec in &specs {
        let key = libraries::coordinate_key(&spec.jar);
        let jar = resolved_libraries.get(&key).cloned().ok_or_else(|| {
            ProcessorError::MissingLibrary {
                processor: spec.index,
                coordinate: key.clone(),
            }
        })?;
        let index = spec.index;
        let main_class = tokio::task::spawn_blocking(move || command::read_main_class(index, &jar))
            .await
            .map_err(join_error)??;
        main_classes.push(main_class);
    }

    let mut allowed = input.policy.allowed_main_classes.clone();
    if input.policy.derive_main_classes {
        allowed.extend(main_classes.iter().cloned());
    }

    let working_dir = resolve_working_dir(&staging, &input.policy)?;
    tokio::fs::create_dir_all(&working_dir)
        .await
        .map_err(|error| error::io_error(&working_dir, error))?;
    let environment = build_environment(&scratch, &input.policy)?;

    let journal_dir = staging.join(".clyro").join("processors");
    tokio::fs::create_dir_all(&journal_dir)
        .await
        .map_err(|error| error::io_error(&journal_dir, error))?;
    let journal_path = journal_dir.join("journal.json");
    let mut journal = journal::load(&journal_path);

    let mut report = ProcessorReport::default();

    for (position, spec) in specs.iter().enumerate() {
        let processor = spec.index;
        if cancel.is_cancelled() {
            return Err(ProcessorError::Cancelled {
                processor: Some(processor),
            });
        }

        let main_class = main_classes[position].clone();
        if !allowed.contains(&main_class) {
            return Err(ProcessorDenied::MainClassNotAllowed {
                processor,
                main_class,
            }
            .into());
        }

        let context = TemplateContext {
            data: data_maps[position].clone(),
            ..base_context.clone()
        };
        let outputs = render_outputs(spec, &context, &staging)?;
        let outputs_present = outputs_are_valid(&outputs).await?;
        let journal_finished = journal
            .entry(processor)
            .is_some_and(|entry| entry.status == JournalStatus::Completed);
        if outputs_present || (outputs.is_empty() && journal_finished) {
            report.skipped += 1;
            let step_outputs = report_outputs(&outputs);
            report.outputs.extend(step_outputs.iter().cloned());
            report.steps.push(ProcessorStep {
                index: processor,
                main_class: main_class.clone(),
                jar: library_path_for(&resolved_libraries, spec)?,
                status: ProcessorStepStatus::Skipped,
                duration: Duration::ZERO,
                exit_code: None,
                stdout: ProcessText::default(),
                stderr: ProcessText::default(),
                outputs: step_outputs,
            });
            journal.record(JournalEntry {
                index: processor,
                main_class,
                status: JournalStatus::Skipped,
                outputs: journal_outputs(&outputs),
                duration_ms: 0,
                exit_code: None,
            });
            journal::save(&journal_path, &journal).await?;
            continue;
        }

        let arguments = spec
            .args
            .iter()
            .map(|template| template.render(&context))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| ProcessorError::Variable {
                processor,
                variable: "args".to_owned(),
                message: error.to_string(),
            })?;

        let mut classpath = vec![library_path_for(&resolved_libraries, spec)?];
        for entry in &spec.classpath {
            let key = libraries::coordinate_key(entry);
            let path = resolved_libraries.get(&key).cloned().ok_or_else(|| {
                ProcessorError::MissingLibrary {
                    processor,
                    coordinate: key.clone(),
                }
            })?;
            classpath.push(path);
        }

        let built = command::build_command(
            processor,
            &input.java,
            &classpath,
            &main_class,
            &arguments,
            &input.policy,
        )?;
        let request = ProcessRequest {
            processor,
            program: built.program,
            args: built.args,
            working_dir: working_dir.clone(),
            env: environment.clone(),
            timeout: input.policy.max_runtime,
            max_output_bytes: input.policy.max_output_bytes,
            cancel: cancel.clone(),
        };

        tracing::info!(
            processor,
            main_class = %main_class,
            classpath_entries = classpath.len(),
            "running installer processor"
        );

        let outcome = runner.run(request).await?;
        if outcome.cancelled {
            return Err(ProcessorError::Cancelled {
                processor: Some(processor),
            });
        }
        if outcome.timed_out {
            return Err(ProcessorError::Timeout {
                processor,
                seconds: input.policy.max_runtime.as_secs(),
            });
        }
        if outcome.exit_code != Some(0) {
            return Err(ProcessorError::ExitFailure {
                processor,
                code: outcome.exit_code,
                stderr: tail(&outcome.stderr.text, 4096),
            });
        }

        verify_outputs(processor, &outputs).await?;
        let step_outputs = report_outputs(&outputs);
        report.outputs.extend(step_outputs.iter().cloned());
        report.executed += 1;
        report.steps.push(ProcessorStep {
            index: processor,
            main_class: main_class.clone(),
            jar: library_path_for(&resolved_libraries, spec)?,
            status: ProcessorStepStatus::Completed,
            duration: outcome.duration,
            exit_code: outcome.exit_code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            outputs: step_outputs,
        });

        journal.record(JournalEntry {
            index: processor,
            main_class,
            status: JournalStatus::Completed,
            outputs: journal_outputs(&outputs),
            duration_ms: u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
            exit_code: outcome.exit_code,
        });
        journal::save(&journal_path, &journal).await?;
    }

    report.duration = started.elapsed();
    Ok(report)
}

fn validate_input(input: &ProcessorInput) -> Result<(), ProcessorError> {
    if !input.staging_root.is_absolute() {
        return Err(ProcessorError::InvalidInput {
            message: "staging root must be absolute".to_owned(),
        });
    }
    if input.installer_path.as_os_str().is_empty() || !input.installer_path.is_file() {
        return Err(ProcessorError::InvalidInput {
            message: "installer jar is missing or not a file".to_owned(),
        });
    }
    if input.java.as_os_str().is_empty() {
        return Err(ProcessorError::InvalidInput {
            message: "java executable is empty".to_owned(),
        });
    }
    if input.minecraft_version.trim().is_empty() {
        return Err(ProcessorError::InvalidInput {
            message: "Minecraft version is empty".to_owned(),
        });
    }
    Ok(())
}

async fn prepare_staging(staging: &Path) -> Result<(), ProcessorError> {
    for directory in [
        staging.to_path_buf(),
        staging.join("libraries"),
        staging.join("installer"),
        staging.join(".clyro").join("tmp"),
        staging.join(".clyro").join("processors"),
    ] {
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| error::io_error(&directory, error))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct RenderedOutput {
    path: PathBuf,
    sha1: String,
}

fn render_outputs(
    spec: &ProcessorSpec,
    context: &TemplateContext,
    staging: &Path,
) -> Result<Vec<RenderedOutput>, ProcessorError> {
    let mut outputs = Vec::with_capacity(spec.outputs.len());
    for output in &spec.outputs {
        let raw_path = output
            .path
            .render(context)
            .map_err(|error| ProcessorError::Variable {
                processor: spec.index,
                variable: "output.path".to_owned(),
                message: error.to_string(),
            })?;
        let raw_sha1 = output
            .sha1
            .render(context)
            .map_err(|error| ProcessorError::Variable {
                processor: spec.index,
                variable: "output.sha1".to_owned(),
                message: error.to_string(),
            })?;
        let sha1 = raw_sha1.trim().to_ascii_lowercase();
        if sha1.len() != 40 || !sha1.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(ProcessorError::InvalidOutputDigest {
                processor: spec.index,
                digest: sha1,
            });
        }
        let path = ensure_within(staging, &raw_path, spec.index)?;
        outputs.push(RenderedOutput { path, sha1 });
    }
    Ok(outputs)
}

fn ensure_within(staging: &Path, raw: &str, processor: usize) -> Result<PathBuf, ProcessorError> {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        launcher_utils::safe_join(staging, candidate).map_err(|_| ProcessorError::PathEscape {
            processor,
            path: raw.to_owned(),
            root: staging.display().to_string(),
        })?
    };
    launcher_utils::canonicalize_within(staging, &joined).map_err(|_| ProcessorError::PathEscape {
        processor,
        path: raw.to_owned(),
        root: staging.display().to_string(),
    })
}

async fn outputs_are_valid(outputs: &[RenderedOutput]) -> Result<bool, ProcessorError> {
    if outputs.is_empty() {
        return Ok(false);
    }
    for output in outputs {
        if !output.path.is_file() {
            return Ok(false);
        }
        let actual = hash_sha1(&output.path).await?;
        if !actual.eq_ignore_ascii_case(&output.sha1) {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn verify_outputs(
    processor: usize,
    outputs: &[RenderedOutput],
) -> Result<(), ProcessorError> {
    for output in outputs {
        if !output.path.is_file() {
            return Err(ProcessorError::OutputMissing {
                processor,
                path: output.path.display().to_string(),
            });
        }
        let actual = hash_sha1(&output.path).await?;
        if !actual.eq_ignore_ascii_case(&output.sha1) {
            return Err(ProcessorError::OutputHashMismatch {
                processor,
                path: output.path.display().to_string(),
                expected: output.sha1.clone(),
                actual,
            });
        }
    }
    Ok(())
}

async fn hash_sha1(path: &Path) -> Result<String, ProcessorError> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || hash_file(launcher_utils::HashAlgorithm::Sha1, &owned))
        .await
        .map_err(join_error)?
        .map_err(Into::into)
}

fn report_outputs(outputs: &[RenderedOutput]) -> Vec<ProcessorReportOutput> {
    outputs
        .iter()
        .map(|output| ProcessorReportOutput {
            path: output.path.clone(),
            sha1: output.sha1.clone(),
        })
        .collect()
}

fn journal_outputs(outputs: &[RenderedOutput]) -> Vec<JournalOutput> {
    outputs
        .iter()
        .map(|output| JournalOutput {
            path: output.path.display().to_string(),
            sha1: output.sha1.clone(),
        })
        .collect()
}

fn library_path_for(
    resolved: &BTreeMap<String, PathBuf>,
    spec: &ProcessorSpec,
) -> Result<PathBuf, ProcessorError> {
    let key = libraries::coordinate_key(&spec.jar);
    resolved
        .get(&key)
        .cloned()
        .ok_or_else(|| ProcessorError::MissingLibrary {
            processor: spec.index,
            coordinate: key,
        })
}

fn collect_spec_libraries(
    spec: &ProcessorSpec,
    data: &BTreeMap<String, DataValue>,
    out: &mut BTreeMap<String, MavenArtifact>,
) {
    insert_library(out, &spec.jar);
    for entry in &spec.classpath {
        insert_library(out, entry);
    }
    for argument in &spec.args {
        collect_template_libraries(argument, data, out);
    }
    for output in &spec.outputs {
        collect_template_libraries(&output.path, data, out);
        collect_template_libraries(&output.sha1, data, out);
    }
}

fn collect_template_libraries(
    template: &Template,
    data: &BTreeMap<String, DataValue>,
    out: &mut BTreeMap<String, MavenArtifact>,
) {
    for variable in template.variables() {
        match variable {
            ProcessorVariable::Library(coordinate) => insert_library(out, coordinate),
            ProcessorVariable::Data(name) => {
                if let Some(DataValue::Library(coordinate)) = data.get(name) {
                    insert_library(out, coordinate);
                }
            }
            ProcessorVariable::Side
            | ProcessorVariable::MinecraftJar
            | ProcessorVariable::MinecraftVersion
            | ProcessorVariable::Root
            | ProcessorVariable::Installer
            | ProcessorVariable::LibraryDir => {}
        }
    }
}

fn collect_installer_paths(
    data: &BTreeMap<String, DataValue>,
    installer_paths: &mut BTreeSet<String>,
) {
    for value in data.values() {
        if let DataValue::InstallerPath(path) = value {
            installer_paths.insert(path.clone());
        }
    }
}

fn insert_library(out: &mut BTreeMap<String, MavenArtifact>, coordinate: &MavenArtifact) {
    out.entry(libraries::coordinate_key(coordinate))
        .or_insert_with(|| coordinate.clone());
}

fn resolve_working_dir(
    staging: &Path,
    policy: &ProcessorPolicy,
) -> Result<PathBuf, ProcessorError> {
    let candidate = policy
        .working_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("processor-work"));
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        launcher_utils::safe_join(staging, &candidate).map_err(|_| {
            ProcessorDenied::WorkingDirOutsideStaging {
                path: candidate.display().to_string(),
            }
        })?
    };
    launcher_utils::canonicalize_within(staging, &joined).map_err(|_| {
        ProcessorDenied::WorkingDirOutsideStaging {
            path: joined.display().to_string(),
        }
        .into()
    })
}

fn build_environment(
    scratch: &Path,
    policy: &ProcessorPolicy,
) -> Result<BTreeMap<OsString, OsString>, ProcessorError> {
    let temp = scratch.to_path_buf();
    let mut environment = BTreeMap::new();
    for key in &policy.env_allowlist {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(ProcessorDenied::EnvironmentKeyRejected { key: key.clone() }.into());
        }
        if let Some(value) = std::env::var_os(key) {
            environment.insert(OsString::from(key), value);
        }
    }
    for key in ["TMP", "TEMP", "TMPDIR"] {
        environment.insert(OsString::from(key), temp.as_os_str().to_owned());
    }
    Ok(environment)
}

fn tail(text: &str, max_chars: usize) -> String {
    let mut chars: Vec<char> = text.chars().rev().take(max_chars).collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn join_error(error: tokio::task::JoinError) -> ProcessorError {
    ProcessorError::Utility {
        message: error.to_string(),
    }
}
