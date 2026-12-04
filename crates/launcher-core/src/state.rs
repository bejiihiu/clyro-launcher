//! Instance lifecycle states and the transition matrix.
//!
//! The matrix is the only place that knows which lifecycle moves are legal.
//! Installation and repair engines ask [`InstanceState::can_transition`] before
//! writing anything; a rejected move is a typed error, never a silent write.
//!
//! `Locked` is an advisory overlay: it is entered when another operation or a
//! running process owns the instance and left once that owner is done. It is
//! deliberately allowed to return to any other state because the previous state
//! is not duplicated in the row.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Every lifecycle state from the instance spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    /// Instance exists, nothing resolved or downloaded yet.
    Created,
    /// Resolving game and loader metadata.
    Resolving,
    /// Downloading artifacts for the current plan.
    Downloading,
    /// Running installation steps.
    Installing,
    /// Verifying installed files.
    Verifying,
    /// Installed and launchable.
    Ready,
    /// Something failed; recoverable through retry or repair.
    Failed,
    /// Cancelled by the user.
    Cancelled,
    /// Applying a newer game or loader version.
    Updating,
    /// Repairing a damaged installation.
    Repairing,
    /// Installation started but did not finish.
    Incomplete,
    /// Another operation or a running game owns the instance.
    Locked,
}

impl InstanceState {
    /// Every state, in declaration order.
    pub const ALL: &'static [Self] = &[
        Self::Created,
        Self::Resolving,
        Self::Downloading,
        Self::Installing,
        Self::Verifying,
        Self::Ready,
        Self::Failed,
        Self::Cancelled,
        Self::Updating,
        Self::Repairing,
        Self::Incomplete,
        Self::Locked,
    ];

    /// Stable text form used by manifests, database rows and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Resolving => "resolving",
            Self::Downloading => "downloading",
            Self::Installing => "installing",
            Self::Verifying => "verifying",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Updating => "updating",
            Self::Repairing => "repairing",
            Self::Incomplete => "incomplete",
            Self::Locked => "locked",
        }
    }

    /// States reachable from this one.
    pub const fn allowed_next(self) -> &'static [Self] {
        match self {
            Self::Created => &[Self::Resolving, Self::Failed, Self::Cancelled, Self::Locked],
            Self::Resolving => &[
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Failed,
                Self::Cancelled,
                Self::Locked,
            ],
            Self::Downloading => &[
                Self::Installing,
                Self::Verifying,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Installing => &[
                Self::Verifying,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Verifying => &[
                Self::Ready,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Ready => &[
                Self::Updating,
                Self::Repairing,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Failed => &[
                Self::Resolving,
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Repairing,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Cancelled => &[
                Self::Resolving,
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Repairing,
                Self::Failed,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Updating => &[
                Self::Resolving,
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Repairing => &[
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Ready,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
                Self::Locked,
            ],
            Self::Incomplete => &[
                Self::Resolving,
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Repairing,
                Self::Failed,
                Self::Cancelled,
                Self::Locked,
            ],
            Self::Locked => &[
                Self::Created,
                Self::Resolving,
                Self::Downloading,
                Self::Installing,
                Self::Verifying,
                Self::Ready,
                Self::Updating,
                Self::Repairing,
                Self::Failed,
                Self::Cancelled,
                Self::Incomplete,
            ],
        }
    }

    /// True when moving to `next` is legal.
    pub fn can_transition(self, next: Self) -> bool {
        self.allowed_next().contains(&next)
    }

    /// Apply a transition or return a typed error.
    pub fn transition(self, next: Self) -> Result<Self, StateTransitionError> {
        if self.can_transition(next) {
            Ok(next)
        } else {
            Err(StateTransitionError {
                from: self,
                to: next,
            })
        }
    }

    /// True when the instance is fully installed.
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// True while a long operation is expected to be running.
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Resolving
                | Self::Downloading
                | Self::Installing
                | Self::Verifying
                | Self::Updating
                | Self::Repairing
        )
    }

    /// True for states that need user or repair attention.
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Incomplete)
    }

    /// True when the state can move forward again without recreating the instance.
    pub const fn is_recoverable(self) -> bool {
        self.needs_attention() || matches!(self, Self::Locked)
    }
}

impl std::fmt::Display for InstanceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for InstanceState {
    type Err = StateParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "created" => Ok(Self::Created),
            "resolving" => Ok(Self::Resolving),
            "downloading" => Ok(Self::Downloading),
            "installing" => Ok(Self::Installing),
            "verifying" => Ok(Self::Verifying),
            "ready" => Ok(Self::Ready),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "updating" => Ok(Self::Updating),
            "repairing" => Ok(Self::Repairing),
            "incomplete" => Ok(Self::Incomplete),
            "locked" => Ok(Self::Locked),
            other => Err(StateParseError {
                value: other.to_owned(),
            }),
        }
    }
}

