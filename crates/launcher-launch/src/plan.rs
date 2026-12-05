//! The immutable launch plan and its builder.
//!
//! A plan is assembled from five already-resolved inputs: the instance
//! manifest, the merged version profile, the resolved dependency set, the
//! selected Java runtime and the mutable instance settings. Planning is where
//! every "does this instance actually work?" check happens, so the process
//! manager can assume it receives a runnable description.
//!
//! Planning touches the filesystem: it verifies the client jar, libraries,
//! assets index and game directory, and it extracts native jars into a fresh
//! per-launch directory. In async code call [`LaunchPlanBuilder::build_async`]
//! so the ZIP work runs on the blocking pool.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use launcher_core::{
    InstanceId, InstanceManifest, InstancePaths, InstanceSettings, InstanceState, MemorySpec,
};
use launcher_metadata::mojang::rules::feature_flags;
use launcher_resolver::{MergedVersion, ResolveContext, ResolvedDependencies};
use launcher_runtime::JavaRuntime;
use launcher_storage::{NativeLimits, VersionLocation, asset_index_path, version_path};
use launcher_utils::{now_unix, safe_join};

use crate::args::{
    self, ArgumentContext, DEFAULT_LAUNCHER_NAME, DEFAULT_LAUNCHER_VERSION, GcProfile, JvmOptions,
    LoggingConfig,
};
use crate::auth::{AuthRedactionMap, LaunchAuth};
use crate::classpath::{Classpath, ClasspathOs};
use crate::error::LaunchError;
use crate::natives::{self, LAUNCH_NATIVE_LABEL, NativeGuard};

/// Default depth of the per-process output ring buffer.
pub const DEFAULT_OUTPUT_LINES: usize = 2_000;

/// Filesystem inputs the builder needs from storage.
#[derive(Debug, Clone)]
pub struct LaunchPaths {
    /// Root that holds `instances/<id>/`.
    pub instance_root: PathBuf,
    /// Root that holds the Maven library tree.
    pub libraries_root: PathBuf,
    /// Assets root (`indexes/`, `objects/`).
    pub assets_root: PathBuf,
    /// Root for per-launch native directories.
    pub natives_root: PathBuf,
    /// Directory that receives the launch log.
    pub log_dir: PathBuf,
    /// Client jar of the profile being launched.
    pub client_jar: PathBuf,
    /// Downloaded `logging.client.file`, when the installer stored it.
    pub logging_config: Option<PathBuf>,
}

/// Optional knobs that are not part of the manifest.
#[derive(Debug, Clone)]
pub struct LaunchOverrides {
    /// `-Dminecraft.launcher.brand`.
    pub launcher_name: String,
    /// `-Dminecraft.launcher.version`.
    pub launcher_version: String,
    /// `--version` value; defaults to the merged profile id.
    pub version_name: Option<String>,
    /// GC profile appended to the JVM arguments.
    pub gc: GcProfile,
    /// Raw user JVM arguments, one argv entry each.
    pub user_jvm_args: Vec<String>,
    /// Window size; defaults to the instance window settings.
    pub resolution: Option<(u32, u32)>,
    /// Rule context; defaults to the host OS/arch.
    pub rules: Option<ResolveContext>,
    /// Native extraction limits.
    pub native_limits: NativeLimits,
    /// Extra `${...}` values a loader or the user supplied.
    pub custom_placeholders: BTreeMap<String, String>,
}

impl Default for LaunchOverrides {
    fn default() -> Self {
        Self {
            launcher_name: DEFAULT_LAUNCHER_NAME.to_owned(),
            launcher_version: DEFAULT_LAUNCHER_VERSION.to_owned(),
            version_name: None,
            gc: GcProfile::Default,
            user_jvm_args: Vec::new(),
            resolution: None,
            rules: None,
            native_limits: NativeLimits::default(),
            custom_placeholders: BTreeMap::new(),
        }
    }
}

