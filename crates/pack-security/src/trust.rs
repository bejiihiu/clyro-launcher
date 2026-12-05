//! Source trust policy.
//!
//! Trust is decided per download source, before a byte is fetched. The host is
//! compared after WHATWG normalization: the URL parser lowercases it and
//! converts IDN labels to punycode, and the allowlist entries go through the
//! same [`url::Host::parse`] so `BÜCHER.de` and `xn--bcher-kva.de` are the same
//! host. Credentials in the URL are always rejected, plain HTTP survives only for
//! loopback hosts *and* only when [`TrustPolicy::allow_loopback_http`] is on (the
//! local test servers opt in; production does not), and an unknown host either
//! becomes a visible [`TrustDecision::Unknown`] or a typed
//! [`TrustViolation::BlockedHost`].
//!
//! Ports are deliberately not part of the decision: a pack host is a host, and
//! pinning ports would break normal CDN rotation.

use url::{Host, Url};

use crate::SecurityError;
use crate::signature::{ReleaseSignature, TrustStore};
use thiserror::Error;

/// Where an artifact or release came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SourceKind {
    /// A Modrinth project file.
    Modrinth,
    /// A CurseForge project file.
    CurseForge,
    /// A direct HTTP(S) URL from pack metadata.
    DirectHttp,
    /// A Git remote (release assets still download over HTTPS).
    Git,
    /// A local artifact store.
    ArtifactStore,
    /// A file embedded inside the pack archive.
    Embedded,
    /// Anything the caller could not classify.
    Unknown,
}

impl SourceKind {
    /// Short lowercase name for logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Modrinth => "modrinth",
            Self::CurseForge => "curseforge",
            Self::DirectHttp => "direct-http",
            Self::Git => "git",
            Self::ArtifactStore => "artifact-store",
            Self::Embedded => "embedded",
            Self::Unknown => "unknown",
        }
    }
}

/// A download source and everything known about its origin.
#[derive(Debug, Clone)]
pub struct SourceProvenance {
    /// Fully parsed source URL.
    pub url: Url,
    /// What kind of provider produced it.
    pub kind: SourceKind,
    /// Redirects already followed to reach this URL.
    pub redirects: u32,
    /// Canonical release digest (lowercase SHA-256 hex) a signature must cover.
    pub release_digest: Option<String>,
    /// Detached signature published with the release, if any.
    pub signature: Option<ReleaseSignature>,
}

impl SourceProvenance {
    /// A source with no redirects, digest or signature.
    pub fn new(url: Url, kind: SourceKind) -> Self {
        Self {
            url,
            kind,
            redirects: 0,
            release_digest: None,
            signature: None,
        }
    }

    /// Record how many redirects were followed.
    pub fn with_redirects(mut self, redirects: u32) -> Self {
        self.redirects = redirects;
        self
    }

    /// Bind the source to a release digest (lowercase SHA-256 hex).
    pub fn with_release_digest(mut self, digest_hex: impl Into<String>) -> Self {
        self.release_digest = Some(digest_hex.into());
        self
    }

    /// Attach the release signature.
    pub fn with_signature(mut self, signature: ReleaseSignature) -> Self {
        self.signature = Some(signature);
        self
    }
}

/// What the launcher may do with a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    /// Host is on the allowlist and the scheme is acceptable.
    Trusted,
    /// Host is not on the allowlist but the policy permits unknown sources.
    /// The caller must surface this, not hide it.
    Unknown,
}

impl TrustDecision {
    /// Short lowercase name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::Unknown => "unknown",
        }
    }
}

/// Result of signature handling for one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    /// No signature was supplied and the policy did not require one.
    NotRequired,
    /// A signature was supplied and verified against a trusted key.
    Verified {
        /// Id of the key that verified.
        key_id: String,
    },
}

/// Non-fatal trust observations worth showing in the install review.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TrustWarning {
    /// Host was accepted only because `allow_unknown_hosts` is on.
    #[error("host `{host}` is not on the trusted allowlist")]
    UnknownHost {
        /// Normalized host.
        host: String,
    },

    /// Plain HTTP was accepted (explicit loopback opt-in, or `require_https` is off).
    #[error("plain HTTP is used for host `{host}`")]
    PlainHttp {
        /// Normalized host.
        host: String,
    },

    /// No signature was published; integrity rests on hashes only.
    #[error("release is not signed; integrity relies on content hashes")]
    UnsignedRelease,
}

