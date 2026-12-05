//! Compatibility rules for picking a JVM from the registered runtimes.
//!
//! Minecraft tells us the Java major it wants (`javaVersion.majorVersion`); a
//! loader can require an even newer one, so the real requirement is the larger
//! of the two. Architecture and OS are hard constraints and are never guessed.
//!
//! # Selection policy
//!
//! 1. Reject every runtime whose normalized OS or architecture differs.
//! 2. Reject every runtime older than the required major.
//! 3. Prefer an exact major match; accept a newer major only as a documented
//!    fallback, because Java is backward compatible but a lower major cannot run
//!    the game.
//! 4. Within the chosen set, order by full version (highest patch first), then by
//!    the strategy's preferred source.
//! 5. `Managed` accepts only managed runtimes, `System` prefers system runtimes
//!    and may fall back to managed ones, `Custom` resolves one explicit id.

use launcher_db::RuntimeSource;
use launcher_metadata::JavaVersion as MetadataJavaVersion;
use launcher_storage::{normalize_arch, normalize_os};

use crate::error::RuntimeError;
use crate::java::JavaRuntime;

/// Where the caller wants the runtime to come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeStrategy {
    /// Launcher-managed runtime only. Install one when missing.
    Managed,
    /// Prefer a system JVM, fall back to a managed one.
    System,
    /// One explicit runtime id chosen by the user.
    Custom,
}

impl RuntimeStrategy {
    /// Stable label for logs and the UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::System => "system",
            Self::Custom => "custom",
        }
    }
}

/// What a game or loader needs from a JVM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRequirement {
    /// Java major from the version JSON.
    pub major: u32,
    /// Extra minimum imposed by a loader, when it has one.
    pub loader_minimum: Option<u32>,
    /// Normalized target OS.
    pub os: String,
    /// Normalized target architecture.
    pub arch: String,
    /// Which source class the caller wants.
    pub strategy: RuntimeStrategy,
    /// Explicit runtime id for [`RuntimeStrategy::Custom`].
    pub custom_runtime: Option<String>,
}

impl RuntimeRequirement {
    /// Requirement for one game version on the current host.
    pub fn new(major: u32, os: impl Into<String>, arch: impl Into<String>) -> Self {
        Self {
            major,
            loader_minimum: None,
            os: os.into(),
            arch: arch.into(),
            strategy: RuntimeStrategy::Managed,
            custom_runtime: None,
        }
    }

    /// Build from Mojang's `javaVersion` block.
    pub fn from_java_version(
        java: &MetadataJavaVersion,
        os: impl Into<String>,
        arch: impl Into<String>,
    ) -> Self {
        Self::new(java.major_version, os, arch)
    }

    /// Add a loader minimum. The larger of game and loader requirements wins.
    #[must_use]
    pub const fn with_loader_minimum(mut self, minimum: u32) -> Self {
        self.loader_minimum = Some(minimum);
        self
    }

    /// Choose the source strategy.
    #[must_use]
    pub const fn with_strategy(mut self, strategy: RuntimeStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Point a custom strategy at one runtime id.
    #[must_use]
    pub fn with_custom_runtime(mut self, id: impl Into<String>) -> Self {
        self.custom_runtime = Some(id.into());
        self
    }

    /// Effective major: the larger of the game and loader requirements.
    pub fn required_major(&self) -> u32 {
        self.major.max(self.loader_minimum.unwrap_or(0))
    }
}

/// A registered runtime that selection may choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionCandidate {
    /// Database id.
    pub id: String,
    /// Detected runtime.
    pub runtime: JavaRuntime,
}

/// The chosen runtime plus the reason it won.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSelection {
    /// Database id.
    pub id: String,
    /// Detected runtime.
    pub runtime: JavaRuntime,
    /// Strategy that produced the choice.
    pub strategy: RuntimeStrategy,
    /// Human-readable explanation, safe to show in the UI.
    pub explanation: String,
}