/// Everything one launch needs, already validated.
#[derive(Clone)]
pub struct LaunchPlan {
    /// Owning instance.
    pub instance: InstanceId,
    /// `--version` / `${version_name}`.
    pub version_name: String,
    /// Java main class.
    pub main_class: String,
    /// Absolute Java executable.
    pub java: PathBuf,
    /// Full argv after the executable: JVM args, main class, game args.
    pub args: Vec<OsString>,
    /// JVM arguments only.
    pub jvm_args: Vec<OsString>,
    /// Game arguments only.
    pub game_args: Vec<OsString>,
    /// Validated classpath.
    pub classpath: Classpath,
    /// Working directory (the instance game directory).
    pub cwd: PathBuf,
    /// Curated environment; the process manager clears the inherited one.
    pub env: BTreeMap<String, String>,
    /// Per-launch native directory.
    pub natives_dir: PathBuf,
    /// Guard that owns the native directory, when planning created one.
    pub natives: Option<NativeGuard>,
    /// Per-launch log file.
    pub log_file: PathBuf,
    /// Values to scrub from captured output and the log header.
    pub auth_redaction_map: AuthRedactionMap,
    /// Assets root passed to `--assetsDir`.
    pub assets_dir: PathBuf,
    /// Asset index id passed to `--assetIndex`, when the version has one.
    pub assets_index: Option<String>,
}

impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |value: &str| self.auth_redaction_map.redact(value);
        let args: Vec<String> = self
            .args
            .iter()
            .map(|argument| redact(&argument.to_string_lossy()))
            .collect();
        let jvm_args: Vec<String> = self
            .jvm_args
            .iter()
            .map(|argument| redact(&argument.to_string_lossy()))
            .collect();
        let game_args: Vec<String> = self
            .game_args
            .iter()
            .map(|argument| redact(&argument.to_string_lossy()))
            .collect();
        let env_keys: Vec<&String> = self.env.keys().collect();
        formatter
            .debug_struct("LaunchPlan")
            .field("instance", &self.instance)
            .field("version_name", &redact(&self.version_name))
            .field("main_class", &self.main_class)
            .field("java", &self.java)
            .field("args", &args)
            .field("jvm_args", &jvm_args)
            .field("game_args", &game_args)
            .field("classpath", &self.classpath)
            .field("cwd", &self.cwd)
            .field("env_keys", &env_keys)
            .field("natives_dir", &self.natives_dir)
            .field("log_file", &self.log_file)
            .field("auth_redaction_map", &self.auth_redaction_map)
            .field("assets_dir", &self.assets_dir)
            .field("assets_index", &self.assets_index)
            .finish_non_exhaustive()
    }
}

impl LaunchPlan {
    /// Re-check every invariant that must hold immediately before spawning.
    /// Files can disappear between planning and launching, so this is not
    /// redundant with the builder.
    pub fn validate(&self) -> Result<(), LaunchError> {
        require_absolute("plan.java", &self.java)?;
        if !self.java.is_file() {
            return Err(LaunchError::MissingFile {
                path: self.java.clone(),
            });
        }

        if self.args.is_empty() {
            return Err(LaunchError::invalid_field(
                "plan.args",
                "must contain at least the Java arguments",
            ));
        }
        for (index, argument) in self.args.iter().enumerate() {
            if argument.to_string_lossy().contains('\0') {
                return Err(LaunchError::invalid_field(
                    "plan.args",
                    format!("argument {index} contains a NUL byte"),
                ));
            }
        }

        require_absolute("plan.cwd", &self.cwd)?;
        if !self.cwd.is_dir() {
            return Err(LaunchError::MissingFile {
                path: self.cwd.clone(),
            });
        }

        require_absolute("plan.nativesDir", &self.natives_dir)?;
        if let Some(guard) = &self.natives
            && guard.path() != self.natives_dir
        {
            return Err(LaunchError::invalid_field(
                "plan.natives",
                "native guard points at a different directory",
            ));
        }
        if !self.natives_dir.is_dir() {
            return Err(LaunchError::MissingFile {
                path: self.natives_dir.clone(),
            });
        }

        require_absolute("plan.logFile", &self.log_file)?;

        require_absolute("plan.assetsDir", &self.assets_dir)?;
        if let Some(index) = &self.assets_index {
            let index_path = asset_index_path(&self.assets_dir, index)?;
            if !index_path.is_file() {
                return Err(LaunchError::MissingFile { path: index_path });
            }
        }

        self.classpath.validate_exists()?;

        for (key, value) in &self.env {
            validate_env_key(key)?;
            if value.contains('\0') {
                return Err(LaunchError::invalid_field(
                    "plan.env",
                    format!("value for `{key}` contains a NUL byte"),
                ));
            }
        }

        Ok(())
    }
}

