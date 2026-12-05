//! Structural argument expansion for modern and legacy version metadata.
//!
//! Mojang has two argument formats. Modern documents carry an
//! `arguments.game`/`arguments.jvm` tree where each entry is either a plain
//! string or a value gated by OS/feature rules. Pre-1.13 documents carry one
//! `minecraftArguments` string. Both are converted to a `Vec<OsString>`; no
//! step ever builds a command line string and no step runs a shell.
//!
//! Placeholders are resolved from [`ArgumentContext`]. Unknown `${...}` names
//! are preserved unchanged and reported once through `tracing`, which keeps a
//! future loader extension working while making a typo visible.
//!
//! Values are rendered as UTF-8 because both the metadata templates and the
//! Java argv are text; a path with unpaired surrogate code units is replaced
//! with the standard lossy form. Real launcher paths are Unicode on every host
//! we support.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use launcher_core::MemorySpec;
use launcher_metadata::Argument;
use launcher_resolver::{MergedVersion, ResolveContext};
use secrecy::{ExposeSecret, SecretString};

use crate::auth::LaunchAuth;
use crate::error::LaunchError;

/// Client id Mojang's own launcher sends in `--clientId`.
///
/// It is public and stable; it is not a secret and does not identify the player.
pub const DEFAULT_CLIENT_ID: &str = "00000000402b5328";

/// Brand written into `-Dminecraft.launcher.brand` when metadata omits it.
pub const DEFAULT_LAUNCHER_NAME: &str = "clyro-launcher";

/// Version written into `-Dminecraft.launcher.version` when metadata omits it.
pub const DEFAULT_LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Largest accepted user JVM argument, in bytes.
pub const MAX_USER_ARGUMENT_BYTES: usize = 8192;

/// Largest accepted argument line before a captured line is truncated.
pub const MAX_CAPTURED_LINE_CHARS: usize = 8192;

/// Persisted value used for `${user_properties}` on pre-1.7 versions.
const EMPTY_USER_PROPERTIES: &str = "{}";

/// Every value an argument template can reference.
///
/// The standard names always win over [`custom`]; a loader can add
/// `${tweakClass}` or another private placeholder without being able to
/// override `auth_access_token`.
///
/// [`custom`]: ArgumentContext::custom
#[derive(Clone)]
pub struct ArgumentContext {
    /// Player name.
    pub username: String,
    /// Profile UUID without dashes.
    pub uuid: String,
    /// Access token, when the identity has one.
    pub access_token: Option<SecretString>,
    /// `msa`, `legacy` or `offline`.
    pub user_type: String,
    /// Numeric Xbox user id, when known.
    pub xuid: Option<String>,
    /// Public launcher client id.
    pub client_id: String,
    /// Version id passed to `--version`.
    pub version_name: String,
    /// Channel (`release`, `snapshot`, ...).
    pub version_type: String,
    /// Absolute game directory.
    pub game_directory: PathBuf,
    /// Absolute assets root.
    pub assets_root: PathBuf,
    /// Asset index id.
    pub assets_index_name: String,
    /// Absolute per-launch native directory.
    pub natives_directory: PathBuf,
    /// Launcher brand.
    pub launcher_name: String,
    /// Launcher version.
    pub launcher_version: String,
    /// Joined classpath.
    pub classpath: OsString,
    /// `;` on Windows, `:` elsewhere.
    pub classpath_separator: char,
    /// Absolute libraries root.
    pub library_directory: PathBuf,
    /// Window size, when the launcher wants to override it.
    pub resolution: Option<(u32, u32)>,
    /// Extra placeholders supplied by a loader or the user.
    pub custom: BTreeMap<String, String>,
}

