//! Channel pointers stored inside the repository.
//!
//! A channel is a pointer to one immutable tag, not a moving file set. The
//! pointer file lives at [`CHANNEL_POINTER_PATH`] on the default branch and is a
//! flat JSON object:
//!
//! ```json
//! { "stable": "v1.2.0", "beta": "v1.3.0-beta.1" }
//! ```
//!
//! Keys are channel names validated by [`pack_core::ReleaseChannel`]; values are
//! git tag names. Both providers parse it with this type, so a channel resolves
//! the same way on GitHub and GitLab.

use std::collections::BTreeMap;

use pack_core::ReleaseChannel;

use crate::error::{RepositoryError, RepositoryResult};
use crate::validate::validate_tag_name;

/// Repository-relative path of the channel pointer file.
pub const CHANNEL_POINTER_PATH: &str = ".clyro/channels.json";

/// Parsed channel → tag mapping.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelPointers {
    entries: BTreeMap<String, String>,
}

impl ChannelPointers {
    /// Validates and stores a mapping.
    pub fn new(entries: BTreeMap<String, String>) -> RepositoryResult<Self> {
        for (channel, tag) in &entries {
            channel.parse::<ReleaseChannel>().map_err(|error| {
                RepositoryError::validation(format!("`{channel}` is not a channel name: {error}"))
            })?;
            validate_tag_name(tag)?;
        }
        Ok(Self { entries })
    }

    /// Parses the pointer document.
    pub fn parse(bytes: &[u8]) -> RepositoryResult<Self> {
        let entries: BTreeMap<String, String> = serde_json::from_slice(bytes).map_err(|error| {
            RepositoryError::validation(format!(
                "`{CHANNEL_POINTER_PATH}` is not a channel map: {error}"
            ))
        })?;
        Self::new(entries)
    }

    /// Tag one channel points at.
    pub fn tag_for(&self, channel: &ReleaseChannel) -> Option<&str> {
        self.entries.get(channel.as_str()).map(String::as_str)
    }

    /// Every pointer, ordered by channel name.
    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.entries
    }

    /// Whether the document has no pointers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Canonical pretty JSON, ready to be published as a file.
    pub fn to_json(&self) -> RepositoryResult<String> {
        serde_json::to_string_pretty(&self.entries).map_err(|error| {
            RepositoryError::validation(format!("cannot encode channel pointers: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_resolves_a_channel() {
        let pointers = ChannelPointers::parse(br#"{"stable":"v1.2.0","beta":"v1.3.0-beta.1"}"#)
            .expect("parse");
        assert_eq!(pointers.tag_for(&ReleaseChannel::Stable), Some("v1.2.0"));
        assert_eq!(
            pointers.tag_for(&ReleaseChannel::Beta),
            Some("v1.3.0-beta.1")
        );
        assert_eq!(pointers.tag_for(&ReleaseChannel::Alpha), None);
        assert!(!pointers.is_empty());
    }

    #[test]
    fn rejects_a_bad_channel_or_tag() {
        assert!(ChannelPointers::parse(br#"{"Release Candidate":"v1.0.0"}"#).is_err());
        assert!(ChannelPointers::parse(br#"{"stable":"../escape"}"#).is_err());
        assert!(ChannelPointers::parse(br#"["not","an","object"]"#).is_err());
        assert!(ChannelPointers::parse(br#"{"stable":42}"#).is_err());
    }

    #[test]
    fn round_trips_through_json() {
        let pointers =
            ChannelPointers::new(BTreeMap::from([("stable".to_owned(), "v1.2.0".to_owned())]))
                .expect("pointers");
        let json = pointers.to_json().expect("json");
        assert_eq!(
            ChannelPointers::parse(json.as_bytes()).expect("parse"),
            pointers
        );
    }
}