/// Owned inputs for one planning run.
#[derive(Debug, Clone)]
pub struct LaunchPlanBuilder {
    manifest: InstanceManifest,
    version: MergedVersion,
    dependencies: ResolvedDependencies,
    runtime: JavaRuntime,
    settings: InstanceSettings,
    auth: LaunchAuth,
    paths: LaunchPaths,
    overrides: LaunchOverrides,
}

impl LaunchPlanBuilder {
    /// Build a planner from the already-resolved pieces.
    pub fn new(
        manifest: InstanceManifest,
        version: MergedVersion,
        dependencies: ResolvedDependencies,
        runtime: JavaRuntime,
        settings: InstanceSettings,
        auth: LaunchAuth,
        paths: LaunchPaths,
    ) -> Self {
        Self {
            manifest,
            version,
            dependencies,
            runtime,
            settings,
            auth,
            paths,
            overrides: LaunchOverrides::default(),
        }
    }

    /// Replace the optional knobs.
    #[must_use]
    pub fn with_overrides(mut self, overrides: LaunchOverrides) -> Self {
        self.overrides = overrides;
        self
    }

    /// Plan on the blocking pool.
    pub async fn build_async(self) -> Result<LaunchPlan, LaunchError> {
        tokio::task::spawn_blocking(move || self.build())
            .await
            .map_err(|error| LaunchError::Internal {
                reason: format!("launch planning task failed: {error}"),
            })?
    }