impl ArgumentContext {
    /// Start from an identity and fill the defaults every launcher supplies.
    pub fn new(auth: &LaunchAuth) -> Self {
        Self {
            username: auth.username().to_owned(),
            uuid: auth.uuid_hex(),
            access_token: auth.access_token().map(SecretString::from),
            user_type: auth.user_type().as_str().to_owned(),
            xuid: auth.xuid().map(str::to_owned),
            client_id: DEFAULT_CLIENT_ID.to_owned(),
            version_name: String::new(),
            version_type: String::new(),
            game_directory: PathBuf::new(),
            assets_root: PathBuf::new(),
            assets_index_name: String::new(),
            natives_directory: PathBuf::new(),
            launcher_name: DEFAULT_LAUNCHER_NAME.to_owned(),
            launcher_version: DEFAULT_LAUNCHER_VERSION.to_owned(),
            classpath: OsString::new(),
            classpath_separator: if cfg!(windows) { ';' } else { ':' },
            library_directory: PathBuf::new(),
            resolution: None,
            custom: BTreeMap::new(),
        }
    }

    /// Insert or replace a custom placeholder.
    ///
    /// Standard names are inserted after this map during expansion, so a custom
    /// key can never shadow an authentication or path placeholder.
    pub fn set_custom(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.custom.insert(name.into(), value.into());
    }

    /// Build the placeholder map used by [`Interpolator`].
    ///
    /// The map contains the access token in clear because argv itself needs
    /// it. Callers must not log this map; it is local to expansion.
    pub fn variables(&self) -> BTreeMap<String, String> {
        let mut variables = self.custom.clone();
        variables.insert("auth_player_name".to_owned(), self.username.clone());
        variables.insert("auth_uuid".to_owned(), self.uuid.clone());
        variables.insert("auth_session".to_owned(), self.auth_session());
        variables.insert(
            "auth_access_token".to_owned(),
            self.access_token
                .as_ref()
                .map(SecretString::expose_secret)
                .unwrap_or_default()
                .to_owned(),
        );
        variables.insert("clientid".to_owned(), self.client_id.clone());
        variables.insert("xuid".to_owned(), self.xuid.clone().unwrap_or_default());
        variables.insert("user_type".to_owned(), self.user_type.clone());
        variables.insert(
            "user_properties".to_owned(),
            EMPTY_USER_PROPERTIES.to_owned(),
        );
        variables.insert("version_name".to_owned(), self.version_name.clone());
        variables.insert("version_type".to_owned(), self.version_type.clone());
        variables.insert(
            "game_directory".to_owned(),
            self.game_directory.to_string_lossy().into_owned(),
        );
        variables.insert(
            "game_assets".to_owned(),
            self.game_directory
                .join("resources")
                .to_string_lossy()
                .into_owned(),
        );
        variables.insert(
            "assets_root".to_owned(),
            self.assets_root.to_string_lossy().into_owned(),
        );
        variables.insert(
            "assets_index_name".to_owned(),
            self.assets_index_name.clone(),
        );
        variables.insert(
            "natives_directory".to_owned(),
            self.natives_directory.to_string_lossy().into_owned(),
        );
        variables.insert("launcher_name".to_owned(), self.launcher_name.clone());
        variables.insert("launcher_version".to_owned(), self.launcher_version.clone());
        variables.insert(
            "classpath".to_owned(),
            self.classpath.to_string_lossy().into_owned(),
        );
        variables.insert(
            "classpath_separator".to_owned(),
            self.classpath_separator.to_string(),
        );
        variables.insert(
            "library_directory".to_owned(),
            self.library_directory.to_string_lossy().into_owned(),
        );
        let (width, height) = self.resolution.unwrap_or((0, 0));
        variables.insert("resolution_width".to_owned(), width.to_string());
        variables.insert("resolution_height".to_owned(), height.to_string());
        variables
    }

    /// Legacy `${auth_session}` value (`token:<token>:<uuid>`).
    fn auth_session(&self) -> String {
        match &self.access_token {
            Some(token) if !token.expose_secret().is_empty() => {
                format!("token:{}:{}", token.expose_secret(), self.uuid)
            }
            _ => String::new(),
        }
    }
}

