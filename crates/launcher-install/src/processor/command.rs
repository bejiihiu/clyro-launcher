//! Building the JVM argument vector and reading the processor main class.
//!
//! Forge processors do not name their main class in `install_profile.json`. The
//! installer runner reads `Main-Class` from the first classpath jar's manifest,
//! and we do the same: the processor's `jar` coordinate is classpath entry zero.
//! Everything below produces separate `OsString` arguments; no shell is involved.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use zip::ZipArchive;

use super::error::ProcessorError;
use super::policy::ProcessorPolicy;

const MANIFEST_ENTRY: &str = "META-INF/MANIFEST.MF";
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// A prepared process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BuiltCommand {
    /// Java executable.
    pub program: PathBuf,
    /// JVM options, classpath, main class and processor arguments.
    pub args: Vec<OsString>,
}

/// Read the manifest `Main-Class` from one processor jar.
pub(super) fn read_main_class(processor: usize, jar: &Path) -> Result<String, ProcessorError> {
    let file = File::open(jar).map_err(|error| super::error::io_error(jar, error))?;
    let mut archive = ZipArchive::new(file).map_err(|error| ProcessorError::Archive {
        message: format!("`{}`: {error}", jar.display()),
    })?;
    let mut entry =
        archive
            .by_name(MANIFEST_ENTRY)
            .map_err(|_| ProcessorError::MainClassMissing {
                processor,
                jar: jar.display().to_string(),
            })?;
    let mut body = String::new();
    entry
        .by_ref()
        .take(MAX_MANIFEST_BYTES)
        .read_to_string(&mut body)
        .map_err(|error| ProcessorError::InstallerEntry {
            entry: MANIFEST_ENTRY.to_owned(),
            message: error.to_string(),
        })?;

    let mut logical_lines: Vec<String> = Vec::new();
    for raw in body.lines() {
        if let Some(continuation) = raw.strip_prefix(' ')
            && let Some(previous) = logical_lines.last_mut()
        {
            previous.push_str(continuation);
            continue;
        }
        logical_lines.push(raw.to_owned());
    }

    let main_class = logical_lines
        .iter()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("Main-Class")
                .then(|| value.trim().to_owned())
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ProcessorError::MainClassMissing {
            processor,
            jar: jar.display().to_string(),
        })?;

    validate_main_class(processor, &main_class)?;
    Ok(main_class)
}

fn validate_main_class(processor: usize, main_class: &str) -> Result<(), ProcessorError> {
    let invalid = main_class.is_empty()
        || main_class.starts_with('.')
        || main_class.ends_with('.')
        || main_class.contains("..")
        || main_class
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '$' | '_')));
    if invalid {
        return Err(ProcessorError::MainClassInvalid {
            processor,
            main_class: main_class.to_owned(),
        });
    }
    Ok(())
}

/// Translate policy bounds and a processor into a JVM argument vector.
pub(super) fn build_command(
    processor: usize,
    java: &Path,
    classpath: &[PathBuf],
    main_class: &str,
    processor_args: &[String],
    policy: &ProcessorPolicy,
) -> Result<BuiltCommand, ProcessorError> {
    if classpath.is_empty() {
        return Err(ProcessorError::InvalidInput {
            message: format!("processor `{processor}` has an empty classpath"),
        });
    }

    let separator = if cfg!(windows) { ';' } else { ':' };
    let classpath_value = classpath
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(&separator.to_string());

    let mut args: Vec<OsString> = Vec::new();
    if let Some(bytes) = policy.max_memory_bytes {
        let megabytes = (bytes / (1024 * 1024)).max(16);
        args.push(OsString::from(format!("-Xmx{megabytes}m")));
    }
    if !policy.allow_network {
        // best effort: standard java.net clients respect these, raw sockets do not
        for option in [
            "-Djava.net.useSystemProxies=false",
            "-Dhttp.proxyHost=127.0.0.1",
            "-Dhttp.proxyPort=9",
            "-Dhttps.proxyHost=127.0.0.1",
            "-Dhttps.proxyPort=9",
            "-Dftp.proxyHost=127.0.0.1",
            "-Dftp.proxyPort=9",
        ] {
            args.push(OsString::from(option));
        }
    }

    args.push(OsString::from("-cp"));
    args.push(OsString::from(classpath_value));
    args.push(OsString::from(main_class));
    for argument in processor_args {
        if argument.contains('\0') {
            return Err(ProcessorError::InvalidInput {
                message: format!("processor `{processor}` argument contains a NUL byte"),
            });
        }
        args.push(OsString::from(argument));
    }

    Ok(BuiltCommand {
        program: java.to_path_buf(),
        args,
    })
}
