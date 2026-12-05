//! Launch engine.
//!
//! Builds the classpath, expands Mojang argument templates, prepares the child
//! environment and owns the game process, including log capture and exit
//! reporting. The UI never spawns a process itself.
//!
//! # Pieces
//!
//! - [`auth`] - the identity that goes into argv, with a redaction map for logs.
//! - [`args`] - modern rule trees and legacy `minecraftArguments` expanded to
//!   separate `OsString` values; memory, GC, logging and user JVM extras.
//! - [`classpath`] - deterministic, deduplicated, existence-checked classpath.
//! - [`natives`] - a cloneable per-launch native directory that cleans itself up.
//! - [`plan`] - validation and assembly of one runnable [`LaunchPlan`].
//! - [`process`] - spawn, capture, events, stop/kill and multiple instances.
//! - [`error`] - typed failures with category, recoverability and next action.
//!
//! # Guarantees
//!
//! - No argument is ever concatenated into a command string and no shell is
//!   involved in spawning.
//! - Access tokens never appear in `Debug`, events, ring buffers or log files.
//! - Every launch gets its own native directory, log file and process record.
//! - The inherited environment is cleared; only the plan's curated variables
//!   reach the game.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use launcher_launch::{BroadcastLaunchEvents, ProcessManager};
//!
//! # async fn run(plan: launcher_launch::LaunchPlan) -> Result<(), Box<dyn std::error::Error>> {
//! let events = Arc::new(BroadcastLaunchEvents::new(256));
//! let manager = ProcessManager::new(events.clone());
//! let id = manager.spawn(&plan).await?;
//! let state = manager.wait(id).await?;
//! println!("{state:?}");
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod args;
pub mod auth;
pub mod classpath;
pub mod error;
pub mod natives;
pub mod plan;
pub mod process;

pub use args::{
    ArgumentContext, DEFAULT_CLIENT_ID, DEFAULT_LAUNCHER_NAME, DEFAULT_LAUNCHER_VERSION, GcProfile,
    Interpolator, JvmOptions, LoggingConfig, MAX_USER_ARGUMENT_BYTES, build_game_arguments,
    build_jvm_arguments, tokenize_legacy, validate_library_paths,
};
pub use auth::{AuthRedactionMap, LaunchAuth, MIN_REDACT_LEN, UserType};
pub use classpath::{Classpath, ClasspathOs, separator_for};
pub use error::{LaunchError, LaunchErrorCategory, Recoverability, SuggestedAction};
pub use natives::{
    LAUNCH_NATIVE_LABEL, NativeGuard, jars_from_resolved, library_path_argument,
    prepare_from_resolved,
};
pub use plan::{
    DEFAULT_OUTPUT_LINES, LaunchOverrides, LaunchPaths, LaunchPlan, LaunchPlanBuilder,
    default_client_jar, default_log_dir, isolated_environment, required_java_major,
    vanilla_client_jar,
};
pub use process::{
    BroadcastLaunchEvents, LaunchEvent, LaunchEventSink, LogLine, LogStream, NullLaunchEvents,
    ProcessId, ProcessManager, ProcessManagerConfig, ProcessRecord, ProcessState, StopOutcome,
};