/// Text that is not part of the lifecycle vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown instance state `{value}`")]
pub struct StateParseError {
    /// The offending text.
    pub value: String,
}

impl From<InstanceState> for launcher_db::InstanceState {
    fn from(value: InstanceState) -> Self {
        match value {
            InstanceState::Created => Self::Created,
            InstanceState::Resolving => Self::Resolving,
            InstanceState::Downloading => Self::Downloading,
            InstanceState::Installing => Self::Installing,
            InstanceState::Verifying => Self::Verifying,
            InstanceState::Ready => Self::Ready,
            InstanceState::Failed => Self::Failed,
            InstanceState::Cancelled => Self::Cancelled,
            InstanceState::Updating => Self::Updating,
            InstanceState::Repairing => Self::Repairing,
            InstanceState::Incomplete => Self::Incomplete,
            InstanceState::Locked => Self::Locked,
        }
    }
}

impl From<launcher_db::InstanceState> for InstanceState {
    fn from(value: launcher_db::InstanceState) -> Self {
        match value {
            launcher_db::InstanceState::Created => Self::Created,
            launcher_db::InstanceState::Resolving => Self::Resolving,
            launcher_db::InstanceState::Downloading => Self::Downloading,
            launcher_db::InstanceState::Installing => Self::Installing,
            launcher_db::InstanceState::Verifying => Self::Verifying,
            launcher_db::InstanceState::Ready => Self::Ready,
            launcher_db::InstanceState::Failed => Self::Failed,
            launcher_db::InstanceState::Cancelled => Self::Cancelled,
            launcher_db::InstanceState::Updating => Self::Updating,
            launcher_db::InstanceState::Repairing => Self::Repairing,
            launcher_db::InstanceState::Incomplete => Self::Incomplete,
            launcher_db::InstanceState::Locked => Self::Locked,
        }
    }
}

/// A lifecycle move that the matrix does not allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("illegal instance transition `{from}` -> `{to}`")]
pub struct StateTransitionError {
    /// State the instance is in.
    pub from: InstanceState,
    /// State the caller asked for.
    pub to: InstanceState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_a_unique_text_form() {
        let mut seen = std::collections::BTreeSet::new();
        for state in InstanceState::ALL {
            assert!(seen.insert(state.as_str()), "duplicate text for {state:?}");
            assert_eq!(state.to_string().parse::<InstanceState>(), Ok(*state));
        }
        assert_eq!(seen.len(), 12);
    }

    #[test]
    fn matrix_is_symmetric_with_can_transition() {
        for from in InstanceState::ALL {
            for to in InstanceState::ALL {
                let allowed = from.allowed_next().contains(to);
                assert_eq!(from.can_transition(*to), allowed, "{from} -> {to}");
                assert_eq!(from.transition(*to).is_ok(), allowed, "{from} -> {to}");
                assert!(!allowed || from != to, "self transition allowed for {from}");
            }
        }
    }

    #[test]
    fn happy_path_walks_forward() {
        let path = [
            InstanceState::Created,
            InstanceState::Resolving,
            InstanceState::Downloading,
            InstanceState::Installing,
            InstanceState::Verifying,
            InstanceState::Ready,
        ];
        let mut state = path[0];
        for next in &path[1..] {
            state = state.transition(*next).expect("happy path");
        }
        assert!(state.is_ready());
    }

    #[test]
    fn failed_and_cancelled_can_retry() {
        assert!(InstanceState::Failed.can_transition(InstanceState::Resolving));
        assert!(InstanceState::Failed.can_transition(InstanceState::Repairing));
        assert!(InstanceState::Cancelled.can_transition(InstanceState::Downloading));
        assert!(InstanceState::Incomplete.can_transition(InstanceState::Repairing));
        assert!(!InstanceState::Created.is_recoverable());
        assert!(InstanceState::Failed.is_recoverable());
    }

    #[test]
    fn forbidden_moves_are_rejected() {
        for (from, to) in [
            (InstanceState::Created, InstanceState::Ready),
            (InstanceState::Ready, InstanceState::Downloading),
            (InstanceState::Ready, InstanceState::Failed),
            (InstanceState::Locked, InstanceState::Locked),
            (InstanceState::Downloading, InstanceState::Updating),
            (InstanceState::Verifying, InstanceState::Downloading),
        ] {
            let error = from.transition(to).expect_err("must be rejected");
            assert_eq!(error.from, from);
            assert_eq!(error.to, to);
        }
    }

    #[test]
    fn locked_is_an_overlay() {
        for state in InstanceState::ALL {
            if *state == InstanceState::Locked {
                continue;
            }
            assert!(
                state.can_transition(InstanceState::Locked),
                "{state} -> locked"
            );
            assert!(
                InstanceState::Locked.can_transition(*state),
                "locked -> {state}"
            );
        }
    }
}
