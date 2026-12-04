//! Plain database records and the TEXT-backed enums they use.
//!
//! These types deliberately do not depend on `launcher-core`: the db layer stays the bottom
//! of the crate graph and callers convert at their own boundary. All timestamps are Unix
//! seconds; all ids are TEXT; JSON columns are exposed as opaque `String` text.

mod artifact;
mod download;
mod install;
mod instance;
mod job;
mod metadata;
mod pack;
mod runtime;

pub use artifact::{
    ArtifactRecord, ArtifactReferenceRecord, ArtifactVerificationRecord, StorageCategory,
    StorageMigrationRecord, StorageMigrationState, StorageRootRecord, VerificationStatus,
};
pub use download::{
    DownloadPriority, DownloadSessionRecord, DownloadSessionState, DownloadState,
    DownloadTaskRecord,
};
pub use install::{
    InstallationRecord, InstallationState, InstallationStepKind, InstallationStepRecord,
    InstallationStepState, InstallationTransactionRecord, InstallationTransactionState,
};
pub use instance::{
    InstanceInstallationRecord, InstanceRecord, InstanceSettingRecord, InstanceState,
};
pub use job::{BackupJobRecord, BackupKind, GcJobKind, GcJobRecord, JobState};
pub use metadata::MetadataCacheRecord;
pub use pack::{
    FilePolicy, PackChannel, PackInstallMode, PackInstallRecord, PackInstallState, PackRecord,
    PackReleaseRecord, PackRepositoryRecord, PackSourceType, PackSyncStateRecord,
    RepositoryProviderKind, SyncState,
};
pub use runtime::{RuntimeImageType, RuntimeRecord, RuntimeReferenceRecord, RuntimeSource};

/// Generates a TEXT-backed enum with a stable wire form.
///
/// `as_str` is what goes into SQLite, `FromStr` is what comes back. Serde uses the same
/// snake_case spelling, so JSON payloads and database rows never disagree.
macro_rules! text_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $text:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
        )]
        #[serde(rename_all = "snake_case")]
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )+
        }

        impl $name {
            /// Text stored in SQLite and sent over the event stream.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// Every value, in declaration order. Useful for validation and docs.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = crate::DbError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    other => Err(crate::DbError::InvalidValue {
                        column: stringify!($name),
                        value: other.to_owned(),
                    }),
                }
            }
        }
    };
}

pub(crate) use text_enum;