/// A hard trust failure. Every variant is actionable by the caller.
#[derive(Debug, Error)]
pub enum TrustViolation {
    /// The URL could not be parsed.
    #[error("invalid source url `{value}`: {source}")]
    InvalidUrl {
        /// Original string.
        value: String,
        /// URL parser failure.
        #[source]
        source: url::ParseError,
    },

    /// The URL has no host component.
    #[error("source url has no host")]
    MissingHost,

    /// A scheme other than http/https was used.
    #[error("url scheme `{scheme}` is not supported")]
    UnsupportedScheme {
        /// Offending scheme.
        scheme: String,
    },

    /// Plain HTTP was used where HTTPS is required (loopback does not bypass this
    /// unless the policy explicitly opts in).
    #[error("`{scheme}` is not allowed for host `{host}`; HTTPS is required")]
    InsecureScheme {
        /// Offending scheme.
        scheme: String,
        /// Normalized host.
        host: String,
    },

    /// The URL embedded userinfo (`user:pass@host`).
    #[error("source urls may not embed credentials")]
    UserInfoNotAllowed,

    /// The redirect chain is longer than the policy allows.
    #[error("redirect chain of {count} exceeds the {max} redirect limit")]
    TooManyRedirects {
        /// Redirects already followed.
        count: u32,
        /// Configured maximum.
        max: u32,
    },

    /// Host is not trusted and unknown hosts are not allowed.
    #[error("source host `{host}` is not trusted")]
    BlockedHost {
        /// Normalized host.
        host: String,
    },

    /// The policy requires a signature and none was supplied.
    #[error("a release signature is required but the source did not provide one")]
    MissingSignature,

    /// A signature was supplied without a digest to bind it to.
    #[error("a release signature was supplied without a release digest")]
    SignatureWithoutDigest,

    /// The digest string was not 32 bytes of lowercase hex.
    #[error("release digest `{value}` is not a 64-character sha256 hex string")]
    MalformedDigest {
        /// Offending value.
        value: String,
    },

    /// Signature verification failed.
    #[error(transparent)]
    Signature(#[from] crate::signature::SignatureError),
}

/// The policy every download source is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustPolicy {
    /// Hosts that are trusted. Compared after IDN/case normalization.
    pub allowed_hosts: Vec<String>,
    /// Accept hosts outside the allowlist, but report them as unknown.
    pub allow_unknown_hosts: bool,
    /// Require HTTPS. A loopback host is only exempt when
    /// [`Self::allow_loopback_http`] is also on.
    pub require_https: bool,
    /// Allow plain HTTP for loopback hosts (`127.0.0.0/8`, `::1`, `localhost`).
    ///
    /// Off by default: a direct URL in pack metadata must not be able to reach a
    /// local service, and production never talks plain HTTP to loopback. Tests
    /// and local mirrors turn it on explicitly.
    pub allow_loopback_http: bool,
    /// Maximum redirects tolerated before the source is rejected.
    pub max_redirects: u32,
    /// Refuse sources that do not carry a release signature.
    pub require_signature: bool,
}

impl Default for TrustPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            allow_unknown_hosts: false,
            require_https: true,
            allow_loopback_http: false,
            max_redirects: 5,
            require_signature: false,
        }
    }
}

impl TrustPolicy {
    /// Allowlist built from anything host-like.
    pub fn with_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_hosts: hosts.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Parse and evaluate a raw URL string in one step.
    pub fn evaluate_str(
        &self,
        value: &str,
        kind: SourceKind,
        store: &TrustStore,
    ) -> Result<TrustReport, TrustViolation> {
        let url = Url::parse(value).map_err(|source| TrustViolation::InvalidUrl {
            value: value.to_owned(),
            source,
        })?;
        self.evaluate(&SourceProvenance::new(url, kind), store)
    }