impl fmt::Debug for ArgumentContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArgumentContext")
            .field("username", &self.username)
            .field("uuid", &self.uuid)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "**redacted**"),
            )
            .field("user_type", &self.user_type)
            .field("version_name", &self.version_name)
            .field("game_directory", &self.game_directory)
            .field("assets_index_name", &self.assets_index_name)
            .field("natives_directory", &self.natives_directory)
            .field("resolution", &self.resolution)
            .finish_non_exhaustive()
    }
}

/// `${...}` expansion with a record of names that were not known.
#[derive(Clone)]
pub struct Interpolator {
    variables: BTreeMap<String, String>,
    unknown: BTreeSet<String>,
}

impl fmt::Debug for Interpolator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&String> = self.variables.keys().collect();
        formatter
            .debug_struct("Interpolator")
            .field("variables", &names)
            .field("unknown", &self.unknown)
            .finish()
    }
}

impl Interpolator {
    /// Build an interpolator over a placeholder map.
    pub fn new(variables: BTreeMap<String, String>) -> Self {
        Self {
            variables,
            unknown: BTreeSet::new(),
        }
    }

    /// Expand every `${name}` occurrence in one template.
    pub fn expand(&mut self, template: &str) -> String {
        if !template.contains("${") {
            return template.to_owned();
        }

        let mut output = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(start) = rest.find("${") {
            output.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                // no closing brace: keep the literal text and stop looking
                output.push_str(&rest[start..]);
                return output;
            };
            let name = &after[..end];
            if name.is_empty() {
                output.push_str("${}");
            } else if let Some(value) = self.variables.get(name) {
                output.push_str(value);
            } else {
                self.unknown.insert(name.to_owned());
                output.push_str("${");
                output.push_str(name);
                output.push('}');
            }
            rest = &after[end + 1..];
        }
        output.push_str(rest);
        output
    }

    /// Names that were not in the map, sorted.
    pub fn unknown(&self) -> &BTreeSet<String> {
        &self.unknown
    }

    /// Emit one warning per unknown placeholder.
    pub fn warn_unknown(&self) {
        for name in &self.unknown {
            tracing::warn!(
                placeholder = %name,
                "unknown argument placeholder was preserved unchanged"
            );
        }
    }
}

/// GC profile requested by the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GcProfile {
    /// No extra flags; the JVM default applies.
    #[default]
    Default,
    /// G1 with the widely used Minecraft tuning.
    G1,
    /// ZGC.
    Zgc,
    /// Shenandoah.
    Shenandoah,
    /// Serial GC.
    Serial,
}

impl GcProfile {
    /// Flags appended after the metadata JVM arguments.
    pub const fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Default => &[],
            Self::G1 => &[
                "-XX:+UseG1GC",
                "-XX:+ParallelRefProcEnabled",
                "-XX:MaxGCPauseMillis=200",
                "-XX:+UnlockExperimentalVMOptions",
                "-XX:+DisableExplicitGC",
                "-XX:+AlwaysPreTouch",
                "-XX:G1NewSizePercent=30",
                "-XX:G1MaxNewSizePercent=40",
                "-XX:G1HeapRegionSize=8M",
                "-XX:G1ReservePercent=20",
                "-XX:G1HeapWastePercent=5",
                "-XX:G1MixedGCCountTarget=4",
                "-XX:InitiatingHeapOccupancyPercent=15",
                "-XX:G1MixedGCLiveThresholdPercent=90",
                "-XX:G1RSetUpdatingPauseTimePercent=5",
                "-XX:SurvivorRatio=32",
                "-XX:+PerfDisableSharedMem",
                "-XX:MaxTenuringThreshold=1",
            ],
            Self::Zgc => &["-XX:+UseZGC"],
            Self::Shenandoah => &["-XX:+UseShenandoahGC"],
            Self::Serial => &["-XX:+UseSerialGC"],
        }
    }
}

/// Log4j/Logback-style configuration argument from version metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingConfig {
    /// Template from `logging.client.argument`, usually
    /// `-Dlog4j.configurationFile=${path}`.
    pub argument: String,
    /// Local configuration file to substitute for `${path}`.
    pub path: PathBuf,
}