/// Apply the selection policy. Pure: all inputs are already discovered runtimes.
pub fn select(
    requirement: &RuntimeRequirement,
    candidates: &[SelectionCandidate],
) -> Result<RuntimeSelection, RuntimeError> {
    let required = requirement.required_major();
    if required == 0 {
        return Err(RuntimeError::Selection {
            reason: "required java major must be positive".to_owned(),
        });
    }
    let os = normalize_os(&requirement.os).ok_or_else(|| RuntimeError::UnsupportedPlatform {
        os: requirement.os.clone(),
        arch: requirement.arch.clone(),
    })?;
    let arch =
        normalize_arch(&requirement.arch).ok_or_else(|| RuntimeError::UnsupportedPlatform {
            os: requirement.os.clone(),
            arch: requirement.arch.clone(),
        })?;

    let on_platform: Vec<&SelectionCandidate> = candidates
        .iter()
        .filter(|candidate| {
            normalize_os(&candidate.runtime.os) == Some(os)
                && normalize_arch(&candidate.runtime.arch) == Some(arch)
        })
        .collect();

    if on_platform.is_empty() {
        return Err(RuntimeError::NoCompatibleRuntime {
            reason: format!("no registered runtime for {os}/{arch} (required java {required})"),
        });
    }

    let new_enough: Vec<&SelectionCandidate> = on_platform
        .iter()
        .copied()
        .filter(|candidate| candidate.runtime.major >= required)
        .collect();

    if new_enough.is_empty() {
        let mut majors: Vec<u32> = on_platform
            .iter()
            .map(|candidate| candidate.runtime.major)
            .collect();
        majors.sort_unstable();
        majors.dedup();
        return Err(RuntimeError::NoCompatibleRuntime {
            reason: format!(
                "required java {required}, only java {majors:?} available for {os}/{arch}"
            ),
        });
    }

    if requirement.strategy == RuntimeStrategy::Custom {
        let Some(id) = requirement.custom_runtime.as_deref() else {
            return Err(RuntimeError::CustomRuntime {
                id: "<unset>".to_owned(),
                reason: "custom strategy needs a runtime id".to_owned(),
            });
        };
        let candidate = new_enough
            .iter()
            .find(|candidate| candidate.id == id)
            .ok_or_else(|| RuntimeError::CustomRuntime {
                id: id.to_owned(),
                reason: format!("not a {os}/{arch} runtime with java {required} or newer"),
            })?;
        return Ok(selection_from(
            candidate,
            requirement.strategy,
            format!(
                "custom runtime {} ({} {}) chosen for java {required}",
                candidate.runtime.full_version, candidate.runtime.vendor, candidate.runtime.source
            ),
        ));
    }

    let mut notes: Vec<String> = Vec::new();
    let strategy_pool: Vec<&SelectionCandidate> = match requirement.strategy {
        RuntimeStrategy::Managed => {
            let managed: Vec<&SelectionCandidate> = new_enough
                .iter()
                .copied()
                .filter(|candidate| candidate.runtime.source == RuntimeSource::Managed)
                .collect();
            if managed.is_empty() {
                return Err(RuntimeError::Selection {
                    reason: format!(
                        "no managed java {required} for {os}/{arch}; install one or switch to the system strategy"
                    ),
                });
            }
            managed
        }
        // System prefers a system JVM only as a tiebreak; an exact major always wins
        // over a newer system JVM, otherwise a 21 from PATH would shadow the managed 17
        // the game actually asked for. See the module docs, ranking steps 3 and 4.
        RuntimeStrategy::System => new_enough.clone(),
        RuntimeStrategy::Custom => {
            return Err(RuntimeError::Selection {
                reason: "custom strategy reached the ranking stage without an id".to_owned(),
            });
        }
    };

    let exact: Vec<&SelectionCandidate> = strategy_pool
        .iter()
        .copied()
        .filter(|candidate| candidate.runtime.major == required)
        .collect();
    let prefer_newer = exact.is_empty();
    let ranked = if prefer_newer { strategy_pool } else { exact };
    if prefer_newer {
        notes.push(format!("no java {required} available, using a newer major"));
    }

    let Some(chosen) = ranked
        .into_iter()
        .max_by(|left, right| compare_candidates(left, right, requirement.strategy))
    else {
        return Err(RuntimeError::Selection {
            reason: "no candidate survived ranking".to_owned(),
        });
    };
    if requirement.strategy == RuntimeStrategy::System
        && chosen.runtime.source != RuntimeSource::System
    {
        notes.push("no system runtime matched, using a managed runtime".to_owned());
    }
    let mut explanation = format!(
        "java {} ({}, {}) selected for required java {required}",
        chosen.runtime.full_version, chosen.runtime.source, chosen.runtime.vendor
    );
    for note in notes {
        explanation.push_str("; ");
        explanation.push_str(&note);
    }
    Ok(selection_from(chosen, requirement.strategy, explanation))
}