    /// Plan on the current thread. Does blocking filesystem and ZIP work.
    pub fn build(self) -> Result<LaunchPlan, LaunchError> {
        let Self {
            manifest,
            version,
            dependencies,
            runtime,
            settings,
            auth,
            paths,
            overrides,
        } = self;

        manifest
            .validate()
            .map_err(|error| LaunchError::invalid_field("instance.manifest", error.to_string()))?;

        if manifest.installation.status != InstanceState::Ready {
            return Err(LaunchError::NotReady {
                state: manifest.installation.status.as_str().to_owned(),
            });
        }

        let required_java = version
            .java_major()
            .max(u32::from(manifest.runtime.java_major));
        if runtime.major < required_java {
            return Err(LaunchError::RuntimeTooOld {
                required: required_java,
                found: runtime.major,
            });
        }
        if runtime.arch != host_arch() || runtime.os != host_os() {
            let arch = launcher_storage::normalize_arch(&runtime.arch).unwrap_or(&runtime.arch);
            let os = launcher_storage::normalize_os(&runtime.os).unwrap_or(&runtime.os);
            if arch != host_arch() || os != host_os() {
                return Err(LaunchError::invalid_field(
                    "runtime",
                    format!(
                        "runtime targets {}-{}, host is {}-{}",
                        runtime.os,
                        runtime.arch,
                        host_os(),
                        host_arch()
                    ),
                ));
            }
        }

        let java = match &settings.java_path {
            Some(path) => PathBuf::from(path),
            None => runtime.path.clone(),
        };
        require_absolute("runtime.path", &java)?;
        if !java.is_file() {
            return Err(LaunchError::MissingFile { path: java });
        }

        for (field, root) in [
            ("paths.instanceRoot", &paths.instance_root),
            ("paths.librariesRoot", &paths.libraries_root),
            ("paths.assetsRoot", &paths.assets_root),
            ("paths.nativesRoot", &paths.natives_root),
            ("paths.logDir", &paths.log_dir),
            ("paths.clientJar", &paths.client_jar),
        ] {
            require_absolute(field, root)?;
        }
        if let Some(logging) = &paths.logging_config {
            require_absolute("paths.loggingConfig", logging)?;
        }
        if !paths.client_jar.is_file() {
            return Err(LaunchError::MissingFile {
                path: paths.client_jar.clone(),
            });
        }
        if !paths.libraries_root.is_dir() {
            return Err(LaunchError::MissingFile {
                path: paths.libraries_root.clone(),
            });
        }
        if !paths.assets_root.is_dir() {
            return Err(LaunchError::MissingFile {
                path: paths.assets_root.clone(),
            });
        }

        let instance_paths = InstancePaths::for_instance(&paths.instance_root, &manifest.id)
            .map_err(|error| LaunchError::invalid_field("paths.instanceRoot", error.to_string()))?;
        let game_dir = instance_paths
            .game_dir_for(&manifest.paths.game_directory)
            .map_err(|error| {
                LaunchError::invalid_field("instance.paths.gameDirectory", error.to_string())
            })?;
        if !game_dir.is_dir() {
            return Err(LaunchError::MissingFile { path: game_dir });
        }

        std::fs::create_dir_all(&paths.log_dir)
            .map_err(|error| LaunchError::io(&paths.log_dir, error))?;

        let assets_index = version.asset_index_id().map(str::to_owned);
        if let Some(index) = &assets_index {
            let index_path = asset_index_path(&paths.assets_root, index)?;
            if !index_path.is_file() {
                return Err(LaunchError::MissingFile { path: index_path });
            }
        }

        let separator = ClasspathOs::current().separator();
        let classpath = Classpath::from_resolved(
            &paths.libraries_root,
            &dependencies,
            &paths.client_jar,
            separator,
        )?;

        let (native_guard, _report) = natives::prepare_from_resolved(
            &paths.natives_root,
            &manifest.id,
            LAUNCH_NATIVE_LABEL,
            &paths.libraries_root,
            &dependencies,
            overrides.native_limits,
        )?;

        let resolution = overrides
            .resolution
            .unwrap_or((settings.window.width, settings.window.height));
        let rules = overrides
            .rules
            .unwrap_or_else(ResolveContext::current)
            .with_feature(feature_flags::HAS_CUSTOM_RESOLUTION);

        let memory = settings.memory.unwrap_or(manifest.memory);
        memory
            .validate()
            .map_err(|error| LaunchError::invalid_field("memory", error.to_string()))?;

        let logging = match (&version.logging, &paths.logging_config) {
            (Some(logging), Some(path)) => {
                if !path.is_file() {
                    return Err(LaunchError::MissingFile { path: path.clone() });
                }
                Some(LoggingConfig {
                    argument: logging
                        .client
                        .as_ref()
                        .map(|client| client.argument.clone())
                        .unwrap_or_default(),
                    path: path.clone(),
                })
            }
            (Some(_), None) => {
                tracing::warn!(
                    instance = %manifest.id,
                    "version metadata has a logging config but no local file was supplied; launching without it"
                );
                None
            }
            (None, _) => None,
        };

        let version_name = overrides
            .version_name
            .clone()
            .unwrap_or_else(|| version.id.as_str().to_owned());

        let mut context = ArgumentContext::new(&auth);
        context.version_name = version_name.clone();
        context.version_type = version.version_type.as_str().to_owned();
        context.game_directory = game_dir.clone();
        context.assets_root = paths.assets_root.clone();
        context.assets_index_name = assets_index.clone().unwrap_or_default();
        context.natives_directory = native_guard.path().to_path_buf();
        context.launcher_name = overrides.launcher_name.clone();
        context.launcher_version = overrides.launcher_version.clone();
        context.classpath = classpath.joined().clone();
        context.classpath_separator = separator;
        context.library_directory = paths.libraries_root.clone();
        context.resolution = Some(resolution);
        context.custom = overrides.custom_placeholders.clone();

        // arguments must be expanded on the final context, which owns the
        // native path and the joined classpath
        let game_args = args::build_game_arguments(&version, &context, &rules)?;
        let mut jvm_options = JvmOptions::new(memory);
        jvm_options.gc = overrides.gc;
        jvm_options.user_args = overrides.user_jvm_args.clone();
        jvm_options.logging = logging;
        jvm_options.launcher_name = overrides.launcher_name;
        jvm_options.launcher_version = overrides.launcher_version;
        let jvm_args = args::build_jvm_arguments(&version, &context, &rules, &jvm_options)?;

        let mut all_args = Vec::with_capacity(jvm_args.len() + game_args.len() + 1);
        all_args.extend(jvm_args.iter().cloned());
        all_args.push(OsString::from(&version.main_class));
        all_args.extend(game_args.iter().cloned());

        let log_file = paths.log_dir.join(format!(
            "launch-{}-{}.log",
            now_unix(),
            uuid::Uuid::new_v4().simple()
        ));

        let plan = LaunchPlan {
            instance: manifest.id,
            version_name,
            main_class: version.main_class,
            java,
            args: all_args,
            jvm_args,
            game_args,
            classpath,
            cwd: game_dir,
            env: isolated_environment(&settings.env),
            natives_dir: native_guard.path().to_path_buf(),
            natives: Some(native_guard),
            log_file,
            auth_redaction_map: auth.redaction_map(),
            assets_dir: paths.assets_root,
            assets_index,
        };
        plan.validate()?;
        Ok(plan)
    }
}