    /// Evaluate one source.
    ///
    /// Returns a report for trusted and unknown-but-allowed sources. Anything
    /// that must stop the install is an `Err`.
    pub fn evaluate(
        &self,
        source: &SourceProvenance,
        store: &TrustStore,
    ) -> Result<TrustReport, TrustViolation> {
        let scheme = source.url.scheme().to_owned();
        if !matches!(scheme.as_str(), "https" | "http") {
            return Err(TrustViolation::UnsupportedScheme { scheme });
        }

        let host = normalized_url_host(&source.url).ok_or(TrustViolation::MissingHost)?;

        if !source.url.username().is_empty() || source.url.password().is_some() {
            return Err(TrustViolation::UserInfoNotAllowed);
        }

        let mut warnings = Vec::new();

        if scheme == "http" {
            let loopback_allowed = self.allow_loopback_http && is_loopback_host(&host);
            if self.require_https && !loopback_allowed {
                return Err(TrustViolation::InsecureScheme { scheme, host });
            }
            warnings.push(TrustWarning::PlainHttp { host: host.clone() });
        }

        if source.redirects > self.max_redirects {
            return Err(TrustViolation::TooManyRedirects {
                count: source.redirects,
                max: self.max_redirects,
            });
        }

        let allowlisted = self
            .allowed_hosts
            .iter()
            .filter_map(|entry| normalize_host(entry))
            .any(|allowed| allowed == host);

        let decision = if allowlisted {
            TrustDecision::Trusted
        } else if self.allow_unknown_hosts {
            warnings.push(TrustWarning::UnknownHost { host: host.clone() });
            TrustDecision::Unknown
        } else {
            return Err(TrustViolation::BlockedHost { host });
        };

        let signature = match (&source.signature, source.release_digest.as_deref()) {
            (Some(signature), Some(digest)) => {
                let digest = parse_digest(digest)?;
                let key_id = store.verify_digest(signature, &digest)?;
                SignatureStatus::Verified {
                    key_id: key_id.to_owned(),
                }
            }
            (Some(_), None) => return Err(TrustViolation::SignatureWithoutDigest),
            (None, _) => {
                if self.require_signature {
                    return Err(TrustViolation::MissingSignature);
                }
                if source.kind != SourceKind::Embedded {
                    warnings.push(TrustWarning::UnsignedRelease);
                }
                SignatureStatus::NotRequired
            }
        };

        Ok(TrustReport {
            host,
            scheme,
            kind: source.kind,
            decision,
            signature,
            warnings,
        })
    }
}

/// What the policy decided for one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustReport {
    /// Normalized host.
    pub host: String,
    /// URL scheme (`https`, or `http` for loopback).
    pub scheme: String,
    /// Source category.
    pub kind: SourceKind,
    /// Trusted or unknown-but-allowed.
    pub decision: TrustDecision,
    /// Signature outcome.
    pub signature: SignatureStatus,
    /// Everything worth showing to the user.
    pub warnings: Vec<TrustWarning>,
}

impl TrustReport {
    /// Host came from the allowlist.
    pub fn is_trusted(&self) -> bool {
        self.decision == TrustDecision::Trusted
    }

    /// Turn an unknown host into a hard error when the caller only wants
    /// allowlisted sources.
    pub fn require_trusted(self) -> Result<Self, SecurityError> {
        if self.is_trusted() {
            Ok(self)
        } else {
            Err(TrustViolation::BlockedHost { host: self.host }.into())
        }
    }
}

fn normalized_url_host(url: &Url) -> Option<String> {
    url.host_str().and_then(normalize_host)
}

/// Normalize a host-like string the same way the URL parser would.
///
/// Domains become lowercase punycode with no trailing dot; IPv4/IPv6 become
/// their canonical text (IPv6 keeps the brackets to match `host_str`).
fn normalize_host(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    match Host::parse(trimmed) {
        Ok(Host::Domain(domain)) => Some(domain.trim_end_matches('.').to_ascii_lowercase()),
        Ok(Host::Ipv4(address)) => Some(address.to_string()),
        Ok(Host::Ipv6(address)) => Some(format!("[{address}]")),
        // `Host::parse` wants IPv6 in brackets; accept the bare form too so an
        // allowlist entry can be written either way.
        Err(_) => trimmed
            .parse::<std::net::IpAddr>()
            .ok()
            .map(|address| match address {
                std::net::IpAddr::V4(address) => address.to_string(),
                std::net::IpAddr::V6(address) => format!("[{address}]"),
            }),
    }
}

