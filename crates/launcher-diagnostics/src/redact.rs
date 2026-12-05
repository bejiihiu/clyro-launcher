//! Secret and private-path scrubbing shared by logs, crash reports and bundle export.
//!
//! The redactor is deliberately conservative: it rewrites anything that looks like a
//! credential rather than trying to prove that a value is not one. It never decrypts,
//! decodes or evaluates input, so it is safe to call on hostile log lines.
//!
//! # What it catches
//!
//! - `Authorization`/`Cookie`/`Set-Cookie` header lines
//! - `token=`, `api_key:`, `client_secret=`, `password=` style pairs (JSON, TOML, URLs)
//! - `Bearer` credentials, JWTs and common provider token prefixes
//! - URL userinfo (`https://user:pass@host/...`)
//! - sensitive URL query parameters (OAuth codes/tokens, AWS presigned URLs, signatures)
//! - configured private path roots (the data root and the user's home directory)
//!
//! # Example
//!
//! ```
//! use launcher_diagnostics::redact::Redactor;
//!
//! let redactor = Redactor::new()?;
//! let line = r#"GET https://cdn.example.com/a.jar?token=abc123 Authorization: Bearer eyJhbGciOi.eyJzdWIi.c2ln"#;
//! let clean = redactor.redact(line);
//! assert!(!clean.contains("abc123"));
//! assert!(!clean.contains("eyJhbGciOi"));
//! # Ok::<(), launcher_diagnostics::DiagnosticsError>(())
//! ```

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use crate::error::DiagnosticsError;

/// Text written in place of a credential.
pub const REDACTED: &str = "[REDACTED]";

/// Text written in place of a JWT.
pub const REDACTED_JWT: &str = "[REDACTED_JWT]";

/// Text written in place of a provider-prefixed token.
pub const REDACTED_TOKEN: &str = "[REDACTED_TOKEN]";

/// Label used for the user's home directory when no explicit label is given.
pub const HOME_LABEL: &str = "<home>";

/// Label used for the launcher data root when no explicit label is given.
pub const DATA_LABEL: &str = "<data>";

const HEADER_PATTERN: &str =
    r"(?i)\b(authorization|proxy-authorization|cookie|set-cookie|x-api-key)\s*:\s*[^\r\n]+";