/// Default client jar of a stored profile.
///
/// The install engine writes `<version directory>/<id>.jar`, so launch can
/// derive the same path without inventing a second convention.
pub fn default_client_jar(
    versions_root: impl AsRef<Path>,
    location: &VersionLocation,
) -> Result<PathBuf, LaunchError> {
    let directory = location.directory(versions_root)?;
    Ok(directory.join(format!("{}.jar", location.id())))
}

/// Default per-instance log directory next to the game data.
pub fn default_log_dir(game_dir: impl AsRef<Path>) -> PathBuf {
    game_dir.as_ref().join("logs")
}

/// Build the curated child environment.
///
/// The launcher's own environment may hold OAuth tokens or unrelated secrets,
/// and the game has no business inheriting them. Only the keys a JVM and a
/// windowing system need are copied; [`InstanceSettings::env`] is applied on
/// top and can override them.
pub fn isolated_environment(user: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let allowlist: &[&str] = if cfg!(windows) {
        &[
            "SystemRoot",
            "SystemDrive",
            "windir",
            "TEMP",
            "TMP",
            "PATH",
            "PATHEXT",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ]
    } else {
        &[
            "HOME",
            "PATH",
            "TMPDIR",
            "TMP",
            "TEMP",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "USER",
            "LOGNAME",
            "SHELL",
        ]
    };

    let mut env = BTreeMap::new();
    for key in allowlist {
        if let Ok(value) = std::env::var(key) {
            env.insert((*key).to_owned(), value);
        }
    }
    for (key, value) in user {
        env.insert(key.clone(), value.clone());
    }
    env
}

/// Java major version the instance and the profile together require.
pub fn required_java_major(manifest: &InstanceManifest, version: &MergedVersion) -> u32 {
    version
        .java_major()
        .max(u32::from(manifest.runtime.java_major))
}

/// Client jar path for the vanilla half of a derived profile.
pub fn vanilla_client_jar(
    versions_root: impl AsRef<Path>,
    version_id: &str,
) -> Result<PathBuf, LaunchError> {
    Ok(version_path(
        versions_root,
        launcher_storage::VersionKind::Vanilla,
        version_id,
    )?
    .join(format!("{version_id}.jar")))
}

fn require_absolute(field: &'static str, path: &Path) -> Result<(), LaunchError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(LaunchError::NotAbsolute {
            field,
            path: path.display().to_string(),
        });
    }
    Ok(())
}

fn validate_env_key(key: &str) -> Result<(), LaunchError> {
    if key.is_empty() || key.len() > 128 {
        return Err(LaunchError::invalid_field(
            "plan.env",
            "environment keys must be 1 to 128 bytes",
        ));
    }
    let mut chars = key.chars();
    let first = chars.next().unwrap_or('\0');
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(LaunchError::invalid_field(
            "plan.env",
            format!("environment key `{key}` must start with a letter or underscore"),
        ));
    }
    if !chars.all(|character| character.is_ascii_alphanumeric() || character == '_') {
        return Err(LaunchError::invalid_field(
            "plan.env",
            format!("environment key `{key}` contains an invalid character"),
        ));
    }
    Ok(())
}

fn host_os() -> String {
    launcher_runtime::host_os()
}

fn host_arch() -> String {
    launcher_runtime::host_arch()
}

/// Join a trusted root with a relative path from metadata.
///
/// Small helper kept here so planning code does not import `safe_join`
/// directly and can map the error into a launch validation failure.
pub fn join_library_path(
    root: impl AsRef<Path>,
    relative: impl AsRef<Path>,
) -> Result<PathBuf, LaunchError> {
    let relative = relative.as_ref().to_path_buf();
    safe_join(root, &relative).map_err(|error| LaunchError::InvalidClasspathEntry {
        path: format!("{} ({error})", relative.display()),
    })
}

/// Default heap limits used by tests and callers that have no manifest yet.
pub const fn default_memory() -> MemorySpec {
    MemorySpec::new(1024, 4096)
}

#[cfg(test)]
mod tests {
    use super::*;