/// Extra JVM knobs the launcher owns.
#[derive(Debug, Clone)]
pub struct JvmOptions {
    /// Heap limits in MiB.
    pub memory: MemorySpec,
    /// GC profile.
    pub gc: GcProfile,
    /// Raw user arguments; each stays exactly one argv entry.
    pub user_args: Vec<String>,
    /// Optional logging configuration.
    pub logging: Option<LoggingConfig>,
    /// Launcher brand.
    pub launcher_name: String,
    /// Launcher version.
    pub launcher_version: String,
}

impl JvmOptions {
    /// Options with the instance memory and no user extras.
    pub fn new(memory: MemorySpec) -> Self {
        Self {
            memory,
            gc: GcProfile::Default,
            user_args: Vec::new(),
            logging: None,
            launcher_name: DEFAULT_LAUNCHER_NAME.to_owned(),
            launcher_version: DEFAULT_LAUNCHER_VERSION.to_owned(),
        }
    }
}

/// Expand `arguments.game` (or the legacy string) into game arguments.
pub fn build_game_arguments(
    version: &MergedVersion,
    context: &ArgumentContext,
    rules: &ResolveContext,
) -> Result<Vec<OsString>, LaunchError> {
    let mut interpolator = Interpolator::new(context.variables());
    let mut arguments = Vec::new();

    if let Some(tree) = &version.arguments {
        for argument in &tree.game {
            if !rules.allows(argument.rules()) {
                continue;
            }
            push_values(&mut arguments, &mut interpolator, argument);
        }
    } else if let Some(legacy) = &version.minecraft_arguments {
        for token in tokenize_legacy(legacy)? {
            arguments.push(OsString::from(interpolator.expand(&token)));
        }
    } else {
        return Err(LaunchError::invalid_field(
            "version.arguments",
            "version has neither modern nor legacy game arguments",
        ));
    }

    interpolator.warn_unknown();
    Ok(arguments)
}

/// Expand `arguments.jvm` plus memory, native path, logging, GC and user args.
///
/// The returned vector is ready to be placed after the Java executable and
/// before the main class.
pub fn build_jvm_arguments(
    version: &MergedVersion,
    context: &ArgumentContext,
    rules: &ResolveContext,
    options: &JvmOptions,
) -> Result<Vec<OsString>, LaunchError> {
    let mut interpolator = Interpolator::new(context.variables());
    let mut arguments = Vec::new();

    if let Some(tree) = &version.arguments {
        for argument in &tree.jvm {
            if !rules.allows(argument.rules()) {
                continue;
            }
            push_values(&mut arguments, &mut interpolator, argument);
        }
    }

    if let Some(logging) = &options.logging
        && !logging.argument.trim().is_empty()
    {
        let expanded = logging
            .argument
            .replace("${path}", &logging.path.to_string_lossy());
        if !expanded.trim().is_empty() {
            arguments.push(OsString::from(expanded));
        }
    }

    if !has_any_prefix(&arguments, ["-cp", "-classpath"]) {
        arguments.push(OsString::from("-cp"));
        arguments.push(context.classpath.clone());
    }

    if !has_any_prefix(&arguments, ["-Djava.library.path="]) {
        arguments.push(OsString::from(format!(
            "-Djava.library.path={}",
            context.natives_directory.to_string_lossy()
        )));
    }

    if !has_any_prefix(&arguments, ["-Dminecraft.launcher.brand="]) {
        arguments.push(OsString::from(format!(
            "-Dminecraft.launcher.brand={}",
            options.launcher_name
        )));
    }
    if !has_any_prefix(&arguments, ["-Dminecraft.launcher.version="]) {
        arguments.push(OsString::from(format!(
            "-Dminecraft.launcher.version={}",
            options.launcher_version
        )));
    }

    for flag in options.gc.flags() {
        arguments.push(OsString::from(*flag));
    }

    arguments.push(OsString::from(format!("-Xms{}M", options.memory.minimum)));
    arguments.push(OsString::from(format!("-Xmx{}M", options.memory.maximum)));

    for (index, raw) in options.user_args.iter().enumerate() {
        validate_user_argument(index, raw)?;
        let expanded = interpolator.expand(raw);
        if expanded
            .to_ascii_lowercase()
            .starts_with("-djava.library.path")
        {
            return Err(LaunchError::ForbiddenUserArgument { index });
        }
        arguments.push(OsString::from(expanded));
    }

    interpolator.warn_unknown();
    validate_library_paths(&arguments, &context.natives_directory)?;
    Ok(arguments)
}

