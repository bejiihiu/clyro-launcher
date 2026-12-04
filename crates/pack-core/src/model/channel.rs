//! Release channels.
//!
//! A channel is a pointer to one immutable release, not a moving set of files. The
//! four built-in names cover the usual lifecycle; anything else has to be a valid
//! slug so it can double as a git tag fragment and a file name.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::PackError;
use crate::model::ids::validate_channel_name;

/// Release channel a version belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ReleaseChannel {
    /// Intended for everyone.
    #[default]
    Stable,
    /// Feature complete but still being shaken out.
    Beta,
    /// Early builds, expect breakage.
    Alpha,
    /// Local or CI builds that were never meant to be consumed.
    Development,
    /// Project-defined channel.
    Custom(String),
}

impl ReleaseChannel {
    /// Wire token for the built-in channels, or the custom name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Alpha => "alpha",
            Self::Development => "development",
            Self::Custom(name) => name,
        }
    }

    /// Rough ordering used when listing channels from least to most stable.
    pub const fn rank(&self) -> u8 {
        match self {
            Self::Development => 0,
            Self::Alpha => 1,
            Self::Beta => 2,
            Self::Stable => 3,
            Self::Custom(_) => 0,
        }
    }
}

impl fmt::Display for ReleaseChannel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ReleaseChannel {
    type Err = PackError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "stable" => Ok(Self::Stable),
            "beta" => Ok(Self::Beta),
            "alpha" => Ok(Self::Alpha),
            "development" => Ok(Self::Development),
            custom => {
                validate_channel_name(custom)?;
                Ok(Self::Custom(custom.to_owned()))
            }
        }
    }
}

impl TryFrom<String> for ReleaseChannel {
    type Error = PackError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ReleaseChannel> for String {
    fn from(value: ReleaseChannel) -> Self {
        value.as_str().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_and_custom_names_roundtrip() {
        for channel in [
            ReleaseChannel::Stable,
            ReleaseChannel::Beta,
            ReleaseChannel::Alpha,
            ReleaseChannel::Development,
            ReleaseChannel::Custom("snapshot-2024".to_owned()),
        ] {
            let json = serde_json::to_string(&channel).expect("serialize");
            let back: ReleaseChannel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(channel, back);
        }
    }

    #[test]
    fn bad_custom_names_are_rejected() {
        assert!("Release Candidate".parse::<ReleaseChannel>().is_err());
        assert!("".parse::<ReleaseChannel>().is_err());
    }
}