    use launcher_core::{
        GameSpec, InstallationSpec, LoaderSpec, MemorySpec, RuntimeSpec, WindowSettings,
    };
    use launcher_metadata::{
        Argument, Arguments, AssetIndexRef, Downloads, VersionId, VersionType,
    };
    use launcher_resolver::{ConflictKind, ConflictReport, ResolvedDependencies};
    use launcher_storage::RuntimeSource;
    use secrecy::SecretString;

    fn uuid() -> uuid::Uuid {
        uuid::Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").expect("uuid")
    }

    fn auth() -> LaunchAuth {
        LaunchAuth::new(
            "Steve",
            uuid(),
            Some(SecretString::from("secret-token-value")),
            crate::auth::UserType::Msa,
            Some("1234567890".to_owned()),
        )
        .expect("auth")
    }

    fn manifest(status: InstanceState) -> InstanceManifest {
        let mut manifest = InstanceManifest::new(
            InstanceId::parse("survival").expect("id"),
            "Survival".to_owned(),
            GameSpec::release("1.21.1"),
            LoaderSpec::vanilla(),
            RuntimeSpec::managed(21),
            MemorySpec::new(1024, 4096),
        );
        manifest.installation = InstallationSpec {
            status,
            generation: 1,
        };
        manifest
    }

    fn version() -> MergedVersion {
        MergedVersion {
            id: VersionId::new("fabric-loader-0.16.9-1.21.1").expect("id"),
            version_type: VersionType::Release,
            main_class: "net.fabricmc.loader.impl.launch.knot.KnotClient".to_owned(),
            assets: Some("5".to_owned()),
            asset_index: Some(AssetIndexRef {
                id: "5".to_owned(),
                sha1: None,
                size: None,
                total_size: None,
                url: "https://example.invalid/5.json".to_owned(),
            }),
            downloads: Downloads::default(),
            java_version: None,
            logging: None,
            arguments: Some(Arguments {
                game: vec![
                    Argument::Plain("--username".to_owned()),
                    Argument::Plain("${auth_player_name}".to_owned()),
                    Argument::Plain("--assetIndex".to_owned()),
                    Argument::Plain("${assets_index_name}".to_owned()),
                ],
                jvm: vec![
                    Argument::Plain("-cp".to_owned()),
                    Argument::Plain("${classpath}".to_owned()),
                    Argument::Plain("-Djava.library.path=${natives_directory}".to_owned()),
                ],
                default_user_jvm: Vec::new(),
            }),
            minecraft_arguments: None,
            libraries: Vec::new(),
            jar: None,
            compliance_level: None,
            time: String::new(),
            release_time: String::new(),
        }
    }

    fn empty_dependencies() -> ResolvedDependencies {
        ResolvedDependencies {
            libraries: Vec::new(),
            natives: Vec::new(),
            assets: Vec::new(),
            client: None,
            installer_libraries: Vec::new(),
            conflicts: ConflictReport::new(),
        }
    }