fn selection_from(
    candidate: &SelectionCandidate,
    strategy: RuntimeStrategy,
    explanation: String,
) -> RuntimeSelection {
    RuntimeSelection {
        id: candidate.id.clone(),
        runtime: candidate.runtime.clone(),
        strategy,
        explanation,
    }
}

fn compare_candidates(
    left: &SelectionCandidate,
    right: &SelectionCandidate,
    strategy: RuntimeStrategy,
) -> std::cmp::Ordering {
    let left_version = left
        .runtime
        .version()
        .map(|version| version.sort_key())
        .unwrap_or((left.runtime.major, 0, 0, 0, 0));
    let right_version = right
        .runtime
        .version()
        .map(|version| version.sort_key())
        .unwrap_or((right.runtime.major, 0, 0, 0, 0));
    left_version
        .cmp(&right_version)
        .then_with(|| source_rank(left, strategy).cmp(&source_rank(right, strategy)))
        .then_with(|| right.runtime.vendor.cmp(&left.runtime.vendor))
        .then_with(|| left.runtime.home.cmp(&right.runtime.home))
        .then_with(|| left.id.cmp(&right.id))
}

fn source_rank(candidate: &SelectionCandidate, strategy: RuntimeStrategy) -> u8 {
    match (strategy, candidate.runtime.source) {
        (RuntimeStrategy::Managed, RuntimeSource::Managed) => 3,
        (RuntimeStrategy::Managed, RuntimeSource::System) => 2,
        (RuntimeStrategy::Managed, RuntimeSource::Custom) => 1,
        (RuntimeStrategy::System, RuntimeSource::System) => 3,
        (RuntimeStrategy::System, RuntimeSource::Managed) => 2,
        (RuntimeStrategy::System, RuntimeSource::Custom) => 1,
        (RuntimeStrategy::Custom, RuntimeSource::Custom) => 3,
        (RuntimeStrategy::Custom, RuntimeSource::Managed) => 2,
        (RuntimeStrategy::Custom, RuntimeSource::System) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, major: u32, version: &str, source: RuntimeSource) -> SelectionCandidate {
        SelectionCandidate {
            id: id.to_owned(),
            runtime: JavaRuntime {
                path: format!("/jvm/{id}/bin/java").into(),
                home: format!("/jvm/{id}").into(),
                major,
                full_version: version.to_owned(),
                vendor: "temurin".to_owned(),
                arch: "x64".to_owned(),
                os: "windows".to_owned(),
                source,
                installed_at: 1,
            },
        }
    }

    #[test]
    fn exact_major_beats_newer_and_highest_patch_wins() {
        let candidates = vec![
            candidate("old", 17, "17.0.2", RuntimeSource::System),
            candidate("new", 17, "17.0.13.1", RuntimeSource::System),
            candidate("future", 21, "21.0.13.1", RuntimeSource::Managed),
        ];
        let requirement =
            RuntimeRequirement::new(17, "windows", "x64").with_strategy(RuntimeStrategy::System);
        let selection = select(&requirement, &candidates).expect("select");
        assert_eq!(selection.id, "new");
        assert!(selection.explanation.contains("required java 17"));
    }

    #[test]
    fn newer_major_is_a_documented_fallback() {
        let candidates = vec![candidate("only", 21, "21.0.13.1", RuntimeSource::Managed)];
        let selection =
            select(&RuntimeRequirement::new(17, "windows", "x64"), &candidates).expect("fallback");
        assert_eq!(selection.id, "only");
        assert!(selection.explanation.contains("newer major"));
    }

    #[test]
    fn arch_and_os_mismatches_are_rejected() {
        let mut other_arch = candidate("arm", 17, "17.0.2", RuntimeSource::Managed);
        other_arch.runtime.arch = "arm64".to_owned();
        let error = select(
            &RuntimeRequirement::new(17, "windows", "x64"),
            std::slice::from_ref(&other_arch),
        )
        .expect_err("arch mismatch");
        assert!(matches!(error, RuntimeError::NoCompatibleRuntime { .. }));
    }

    #[test]
    fn missing_major_is_rejected_with_available_majors() {
        let candidates = vec![candidate("eight", 8, "8u302", RuntimeSource::System)];
        let error = select(&RuntimeRequirement::new(17, "windows", "x64"), &candidates)
            .expect_err("too old");
        match error {
            RuntimeError::NoCompatibleRuntime { reason } => {
                assert!(reason.contains("[8]"), "{reason}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn managed_strategy_does_not_silently_use_a_system_jvm() {
        let candidates = vec![candidate("system", 17, "17.0.13.1", RuntimeSource::System)];
        let error = select(&RuntimeRequirement::new(17, "windows", "x64"), &candidates)
            .expect_err("managed only");
        assert!(matches!(error, RuntimeError::Selection { .. }));
    }

    #[test]
    fn system_strategy_prefers_system_then_falls_back() {
        let both = vec![
            candidate("system", 17, "17.0.13.1", RuntimeSource::System),
            candidate("managed", 17, "17.0.13.1", RuntimeSource::Managed),
        ];
        let selection = select(
            &RuntimeRequirement::new(17, "windows", "x64").with_strategy(RuntimeStrategy::System),
            &both,
        )
        .expect("system");
        assert_eq!(selection.id, "system");

        let managed_only = vec![candidate(
            "managed",
            17,
            "17.0.13.1",
            RuntimeSource::Managed,
        )];
        let selection = select(
            &RuntimeRequirement::new(17, "windows", "x64").with_strategy(RuntimeStrategy::System),
            &managed_only,
        )
        .expect("fallback");
        assert_eq!(selection.id, "managed");
        assert!(selection.explanation.contains("managed runtime"));
    }

    #[test]
    fn system_strategy_prefers_exact_major_over_a_newer_system_jvm() {
        let candidates = vec![
            candidate("system-21", 21, "21.0.13.1", RuntimeSource::System),
            candidate("managed-17", 17, "17.0.13.1", RuntimeSource::Managed),
        ];
        let selection = select(
            &RuntimeRequirement::new(17, "windows", "x64").with_strategy(RuntimeStrategy::System),
            &candidates,
        )
        .expect("exact managed major");
        assert_eq!(selection.id, "managed-17");
        assert!(selection.explanation.contains("managed runtime"));

        // and the reverse: an exact system major beats a newer managed one
        let candidates = vec![
            candidate("system-17", 17, "17.0.2", RuntimeSource::System),
            candidate("managed-21", 21, "21.0.13.1", RuntimeSource::Managed),
        ];
        let selection = select(
            &RuntimeRequirement::new(17, "windows", "x64").with_strategy(RuntimeStrategy::System),
            &candidates,
        )
        .expect("exact system major");
        assert_eq!(selection.id, "system-17");
        assert!(!selection.explanation.contains("managed runtime"));
    }

    #[test]
    fn custom_strategy_resolves_exactly_one_id() {
        let candidates = vec![
            candidate("a", 17, "17.0.2", RuntimeSource::System),
            candidate("b", 21, "21.0.2", RuntimeSource::System),
        ];
        let selection = select(
            &RuntimeRequirement::new(17, "windows", "x64")
                .with_strategy(RuntimeStrategy::Custom)
                .with_custom_runtime("b"),
            &candidates,
        )
        .expect("custom");
        assert_eq!(selection.id, "b");

        let error = select(
            &RuntimeRequirement::new(17, "windows", "x64")
                .with_strategy(RuntimeStrategy::Custom)
                .with_custom_runtime("missing"),
            &candidates,
        )
        .expect_err("missing custom");
        assert!(matches!(error, RuntimeError::CustomRuntime { .. }));
    }

    #[test]
    fn loader_minimum_raises_the_required_major() {
        let requirement = RuntimeRequirement::new(17, "windows", "x64").with_loader_minimum(21);
        assert_eq!(requirement.required_major(), 21);
        let candidates = vec![candidate("only", 17, "17.0.13.1", RuntimeSource::Managed)];
        assert!(select(&requirement, &candidates).is_err());
    }
}