const KEY_VALUE_PATTERN: &str = r#"(?i)\b(api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|session[_-]?token|client[_-]?secret|client[_-]?id|password|passwd|secret|token)\b\s*[:=]\s*("[^"]*"|'[^']*'|[^\s,;&]+)"#;
const JSON_PAIR_PATTERN: &str = r#"(?i)("(?:api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|session[_-]?token|client[_-]?secret|client[_-]?id|password|passwd|secret|token)"\s*:\s*)"(?:[^"\\]|\\.)*""#;
const BEARER_PATTERN: &str = r"(?i)\bBearer\s+[A-Za-z0-9\-._~+/]+=*";
const USERINFO_PATTERN: &str = r"(?i)\b([a-z][a-z0-9+.-]*://)([^/\s@]+)@";
const QUERY_PATTERN: &str = r"(?i)([?&](?:access_token|refresh_token|id_token|token|api_key|apikey|key|secret|password|client_secret|client_id|sig|signature|code|x-amz-signature|x-amz-credential|x-amz-security-token)=)[^&#\s]+";
const JWT_PATTERN: &str = r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b";
const PREFIXED_TOKEN_PATTERN: &str = r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abposr]-[A-Za-z0-9-]{10,}|sk-[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b";

/// A private directory replaced in every rendered path.
#[derive(Debug, Clone)]
struct PathRoot {
    display: Vec<String>,
    replacement: &'static str,
}

impl PathRoot {
    fn new(path: &Path, replacement: &'static str) -> Self {
        let raw = path.to_string_lossy().into_owned();
        let mut display = vec![raw.clone()];
        let slashed = raw.replace('\\', "/");
        if slashed != raw {
            display.push(slashed);
        }
        // only keep the longest occurrence unique; duplicates are harmless but noisy
        display.sort();
        display.dedup();
        display.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self {
            display,
            replacement,
        }
    }
}

/// Compiled scrubbing rules plus the private roots to collapse.
///
/// Construction compiles the regular expressions once; redaction is then a pure
/// string transformation and can run on a logging thread or a bundle worker.
#[derive(Debug, Clone)]
pub struct Redactor {
    header: Regex,
    key_value: Regex,
    json_pair: Regex,
    bearer: Regex,
    userinfo: Regex,
    query: Regex,
    jwt: Regex,
    prefixed_token: Regex,
    paths: Vec<PathRoot>,
}

impl Redactor {
    /// Compile the default rule set with no private path roots.
    pub fn new() -> Result<Self, DiagnosticsError> {
        Ok(Self {
            header: compile("header", HEADER_PATTERN)?,
            key_value: compile("key/value", KEY_VALUE_PATTERN)?,
            json_pair: compile("json pair", JSON_PAIR_PATTERN)?,
            bearer: compile("bearer", BEARER_PATTERN)?,
            userinfo: compile("url userinfo", USERINFO_PATTERN)?,
            query: compile("url query", QUERY_PATTERN)?,
            jwt: compile("jwt", JWT_PATTERN)?,
            prefixed_token: compile("token prefix", PREFIXED_TOKEN_PATTERN)?,
            paths: Vec::new(),
        })
    }

    /// Add a private directory that gets replaced by `replacement` in text and paths.
    ///
    /// The longest matching root wins because roots are sorted by length.
    #[must_use]
    pub fn with_private_path(mut self, path: impl AsRef<Path>, replacement: &'static str) -> Self {
        let path = path.as_ref();
        if !path.as_os_str().is_empty() {
            self.paths.push(PathRoot::new(path, replacement));
            self.paths
                .sort_by_key(|root| std::cmp::Reverse(root.display.first().map_or(0, String::len)));
        }
        self
    }

    /// Replace the user's home directory with [`HOME_LABEL`].
    ///
    /// Reads `USERPROFILE` on Windows and `HOME` elsewhere; both are optional, so this
    /// is a no-op when the environment does not expose one.
    #[must_use]
    pub fn with_home(self) -> Self {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);
        match home {
            Some(home) => self.with_private_path(home, HOME_LABEL),
            None => self,
        }
    }

    /// True when the redactor has at least one private path root.
    pub fn has_private_paths(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Scrub one string. The output has the same shape and is safe to log or bundle.
    pub fn redact(&self, text: &str) -> String {
        let mut output = text.to_owned();
        for root in &self.paths {
            for display in &root.display {
                if output.contains(display.as_str()) {
                    output = output.replace(display.as_str(), root.replacement);
                }
            }
        }
        output = self
            .header
            .replace_all(&output, "$1: [REDACTED]")
            .into_owned();
        output = self
            .json_pair
            .replace_all(&output, "$1\"[REDACTED]\"")
            .into_owned();
        output = self
            .key_value
            .replace_all(&output, "$1=[REDACTED]")
            .into_owned();
        output = self
            .bearer
            .replace_all(&output, "Bearer [REDACTED]")
            .into_owned();
        output = self
            .userinfo
            .replace_all(&output, "$1[REDACTED]@")
            .into_owned();
        output = self.query.replace_all(&output, "$1[REDACTED]").into_owned();
        output = self.jwt.replace_all(&output, REDACTED_JWT).into_owned();
        output = self
            .prefixed_token
            .replace_all(&output, REDACTED_TOKEN)
            .into_owned();
        output
    }

    /// Render a path with private roots collapsed. Never returns the raw path.
    pub fn redact_path(&self, path: &Path) -> String {
        self.redact(&path.to_string_lossy())
    }

    /// Scrub every string in a JSON document and blank values under sensitive keys.
    ///
    /// Objects and arrays under a sensitive key are replaced by a single redaction
    /// marker so a token stored as a nested object cannot slip through.
    pub fn redact_json(&self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, entry) in map.iter_mut() {
                    if is_sensitive_key(key) {
                        *entry = Value::String(REDACTED.to_owned());
                        continue;
                    }
                    self.redact_json(entry);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json(item);
                }
            }
            Value::String(text) => {
                let clean = self.redact(text);
                if clean != *text {
                    *text = clean;
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Clone the JSON, scrub it and return the cleaned value.
    pub fn redacted_json(&self, value: &Value) -> Value {
        let mut clean = value.clone();
        self.redact_json(&mut clean);
        clean
    }
}

fn compile(what: &'static str, pattern: &str) -> Result<Regex, DiagnosticsError> {
    Regex::new(pattern).map_err(|error| DiagnosticsError::Logging {
        reason: format!("could not compile the {what} redaction rule: {error}"),
    })
}

/// Keys whose values must never leave the process.
fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|character| *character != '-' && *character != '_')
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "authorization"
            | "proxyauthorization"
            | "cookie"
            | "setcookie"
            | "xapikey"
            | "apikey"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "sessiontoken"
            | "clientsecret"
            | "password"
            | "passwd"
            | "secret"
            | "token"
            | "privatekey"
            | "authtoken"
            | "bearer"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redactor() -> Redactor {
        Redactor::new().expect("redactor")
    }

    #[test]
    fn redacts_header_values() {
        let clean = redactor().redact(
            "request headers Authorization: Bearer abc.def.ghi Cookie: session=deadbeef; theme=dark",
        );
        assert!(!clean.contains("abc.def.ghi"));
        assert!(!clean.contains("deadbeef"));
        assert!(clean.contains("Authorization: [REDACTED]"));
    }

    #[test]
    fn redacts_tokens_in_urls() {
        let clean = redactor().redact(
            "GET https://user:hunter2@cdn.example.com/file.jar?access_token=abc123&x=1 and https://api.example.com/v1?api_key=key-9",
        );
        assert!(!clean.contains("hunter2"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("key-9"));
        assert!(clean.contains("https://[REDACTED]@cdn.example.com/file.jar"));
        assert!(clean.contains("access_token=[REDACTED]"));
    }

    #[test]
    fn redacts_json_pairs_and_bearer() {
        let clean = redactor()
            .redact(r#"{"access_token":"secret-value","note":"Bearer abcdef","password": "p@ss"}"#);
        assert!(!clean.contains("secret-value"));
        assert!(!clean.contains("abcdef"));
        assert!(!clean.contains("p@ss"));
        assert!(clean.contains("\"access_token\":\"[REDACTED]\""));
        assert!(clean.contains("Bearer [REDACTED]"));
    }

    #[test]
    fn redacts_jwt_and_provider_prefixes() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let clean = redactor().redact(&format!(
            "token {jwt} github ghp_abcdefghijklmnopqrstuvwxyz0123456789"
        ));
        assert!(!clean.contains(jwt));
        assert!(!clean.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(clean.contains(REDACTED_JWT));
        assert!(clean.contains(REDACTED_TOKEN));
    }

    #[test]
    fn json_redaction_keeps_non_secret_keys() {
        let mut value = json!({
            "server": {"host": "example.com", "port": 25565},
            "auth": {"access_token": "abc", "xuid": "42"},
            "note": "path /home/player/.minecraft"
        });
        let with_path = redactor().with_private_path("/home/player", HOME_LABEL);
        with_path.redact_json(&mut value);
        assert_eq!(value["server"]["host"], "example.com");
        assert_eq!(value["auth"]["access_token"], REDACTED);
        assert_eq!(value["auth"]["xuid"], "42");
        assert!(value["note"].as_str().expect("string").contains(HOME_LABEL));
    }

    #[test]
    fn private_paths_collapse_both_separators() {
        let redactor =
            redactor().with_private_path(r"C:\Users\player\AppData\Roaming\Clyro", DATA_LABEL);
        let clean =
            redactor.redact(r"wrote C:\Users\player\AppData\Roaming\Clyro\logs\launcher.log");
        assert!(!clean.contains("player"));
        assert!(clean.contains(DATA_LABEL));
        let slashed =
            redactor.redact("wrote C:/Users/player/AppData/Roaming/Clyro/logs/launcher.log");
        assert!(!slashed.contains("player"));
        assert!(slashed.contains(DATA_LABEL));
    }

    #[test]
    fn plain_text_is_unchanged() {
        let text = "downloaded 3 files from https://cdn.example.com in 1.2s";
        assert_eq!(redactor().redact(text), text);
    }
}