    fn runtime(dir: &Path, major: u32) -> JavaRuntime {
        let home = dir.join(format!("jdk-{major}"));
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).expect("java bin");
        let java = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&java, b"fake").expect("java");
        JavaRuntime {
            path: java,
            home,
            major,
            full_version: format!("{major}.0.2"),
            vendor: "test".to_owned(),
            arch: launcher_runtime::host_arch(),
            os: launcher_runtime::host_os(),
            source: RuntimeSource::Managed,
            installed_at: 0,
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        paths: LaunchPaths,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let instance_root = root.join("instances");
        let game = instance_root.join("survival").join("game");
        std::fs::create_dir_all(game.join("logs")).expect("game");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("indexes")).expect("assets");
        std::fs::write(assets.join("indexes/5.json"), b"{}").expect("index");
        let libraries = root.join("libraries");
        std::fs::create_dir_all(&libraries).expect("libraries");
        let client_jar = root.join("versions/vanilla/1.21.1/1.21.1.jar");
        std::fs::create_dir_all(client_jar.parent().expect("parent")).expect("version dir");
        std::fs::write(&client_jar, b"jar").expect("client jar");
        let natives = root.join("natives");
        std::fs::create_dir_all(&natives).expect("natives");

        Fixture {
            _dir: dir,
            paths: LaunchPaths {
                instance_root,
                libraries_root: libraries,
                assets_root: assets,
                natives_root: natives,
                log_dir: game.join("logs"),
                client_jar,
                logging_config: None,
            },
        }
    }

    fn builder(fixture: &Fixture, status: InstanceState, major: u32) -> LaunchPlanBuilder {
        LaunchPlanBuilder::new(
            manifest(status),
            version(),
            empty_dependencies(),
            runtime(&fixture._dir.path().join("runtimes"), major),
            InstanceSettings {
                env: BTreeMap::from([("CLYRO_TEST".to_owned(), "1".to_owned())]),
                window: WindowSettings {
                    width: 1280,
                    height: 720,
                    fullscreen: false,
                },
                ..InstanceSettings::default()
            },
            auth(),
            fixture.paths.clone(),
        )
    }

    #[test]
    fn happy_path_builds_a_complete_plan() {
        let fixture = fixture();
        let plan = builder(&fixture, InstanceState::Ready, 21)
            .build()
            .expect("plan");

        assert_eq!(plan.instance.as_str(), "survival");
        assert_eq!(
            plan.main_class,
            "net.fabricmc.loader.impl.launch.knot.KnotClient"
        );
        assert!(plan.java.is_file());
        assert!(plan.cwd.is_dir());
        assert_eq!(plan.assets_index.as_deref(), Some("5"));
        assert_eq!(plan.env.get("CLYRO_TEST").map(String::as_str), Some("1"));
        assert_eq!(plan.classpath.entries().len(), 1);
        assert!(plan.classpath.entries()[0].ends_with("1.21.1.jar"));
        assert_eq!(plan.auth_redaction_map.len(), 1);
        assert_eq!(
            plan.auth_redaction_map.redact("token secret-token-value"),
            "token ***"
        );

        let args: Vec<String> = plan
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-cp".to_owned()));
        assert!(args.contains(&plan.classpath.joined_lossy()));
        assert!(args.contains(&plan.main_class));
        assert!(args.contains(&"--username".to_owned()));
        assert!(args.contains(&"Steve".to_owned()));
        assert!(args.contains(&"--assetIndex".to_owned()));
        assert!(args.contains(&"5".to_owned()));
        assert!(
            args.iter()
                .any(|arg| arg.starts_with("-Djava.library.path=")),
            "native path missing"
        );
        assert!(
            plan.natives_dir
                .starts_with(fixture.paths.natives_root.join("survival"))
        );
        assert!(plan.log_file.parent().expect("parent").is_dir());
        assert!(plan.natives.is_some());

        let natives_path = plan.natives_dir.clone();
        drop(plan);
        assert!(!natives_path.exists(), "plan drop should clean natives");
    }

    #[test]
    fn not_ready_instance_is_rejected() {
        let fixture = fixture();
        let error = builder(&fixture, InstanceState::Downloading, 21)
            .build()
            .expect_err("not ready");
        assert!(matches!(error, LaunchError::NotReady { .. }));
    }

    #[test]
    fn old_runtime_is_rejected() {
        let fixture = fixture();
        let error = builder(&fixture, InstanceState::Ready, 17)
            .build()
            .expect_err("old java");
        assert!(matches!(
            error,
            LaunchError::RuntimeTooOld {
                required: 21,
                found: 17
            }
        ));
    }

    #[test]
    fn missing_client_jar_and_asset_index_are_typed() {
        let first = fixture();
        std::fs::remove_file(&first.paths.client_jar).expect("remove client");
        let error = builder(&first, InstanceState::Ready, 21)
            .build()
            .expect_err("client");
        assert!(matches!(error, LaunchError::MissingFile { .. }));

        let second = fixture();
        std::fs::remove_file(second.paths.assets_root.join("indexes/5.json"))
            .expect("remove index");
        let error = builder(&second, InstanceState::Ready, 21)
            .build()
            .expect_err("index");
        assert!(matches!(error, LaunchError::MissingFile { .. }));
    }

    #[test]
    fn missing_game_directory_is_typed() {
        let fixture = fixture();
        std::fs::remove_dir_all(fixture.paths.instance_root.join("survival/game")).expect("remove");
        let error = builder(&fixture, InstanceState::Ready, 21)
            .build()
            .expect_err("game dir");
        assert!(matches!(error, LaunchError::MissingFile { .. }));
    }

    #[test]
    fn blocking_resolver_conflict_blocks_the_plan() {
        let fixture = fixture();
        let mut dependencies = empty_dependencies();
        dependencies.conflicts.add(ConflictKind::MissingArtifact {
            coordinate: None,
            reason: "client jar has no url".to_owned(),
        });
        let error = LaunchPlanBuilder::new(
            manifest(InstanceState::Ready),
            version(),
            dependencies,
            runtime(&fixture._dir.path().join("runtimes"), 21),
            InstanceSettings::default(),
            auth(),
            fixture.paths.clone(),
        )
        .build()
        .expect_err("blocked");
        assert!(matches!(error, LaunchError::BlockingConflict { count: 1 }));
    }

    #[test]
    fn runtime_arch_mismatch_is_rejected() {
        let fixture = fixture();
        let mut runtime = runtime(&fixture._dir.path().join("runtimes"), 21);
        runtime.arch = "plan9".to_owned();
        let error = LaunchPlanBuilder::new(
            manifest(InstanceState::Ready),
            version(),
            empty_dependencies(),
            runtime,
            InstanceSettings::default(),
            auth(),
            fixture.paths.clone(),
        )
        .build()
        .expect_err("arch");
        assert!(matches!(error, LaunchError::InvalidField { .. }));
    }

    #[test]
    fn user_argument_with_newline_is_rejected() {
        let fixture = fixture();
        let error = builder(&fixture, InstanceState::Ready, 21)
            .with_overrides(LaunchOverrides {
                user_jvm_args: vec!["-Dx=1\n-Dy=2".to_owned()],
                ..LaunchOverrides::default()
            })
            .build()
            .expect_err("newline");
        assert!(matches!(error, LaunchError::InvalidUserArgument { .. }));
    }

    #[test]
    fn settings_java_path_overrides_the_selected_executable() {
        let fixture = fixture();
        let override_java = fixture._dir.path().join("custom-java.bin");
        std::fs::write(&override_java, b"java").expect("custom java");
        let settings = InstanceSettings {
            java_path: Some(override_java.to_string_lossy().into_owned()),
            ..InstanceSettings::default()
        };

        let plan = LaunchPlanBuilder::new(
            manifest(InstanceState::Ready),
            version(),
            empty_dependencies(),
            runtime(&fixture._dir.path().join("runtimes"), 21),
            settings,
            auth(),
            fixture.paths.clone(),
        )
        .build()
        .expect("plan");
        assert_eq!(plan.java, override_java);
    }

    #[test]
    fn plan_debug_redacts_the_access_token() {
        let fixture = fixture();
        let mut version = version();
        version
            .arguments
            .as_mut()
            .expect("args")
            .game
            .push(Argument::Plain("${auth_access_token}".to_owned()));
        let plan = LaunchPlanBuilder::new(
            manifest(InstanceState::Ready),
            version,
            empty_dependencies(),
            runtime(&fixture._dir.path().join("runtimes"), 21),
            InstanceSettings::default(),
            auth(),
            fixture.paths.clone(),
        )
        .build()
        .expect("plan");

        let debug = format!("{plan:?}");
        assert!(!debug.contains("secret-token-value"));
        assert!(debug.contains("***"));
    }

    #[test]
    fn unknown_placeholder_is_preserved_in_the_final_plan() {
        let fixture = fixture();
        let mut version = version();
        version
            .arguments
            .as_mut()
            .expect("args")
            .game
            .push(Argument::Plain("--future=${future_flag}".to_owned()));
        let plan = LaunchPlanBuilder::new(
            manifest(InstanceState::Ready),
            version,
            empty_dependencies(),
            runtime(&fixture._dir.path().join("runtimes"), 21),
            InstanceSettings::default(),
            auth(),
            fixture.paths.clone(),
        )
        .build()
        .expect("plan");
        let args: Vec<String> = plan
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--future=${future_flag}".to_owned()));
    }

    #[test]
    fn default_client_jar_matches_the_install_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let location = VersionLocation::vanilla("1.21.1").expect("location");
        let path = default_client_jar(dir.path(), &location).expect("path");
        assert!(path.ends_with("vanilla/1.21.1/1.21.1.jar"));
    }

    #[test]
    fn isolated_environment_keeps_only_the_allowlist_and_user_values() {
        let env = isolated_environment(&BTreeMap::from([(
            "CLYRO_TEST".to_owned(),
            "yes".to_owned(),
        )]));
        assert_eq!(env.get("CLYRO_TEST").map(String::as_str), Some("yes"));
        assert!(!env.contains_key("CLYRO_UNRELATED_SECRET"));
    }
}