/// Split a pre-1.13 `minecraftArguments` string.
///
/// Whitespace separates tokens; single and double quotes group a token and are
/// removed. Inside double quotes `\"` and `\\` are escapes. There is no
/// variable expansion and no shell interpretation at this layer - expansion
/// happens afterwards on the resulting tokens.
pub fn tokenize_legacy(input: &str) -> Result<Vec<String>, LaunchError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut position = 0usize;
    let mut chars = input.chars();

    while let Some(character) = chars.next() {
        position += 1;
        match quote {
            Some(active) => {
                if character == active {
                    quote = None;
                } else if character == '\\' && active == '"' {
                    if let Some(escaped) = chars.next() {
                        position += 1;
                        current.push(escaped);
                    } else {
                        current.push(character);
                    }
                } else {
                    current.push(character);
                }
                in_token = true;
            }
            None => {
                if character == '"' || character == '\'' {
                    quote = Some(character);
                    in_token = true;
                } else if character.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else {
                    current.push(character);
                    in_token = true;
                }
            }
        }
    }

    if quote.is_some() {
        return Err(LaunchError::UnbalancedQuote { position });
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Scrub every `-Djava.library.path=` value that does not point at `expected`.
pub fn validate_library_paths(arguments: &[OsString], expected: &Path) -> Result<(), LaunchError> {
    for argument in arguments {
        let text = argument.to_string_lossy();
        let Some(value) = text.strip_prefix("-Djava.library.path=") else {
            continue;
        };
        if Path::new(value) != expected {
            return Err(LaunchError::UnsafeLibraryPath {
                value: value.to_owned(),
            });
        }
    }
    Ok(())
}

fn push_values(output: &mut Vec<OsString>, interpolator: &mut Interpolator, argument: &Argument) {
    for value in argument.values() {
        output.push(OsString::from(interpolator.expand(value)));
    }
}

fn has_any_prefix(
    arguments: &[OsString],
    prefixes: impl IntoIterator<Item = &'static str>,
) -> bool {
    let prefixes: Vec<&str> = prefixes.into_iter().collect();
    arguments.iter().any(|argument| {
        let text = argument.to_string_lossy();
        prefixes.iter().any(|prefix| {
            if prefix.ends_with('=') || prefix.starts_with("-D") {
                text.starts_with(prefix)
            } else {
                text.as_ref() == *prefix
            }
        })
    })
}

fn validate_user_argument(index: usize, argument: &str) -> Result<(), LaunchError> {
    if argument.is_empty() {
        return Err(LaunchError::InvalidUserArgument {
            index,
            reason: "must not be empty".to_owned(),
        });
    }
    if argument.len() > MAX_USER_ARGUMENT_BYTES {
        return Err(LaunchError::InvalidUserArgument {
            index,
            reason: format!("longer than {MAX_USER_ARGUMENT_BYTES} bytes"),
        });
    }
    if argument
        .chars()
        .any(|character| character == '\0' || (character.is_control() && character != '\t'))
    {
        return Err(LaunchError::InvalidUserArgument {
            index,
            reason: "must not contain NUL, newline or other control characters".to_owned(),
        });
    }
    if argument
        .to_ascii_lowercase()
        .starts_with("-djava.library.path")
    {
        return Err(LaunchError::ForbiddenUserArgument { index });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::MemorySpec;
    use launcher_metadata::{Architecture, Os};
    use launcher_metadata::{
        ArgumentValue, Arguments, AssetIndexRef, Downloads, VersionId, VersionType,
    };
    use launcher_resolver::{MergedVersion, ResolveContext};

    fn version(arguments: Arguments, minecraft: Option<String>) -> MergedVersion {
        MergedVersion {
            id: VersionId::new("1.21.1").expect("id"),
            version_type: VersionType::Release,
            main_class: "net.minecraft.client.main.Main".to_owned(),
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
            arguments: minecraft.is_none().then_some(arguments),
            minecraft_arguments: minecraft,
            libraries: Vec::new(),
            jar: None,
            compliance_level: None,
            time: String::new(),
            release_time: String::new(),
        }
    }

    fn context() -> ArgumentContext {
        let auth = LaunchAuth::new(
            "Steve",
            uuid::Uuid::parse_str("069a79f4-44e9-4726-a5be-fca90e38aaf5").expect("uuid"),
            Some(SecretString::from("secret-token-value")),
            crate::auth::UserType::Msa,
            Some("1234567890".to_owned()),
        )
        .expect("auth");
        let mut context = ArgumentContext::new(&auth);
        context.version_name = "1.21.1".to_owned();
        context.version_type = "release".to_owned();
        context.game_directory = PathBuf::from(if cfg!(windows) {
            "C:\\instance\\game"
        } else {
            "/instance/game"
        });
        context.assets_root = PathBuf::from(if cfg!(windows) {
            "C:\\assets"
        } else {
            "/assets"
        });
        context.assets_index_name = "5".to_owned();
        context.natives_directory = PathBuf::from(if cfg!(windows) {
            "C:\\natives\\launch"
        } else {
            "/natives/launch"
        });
        context.classpath = OsString::from(if cfg!(windows) {
            "C:\\libs\\a.jar;C:\\libs\\b.jar"
        } else {
            "/libs/a.jar:/libs/b.jar"
        });
        context.library_directory = PathBuf::from(if cfg!(windows) { "C:\\libs" } else { "/libs" });
        context.resolution = Some((1280, 720));
        context
    }

    fn windows() -> ResolveContext {
        ResolveContext::new(Os::Windows, Architecture::X86_64)
    }

    #[test]
    fn modern_rules_filter_os_and_features() {
        let arguments = Arguments {
            game: vec![
                Argument::Plain("--username".to_owned()),
                Argument::Conditional {
                    rules: vec![launcher_metadata::Rule {
                        action: launcher_metadata::RuleAction::Allow,
                        os: Some(launcher_metadata::mojang::rules::OsRule {
                            name: Some("windows".to_owned()),
                            version: None,
                            arch: None,
                            version_range: None,
                        }),
                        features: None,
                    }],
                    value: ArgumentValue::Single("${auth_player_name}".to_owned()),
                },
                Argument::Conditional {
                    rules: vec![launcher_metadata::Rule {
                        action: launcher_metadata::RuleAction::Allow,
                        os: None,
                        features: Some(launcher_metadata::RuleFeatures {
                            is_demo_user: Some(true),
                            ..launcher_metadata::RuleFeatures::default()
                        }),
                    }],
                    value: ArgumentValue::Single("--demo".to_owned()),
                },
                Argument::Plain("--width".to_owned()),
                Argument::Plain("${resolution_width}".to_owned()),
            ],
            jvm: Vec::new(),
            default_user_jvm: Vec::new(),
        };
        let version = version(arguments, None);
        let game = build_game_arguments(&version, &context(), &windows()).expect("game args");
        let rendered: Vec<String> = game
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(rendered, ["--username", "Steve", "--width", "1280"]);
    }

    #[test]
    fn legacy_string_is_tokenized_without_a_shell() {
        let minecraft = Some(
            r#"--username ${auth_player_name} --gameDir "${game_directory}" --empty "" --quote "a \"b\" c""#
                .to_owned(),
        );
        let version = version(Arguments::default(), minecraft);
        let game = build_game_arguments(&version, &context(), &windows()).expect("game args");
        let rendered: Vec<String> = game
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();

        assert_eq!(rendered[0], "--username");
        assert_eq!(rendered[1], "Steve");
        assert_eq!(rendered[2], "--gameDir");
        assert_eq!(rendered[3], context().game_directory.to_string_lossy());
        assert_eq!(rendered[4], "--empty");
        assert_eq!(rendered[5], "");
        assert_eq!(rendered[6], "--quote");
        assert_eq!(rendered[7], "a \"b\" c");
        // a path with spaces is still one argument, not two
        assert_eq!(
            rendered
                .iter()
                .filter(|value| value.contains("instance"))
                .count(),
            1
        );
    }

    #[test]
    fn unclosed_legacy_quote_is_typed() {
        let error = tokenize_legacy("--gameDir \"C:\\instance").expect_err("unclosed");
        assert!(matches!(error, LaunchError::UnbalancedQuote { .. }));
        assert_eq!(
            error.category(),
            crate::error::LaunchErrorCategory::Arguments
        );
    }

    #[test]
    fn every_documented_placeholder_is_interpolated() {
        let context = context();
        let template = [
            "${auth_player_name}",
            "${auth_uuid}",
            "${auth_access_token}",
            "${clientid}",
            "${xuid}",
            "${user_type}",
            "${version_name}",
            "${version_type}",
            "${game_directory}",
            "${assets_root}",
            "${assets_index_name}",
            "${natives_directory}",
            "${launcher_name}",
            "${launcher_version}",
            "${classpath}",
            "${classpath_separator}",
            "${library_directory}",
            "${resolution_width}",
            "${resolution_height}",
            "${user_properties}",
            "${game_assets}",
        ]
        .join("|");
        let mut interpolator = Interpolator::new(context.variables());
        let expanded = interpolator.expand(&template);
        assert!(interpolator.unknown().is_empty());
        let parts: Vec<&str> = expanded.split('|').collect();
        assert_eq!(parts[0], "Steve");
        assert_eq!(parts[1], "069a79f444e94726a5befca90e38aaf5");
        assert_eq!(parts[2], "secret-token-value");
        assert_eq!(parts[3], DEFAULT_CLIENT_ID);
        assert_eq!(parts[4], "1234567890");
        assert_eq!(parts[5], "msa");
        assert_eq!(parts[6], "1.21.1");
        assert_eq!(parts[7], "release");
        assert_eq!(parts[11], context.natives_directory.to_string_lossy());
        assert_eq!(parts[12], DEFAULT_LAUNCHER_NAME);
        assert_eq!(parts[13], DEFAULT_LAUNCHER_VERSION);
        assert_eq!(parts[14], context.classpath.to_string_lossy().as_ref());
        assert_eq!(parts[15], if cfg!(windows) { ";" } else { ":" });
        assert_eq!(parts[17], "1280");
        assert_eq!(parts[18], "720");
        assert_eq!(parts[19], "{}");
        assert!(parts[20].ends_with("resources"));
    }

    #[test]
    fn unknown_placeholders_are_preserved_and_reported_once() {
        let mut interpolator = Interpolator::new(BTreeMap::new());
        let expanded = interpolator.expand("--x ${future_flag} ${future_flag}");
        assert_eq!(expanded, "--x ${future_flag} ${future_flag}");
        assert_eq!(interpolator.unknown().len(), 1);
        assert!(interpolator.unknown().contains("future_flag"));
    }

    #[test]
    fn custom_placeholders_do_not_shadow_standard_ones() {
        let mut context = context();
        context.set_custom("tweakClass", "net.minecraft.launchwrapper.Launch");
        context.set_custom("auth_player_name", "Mallory");
        let variables = context.variables();
        assert_eq!(
            variables.get("auth_player_name").map(String::as_str),
            Some("Steve")
        );
        assert_eq!(
            variables.get("tweakClass").map(String::as_str),
            Some("net.minecraft.launchwrapper.Launch")
        );
    }

    #[test]
    fn jvm_options_add_memory_library_path_logging_and_gc() {
        let context = context();
        let mut options = JvmOptions::new(MemorySpec::new(2048, 6144));
        options.gc = GcProfile::G1;
        options.logging = Some(LoggingConfig {
            argument: "-Dlog4j.configurationFile=${path}".to_owned(),
            path: PathBuf::from("/logs/client.xml"),
        });
        let version = version(Arguments::default(), Some(String::new()));
        let jvm = build_jvm_arguments(&version, &context, &windows(), &options).expect("jvm");
        let rendered: Vec<String> = jvm
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();

        assert!(rendered.iter().any(|arg| arg == "-cp"));
        let joined = context.classpath.to_string_lossy().into_owned();
        assert!(rendered.iter().any(|arg| arg == &joined));
        assert!(rendered.iter().any(|arg| arg
            == &format!(
                "-Djava.library.path={}",
                context.natives_directory.to_string_lossy()
            )));
        assert!(rendered.iter().any(|arg| arg == "-Xms2048M"));
        assert!(rendered.iter().any(|arg| arg == "-Xmx6144M"));
        assert!(
            rendered
                .iter()
                .any(|arg| arg == "-Dlog4j.configurationFile=/logs/client.xml")
        );
        assert!(rendered.iter().any(|arg| arg == "-XX:+UseG1GC"));
    }

    #[test]
    fn user_arguments_stay_whole_and_are_validated() {
        let context = context();
        let mut options = JvmOptions::new(MemorySpec::new(1024, 2048));
        options.user_args = vec![
            "-Dfoo=a b".to_owned(),
            "-Dpath=C:\\with spaces\\file.txt".to_owned(),
        ];
        let version = version(Arguments::default(), None);
        let jvm = build_jvm_arguments(&version, &context, &windows(), &options).expect("jvm");
        let rendered: Vec<String> = jvm
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(rendered.contains(&"-Dfoo=a b".to_owned()));
        assert!(rendered.contains(&"-Dpath=C:\\with spaces\\file.txt".to_owned()));

        options.user_args = vec!["-Dline=one\n-Dtwo".to_owned()];
        assert!(build_jvm_arguments(&version, &context, &windows(), &options).is_err());

        options.user_args = vec!["-Djava.library.path=C:\\other".to_owned()];
        let error = build_jvm_arguments(&version, &context, &windows(), &options)
            .expect_err("native path override");
        assert!(matches!(error, LaunchError::ForbiddenUserArgument { .. }));
    }

    #[test]
    fn metadata_library_path_must_match_the_launch_directory() {
        let context = context();
        let arguments = Arguments {
            game: Vec::new(),
            jvm: vec![Argument::Plain(
                "-Djava.library.path=C:\\elsewhere".to_owned(),
            )],
            default_user_jvm: Vec::new(),
        };
        let version = version(arguments, None);
        let options = JvmOptions::new(MemorySpec::new(1024, 2048));
        let error = build_jvm_arguments(&version, &context, &windows(), &options)
            .expect_err("wrong native path");
        assert!(matches!(error, LaunchError::UnsafeLibraryPath { .. }));
    }

    #[test]
    fn shell_metacharacters_are_not_interpreted() {
        let minecraft = Some("--motd $(rm -rf /) --x `echo hi` --y a;b|c".to_owned());
        let version = version(Arguments::default(), minecraft);
        let game = build_game_arguments(&version, &context(), &windows()).expect("game args");
        let rendered: Vec<String> = game
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert_eq!(rendered[1], "$(rm");
        assert_eq!(rendered[2], "-rf");
        assert_eq!(rendered[3], "/)");
        assert_eq!(rendered[4], "--x");
        assert_eq!(rendered[5], "`echo");
        assert_eq!(rendered[6], "hi`");
        assert_eq!(rendered[8], "a;b|c");
    }
}
