//! Java runtime records and the references that keep a runtime alive.

use super::artifact::VerificationStatus;
use super::text_enum;

text_enum! {
    /// Where a runtime came from.
    pub enum RuntimeSource {
        /// Installed and updated by the launcher.
        Managed => "managed",
        /// Discovered on the system.
        System => "system",
        /// Pointed at by the user.
        Custom => "custom",
    }
}

text_enum! {
    /// Whether a runtime is a JRE or a full JDK.
    pub enum RuntimeImageType {
        /// Runtime environment only.
        Jre => "jre",
        /// Runtime plus compiler and tools.
        Jdk => "jdk",
    }
}

/// One Java runtime. Identity is `(vendor, version, arch, os, image_type)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRecord {
    /// Opaque runtime id.
    pub id: String,
    /// Vendor such as `temurin`, `zulu`, `microsoft`, `system`.
    pub vendor: String,
    /// Full version string, e.g. `21.0.2+13`.
    pub version: String,
    /// Major version used for compatibility checks.
    pub major: i64,
    /// Architecture: `x64`, `aarch64`, `x86`.
    pub arch: String,
    /// OS: `windows`, `linux`, `macos`.
    pub os: String,
    /// JRE or JDK.
    pub image_type: RuntimeImageType,
    /// Where the runtime came from.
    pub source: RuntimeSource,
    /// Absolute path to the java home.
    pub path: String,
    /// Root that owns the runtime, when it lives in managed storage.
    pub storage_root_id: Option<String>,
    /// Result of the last verification.
    pub verification_status: VerificationStatus,
    /// Unix seconds of the last successful verification.
    pub verified_at: Option<i64>,
    /// Unix seconds when the runtime was registered.
    pub created_at: i64,
}

/// A reference from an instance or installation to a runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeReferenceRecord {
    /// Opaque reference id.
    pub id: String,
    /// Referenced runtime.
    pub runtime_id: String,
    /// Owner namespace.
    pub owner_type: String,
    /// Owner id inside that namespace.
    pub owner_id: String,
    /// Why the runtime is needed.
    pub purpose: String,
    /// Unix seconds when the reference was added.
    pub created_at: i64,
}