fn is_loopback_host(host: &str) -> bool {
    launcher_utils::is_loopback_host(host)
}

fn parse_digest(value: &str) -> Result<[u8; 32], TrustViolation> {
    let trimmed = value.trim();
    if trimmed.len() != 64 {
        return Err(TrustViolation::MalformedDigest {
            value: trimmed.to_owned(),
        });
    }
    let bytes = hex::decode(trimmed).map_err(|_| TrustViolation::MalformedDigest {
        value: trimmed.to_owned(),
    })?;
    bytes
        .try_into()
        .map_err(|_| TrustViolation::MalformedDigest {
            value: trimmed.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::{SigningKey, TrustStore, release_digest_hex};

    fn policy(hosts: &[&str]) -> TrustPolicy {
        TrustPolicy {
            allowed_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
            ..TrustPolicy::default()
        }
    }

    fn provenance(url: &str) -> SourceProvenance {
        SourceProvenance::new(Url::parse(url).unwrap(), SourceKind::DirectHttp)
    }

    #[test]
    fn allowlisted_https_host_is_trusted() {
        let store = TrustStore::new();
        let report = policy(&["example.com"])
            .evaluate(&provenance("https://example.com/pack.zip"), &store)
            .unwrap();
        assert!(report.is_trusted());
        assert_eq!(report.host, "example.com");
        assert_eq!(report.scheme, "https");
    }

    #[test]
    fn host_matching_is_case_and_idn_aware() {
        let store = TrustStore::new();
        let report = policy(&["BÜCHER.de"])
            .evaluate(&provenance("https://BÜCHER.de/pack.zip"), &store)
            .unwrap();
        assert!(report.is_trusted());
        assert_eq!(report.host, "xn--bcher-kva.de");

        let report = policy(&["Example.COM"])
            .evaluate(&provenance("https://example.com./pack.zip"), &store)
            .unwrap();
        assert!(report.is_trusted());
    }

    #[test]
    fn unknown_host_is_blocked_by_default() {
        let store = TrustStore::new();
        let error = policy(&["example.com"])
            .evaluate(&provenance("https://evil.example/pack.zip"), &store)
            .unwrap_err();
        assert!(matches!(error, TrustViolation::BlockedHost { .. }));
    }

    #[test]
    fn unknown_host_is_reported_when_allowed() {
        let store = TrustStore::new();
        let policy = TrustPolicy {
            allow_unknown_hosts: true,
            ..TrustPolicy::default()
        };
        let report = policy
            .evaluate(&provenance("https://mirror.example/pack.zip"), &store)
            .unwrap();
        assert_eq!(report.decision, TrustDecision::Unknown);
        assert!(report.warnings.contains(&TrustWarning::UnknownHost {
            host: "mirror.example".to_owned()
        }));
        assert!(report.clone().require_trusted().is_err());
    }

    #[test]
    fn plain_http_is_rejected_for_public_hosts() {
        let store = TrustStore::new();
        let error = policy(&["example.com"])
            .evaluate(&provenance("http://example.com/pack.zip"), &store)
            .unwrap_err();
        assert!(matches!(error, TrustViolation::InsecureScheme { .. }));
    }

    #[test]
    fn production_policy_rejects_loopback_http() {
        let store = TrustStore::new();
        // a direct URL from hostile pack metadata must not reach a local service
        for url in [
            "http://localhost:8080/pack.zip",
            "http://127.0.0.1:8080/pack.zip",
            "http://[::1]:8080/pack.zip",
        ] {
            let error = policy(&["localhost", "127.0.0.1", "::1"])
                .evaluate(&provenance(url), &store)
                .unwrap_err();
            assert!(
                matches!(error, TrustViolation::InsecureScheme { .. }),
                "expected `{url}` to be rejected in production"
            );
        }
    }

    #[test]
    fn test_policy_accepts_loopback_http_when_enabled() {
        let store = TrustStore::new();
        let policy = TrustPolicy {
            allow_loopback_http: true,
            ..policy(&["localhost", "127.0.0.1", "::1"])
        };
        for url in [
            "http://localhost:8080/pack.zip",
            "http://127.0.0.1:8080/pack.zip",
            "http://[::1]:8080/pack.zip",
        ] {
            let report = policy.evaluate(&provenance(url), &store).unwrap();
            assert!(report.is_trusted(), "expected `{url}` to be allowed");
            assert!(
                report
                    .warnings
                    .iter()
                    .any(|warning| matches!(warning, TrustWarning::PlainHttp { .. }))
            );
        }
    }

    #[test]
    fn userinfo_is_rejected() {
        let store = TrustStore::new();
        for url in [
            "https://user:pass@example.com/pack.zip",
            "https://user@example.com/pack.zip",
            "https://:pass@example.com/pack.zip",
        ] {
            let error = policy(&["example.com"])
                .evaluate(&provenance(url), &store)
                .unwrap_err();
            assert!(
                matches!(error, TrustViolation::UserInfoNotAllowed),
                "expected `{url}` to be rejected"
            );
        }
    }

    #[test]
    fn unsupported_schemes_are_rejected() {
        let store = TrustStore::new();
        for url in ["ftp://example.com/pack.zip", "file:///tmp/pack.zip"] {
            let error = policy(&["example.com"])
                .evaluate(&provenance(url), &store)
                .unwrap_err();
            assert!(matches!(error, TrustViolation::UnsupportedScheme { .. }));
        }
    }

    #[test]
    fn redirect_budget_is_enforced() {
        let store = TrustStore::new();
        let policy = policy(&["example.com"]);
        let source = provenance("https://example.com/pack.zip").with_redirects(6);
        assert!(matches!(
            policy.evaluate(&source, &store),
            Err(TrustViolation::TooManyRedirects { count: 6, max: 5 })
        ));
    }

    #[test]
    fn signature_is_verified_against_the_store() {
        let signing = SigningKey::from_seed(&[7; 32]);
        let mut store = TrustStore::new();
        store.insert("release", signing.verifying_key()).unwrap();

        let payload = b"release payload";
        let signature = signing.sign_release("release", payload, 1_700_000_000);
        let source = provenance("https://example.com/pack.zip")
            .with_release_digest(release_digest_hex(payload))
            .with_signature(signature);

        let report = policy(&["example.com"]).evaluate(&source, &store).unwrap();
        assert_eq!(
            report.signature,
            SignatureStatus::Verified {
                key_id: "release".to_owned()
            }
        );
    }

    #[test]
    fn required_signature_must_be_present() {
        let store = TrustStore::new();
        let policy = TrustPolicy {
            require_signature: true,
            ..policy(&["example.com"])
        };
        let error = policy
            .evaluate(&provenance("https://example.com/pack.zip"), &store)
            .unwrap_err();
        assert!(matches!(error, TrustViolation::MissingSignature));
    }

    #[test]
    fn signature_without_digest_is_rejected() {
        let signing = SigningKey::from_seed(&[7; 32]);
        let mut store = TrustStore::new();
        store.insert("release", signing.verifying_key()).unwrap();
        let source = provenance("https://example.com/pack.zip")
            .with_signature(signing.sign_release("release", b"payload", 0));
        assert!(matches!(
            policy(&["example.com"]).evaluate(&source, &store),
            Err(TrustViolation::SignatureWithoutDigest)
        ));
    }

    #[test]
    fn malformed_digest_is_rejected() {
        let signing = SigningKey::from_seed(&[7; 32]);
        let mut store = TrustStore::new();
        store.insert("release", signing.verifying_key()).unwrap();
        let source = provenance("https://example.com/pack.zip")
            .with_release_digest("not-a-digest")
            .with_signature(signing.sign_release("release", b"payload", 0));
        assert!(matches!(
            policy(&["example.com"]).evaluate(&source, &store),
            Err(TrustViolation::MalformedDigest { .. })
        ));
    }

    #[test]
    fn invalid_url_is_typed() {
        let store = TrustStore::new();
        let error = policy(&["example.com"])
            .evaluate_str("not a url", SourceKind::Unknown, &store)
            .unwrap_err();
        assert!(matches!(error, TrustViolation::InvalidUrl { .. }));
    }
}
