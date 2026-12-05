//! Remote description: URL + selector + where credentials come from.
//!
//! A [`RemoteUrl`] keeps two strings: the raw form handed to libgit2, and a
//! sanitized form used by `Display`, `Debug`, logs and errors. A URL with
//! `user:password@` or a signed query string never reaches a log because those
//! parts are not in the sanitized string at all.
//!
//! Credentials themselves are not stored here. [`AuthSource`] names a
//! [`CredentialId`] in the OS store (or an SSH agent identity); the value is
//! loaded on demand into [`LoadedCredentials`], whose `Debug` is redacted.

use std::fmt;
use std::path::{Path, PathBuf};

use credential_store::{CredentialId, CredentialStore, Secret};
use url::Url;

use crate::error::GitError;
use crate::read::CommitId;

/// Which ref in the remote we want.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefSelector {
    /// Whatever the remote HEAD points at.
    Default,
    /// A local branch name after clone (`main`, `release/1.0`).
    Branch(String),
    /// A tag name (`v1.2.0`).
    Tag(String),
    /// A full commit id.
    Commit(CommitId),
}

impl RefSelector {
    /// Validate and wrap a branch name.
    pub fn branch(name: impl Into<String>) -> Result<Self, GitError> {
        let name = name.into();
        validate_ref_name("refs/heads/", &name)?;
        Ok(Self::Branch(name))
    }

    /// Validate and wrap a tag name.
    pub fn tag(name: impl Into<String>) -> Result<Self, GitError> {
        let name = name.into();
        validate_ref_name("refs/tags/", &name)?;
        Ok(Self::Tag(name))
    }

    /// Wrap an already-validated commit id.
    pub fn commit(id: CommitId) -> Self {
        Self::Commit(id)
    }

    /// A short human label for logs and errors.
    pub fn describe(&self) -> String {
        match self {
            Self::Default => "HEAD".to_owned(),
            Self::Branch(name) => format!("branch `{name}`"),
            Self::Tag(name) => format!("tag `{name}`"),
            Self::Commit(id) => format!("commit {}", id.short()),
        }
    }
}

fn validate_ref_name(prefix: &str, name: &str) -> Result<(), GitError> {
    if name.is_empty() {
        return Err(GitError::Invalid {
            reason: "ref name is empty".to_owned(),
        });
    }
    if name.chars().any(char::is_control) {
        return Err(GitError::Invalid {
            reason: "ref name contains a control character".to_owned(),
        });
    }
    let full = format!("{prefix}{name}");
    if !git2::Reference::is_valid_name(&full) {
        return Err(GitError::Invalid {
            reason: format!("`{name}` is not a valid git ref name"),
        });
    }
    Ok(())
}

/// A remote URL with a safe rendering for logs.
///
/// Accepts `http(s)://`, `ssh://`, `git://`, `file://`, scp-like
/// `user@host:path` and absolute local paths. Anything with a query string or
/// userinfo is accepted for transport but stripped from [`std::fmt::Display`].
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RemoteUrl {
    raw: String,
    display: String,
}

impl RemoteUrl {
    /// Parse and sanitize a remote address.
    pub fn parse(value: &str) -> Result<Self, GitError> {
        if value.is_empty() {
            return Err(GitError::Invalid {
                reason: "remote URL is empty".to_owned(),
            });
        }
        if value.trim() != value {
            return Err(GitError::Invalid {
                reason: "remote URL has leading or trailing whitespace".to_owned(),
            });
        }
        if value.chars().any(char::is_control) {
            return Err(GitError::Invalid {
                reason: "remote URL contains a control character".to_owned(),
            });
        }

        if value.contains("://") {
            let parsed = Url::parse(value).map_err(|_| GitError::Invalid {
                reason: "remote URL is not a valid URL".to_owned(),
            })?;
            match parsed.scheme() {
                "http" | "https" | "ssh" | "git" | "file" => {}
                other => {
                    return Err(GitError::Invalid {
                        reason: format!("unsupported remote scheme `{other}`"),
                    });
                }
            }
            if parsed.scheme() != "file" && parsed.host_str().is_none() {
                return Err(GitError::Invalid {
                    reason: "remote URL has no host".to_owned(),
                });
            }
            return Ok(Self {
                raw: value.to_owned(),
                display: sanitize_url(&parsed),
            });
        }

        if looks_like_scp(value) {
            return Ok(Self {
                raw: value.to_owned(),
                display: sanitize_scp(value),
            });
        }

        if Path::new(value).is_absolute() {
            return Ok(Self {
                raw: value.to_owned(),
                display: value.to_owned(),
            });
        }

        Err(GitError::Invalid {
            reason: "remote is neither a supported URL nor an absolute path".to_owned(),
        })
    }

    /// The exact string passed to libgit2. Never log this directly.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The sanitized form safe for logs, errors and the UI.
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Last path segment, used to build a readable cache directory name.
    pub fn name_hint(&self) -> String {
        let without_query = self
            .display
            .split(['?', '#'])
            .next()
            .unwrap_or(&self.display);
        let trimmed = without_query.trim_end_matches(['/', '\\']);
        let last = trimmed
            .rsplit(['/', '\\', ':'])
            .next()
            .unwrap_or("repository");
        let last = last.strip_suffix(".git").unwrap_or(last);
        if last.is_empty() {
            "repository".to_owned()
        } else {
            last.to_owned()
        }
    }

    /// A local path when this is a `file://` URL or an absolute path.
    pub fn local_path(&self) -> Option<PathBuf> {
        if let Ok(url) = Url::parse(&self.raw)
            && url.scheme() == "file"
        {
            return url.to_file_path().ok();
        }
        let path = PathBuf::from(&self.raw);
        path.is_absolute().then_some(path)
    }
}

impl fmt::Display for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display)
    }
}

impl fmt::Debug for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RemoteUrl").field(&self.display).finish()
    }
}

fn sanitize_url(url: &Url) -> String {
    let mut safe = url.clone();
    let _ = safe.set_username("");
    let _ = safe.set_password(None);
    safe.set_query(None);
    safe.set_fragment(None);
    let mut text = safe.to_string();
    // `set_username("")` can leave a bare `@` behind on some url versions.
    if let Some(index) = text.find("://@") {
        text.replace_range(index + 3..index + 4, "");
    }
    text
}

fn looks_like_scp(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    if value[..colon].contains(['/', '\\']) {
        return false;
    }
    let host = value[..colon]
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(&value[..colon]);
    !host.is_empty() && !value[colon + 1..].is_empty()
}

fn sanitize_scp(value: &str) -> String {
    match value.split_once('@') {
        Some((_, rest)) => rest.to_owned(),
        None => value.to_owned(),
    }
}

/// Where a remote's credentials come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    /// Anonymous access. A private remote will fail with `AuthRequired`.
    None,
    /// HTTPS basic auth: a non-secret username plus a token in the credential store.
    Token {
        /// Usually the hosting username, `oauth2` or `x-access-token`.
        username: String,
        /// Key in the OS credential store.
        credential: CredentialId,
    },
    /// Let libgit2 ask the running SSH agent.
    SshAgent {
        /// SSH login name.
        username: String,
    },
}

impl AuthSource {
    /// HTTPS token auth.
    pub fn token(username: impl Into<String>, credential: CredentialId) -> Result<Self, GitError> {
        let username = username.into();
        validate_username(&username)?;
        Ok(Self::Token {
            username,
            credential,
        })
    }

    /// SSH agent auth.
    pub fn ssh_agent(username: impl Into<String>) -> Result<Self, GitError> {
        let username = username.into();
        validate_username(&username)?;
        Ok(Self::SshAgent { username })
    }
}

fn validate_username(username: &str) -> Result<(), GitError> {
    if username.is_empty() {
        return Err(GitError::Invalid {
            reason: "credential username is empty".to_owned(),
        });
    }
    if username.chars().any(|c| c.is_control() || c == ':') {
        return Err(GitError::Invalid {
            reason: "credential username contains a forbidden character".to_owned(),
        });
    }
    Ok(())
}

/// A remote plus the ref we want and how to authenticate.
#[derive(Debug, Clone)]
pub struct RemoteRef {
    /// Remote address.
    pub url: RemoteUrl,
    /// Branch, tag, commit or HEAD.
    pub selector: RefSelector,
    /// Credential source.
    pub auth: AuthSource,
}

impl RemoteRef {
    /// A remote pointing at its default branch, anonymously.
    pub fn new(url: impl AsRef<str>) -> Result<Self, GitError> {
        Ok(Self {
            url: RemoteUrl::parse(url.as_ref())?,
            selector: RefSelector::Default,
            auth: AuthSource::None,
        })
    }

    /// Replace the selector.
    pub fn with_selector(mut self, selector: RefSelector) -> Self {
        self.selector = selector;
        self
    }

    /// Replace the credential source.
    pub fn with_auth(mut self, auth: AuthSource) -> Self {
        self.auth = auth;
        self
    }

    /// Load the actual secret, if the source needs one.
    ///
    /// The returned value lives only as long as the operation; it is never
    /// serialized and its `Debug` prints `[REDACTED]`.
    pub async fn load_credentials(
        &self,
        store: &dyn CredentialStore,
    ) -> Result<LoadedCredentials, GitError> {
        match &self.auth {
            AuthSource::None => Ok(LoadedCredentials::none()),
            AuthSource::SshAgent { username } => Ok(LoadedCredentials::ssh_agent(username.clone())),
            AuthSource::Token {
                username,
                credential,
            } => {
                let secret = store.get(credential).await?;
                let Some(secret) = secret else {
                    return Err(GitError::AuthRequired {
                        remote: self.url.display().to_owned(),
                    });
                };
                if secret.is_empty() {
                    return Err(GitError::AuthRequired {
                        remote: self.url.display().to_owned(),
                    });
                }
                Ok(LoadedCredentials::user_pass(username.clone(), secret))
            }
        }
    }
}

/// A secret that has already left the credential store.
pub enum LoadedAuth {
    /// No credentials.
    None,
    /// HTTPS basic-auth password/token.
    UserPass(Secret),
    /// Ask the SSH agent.
    SshAgent,
}

/// Loaded credentials for one operation.
pub struct LoadedCredentials {
    username: Option<String>,
    auth: LoadedAuth,
}

impl LoadedCredentials {
    /// Anonymous.
    pub fn none() -> Self {
        Self {
            username: None,
            auth: LoadedAuth::None,
        }
    }

    /// HTTPS token.
    pub fn user_pass(username: impl Into<String>, secret: Secret) -> Self {
        Self {
            username: Some(username.into()),
            auth: LoadedAuth::UserPass(secret),
        }
    }

    /// SSH agent with a login name.
    pub fn ssh_agent(username: impl Into<String>) -> Self {
        Self {
            username: Some(username.into()),
            auth: LoadedAuth::SshAgent,
        }
    }

    /// The non-secret username, when the source has one.
    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    /// Whether any credential will be offered.
    pub fn is_anonymous(&self) -> bool {
        matches!(self.auth, LoadedAuth::None)
    }

    pub(crate) fn auth(&self) -> &LoadedAuth {
        &self.auth
    }

    /// Secret values that must be scrubbed from transport text.
    pub(crate) fn secrets(&self) -> Vec<&str> {
        match &self.auth {
            LoadedAuth::UserPass(secret) => vec![secret.expose()],
            LoadedAuth::None | LoadedAuth::SshAgent => Vec::new(),
        }
    }
}

impl fmt::Debug for LoadedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedCredentials")
            .field("username", &self.username)
            .field(
                "auth",
                &match self.auth {
                    LoadedAuth::None => "none",
                    LoadedAuth::UserPass(_) => "user_pass([REDACTED])",
                    LoadedAuth::SshAgent => "ssh_agent",
                },
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use credential_store::MemoryStore;

    #[test]
    fn https_userinfo_and_query_are_not_in_display() {
        let url = RemoteUrl::parse("https://alice:s3cr3t@example.com/team/pack.git?token=s3cr3t")
            .unwrap();
        assert_eq!(url.display(), "https://example.com/team/pack.git");
        assert!(!url.display().contains("alice"));
        assert!(!url.display().contains("s3cr3t"));
        assert!(url.raw().contains("s3cr3t"));
        assert_eq!(url.name_hint(), "pack");
    }

    #[test]
    fn scp_user_is_stripped_from_display() {
        let url = RemoteUrl::parse("git@github.com:bejiihiu/clyro-launcher.git").unwrap();
        assert_eq!(url.display(), "github.com:bejiihiu/clyro-launcher.git");
        assert_eq!(url.name_hint(), "clyro-launcher");
    }

    #[test]
    fn file_url_and_windows_path_are_local() {
        let file = RemoteUrl::parse("file:///C:/packs/demo.git").unwrap();
        assert!(file.local_path().is_some());
        let path = RemoteUrl::parse("C:\\packs\\demo.git");
        // a Windows path without a drive-relative colon isn't scp-like only on non-Windows
        assert!(path.is_err() || path.unwrap().local_path().is_some());
    }

    #[test]
    fn rejects_unknown_scheme_and_empty() {
        assert!(RemoteUrl::parse("ftp://example.com/x").is_err());
        assert!(RemoteUrl::parse("").is_err());
        assert!(RemoteUrl::parse("not a url").is_err());
    }

    #[test]
    fn ref_names_are_validated() {
        assert!(RefSelector::branch("main").is_ok());
        assert!(RefSelector::branch("..").is_err());
        assert!(RefSelector::tag("v1.2.0").is_ok());
        assert!(RefSelector::tag("bad tag").is_err());
    }

    #[test]
    fn loaded_credentials_debug_is_redacted() {
        let credentials = LoadedCredentials::user_pass("alice", Secret::new("s3cr3t-token"));
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("s3cr3t-token"));
        assert!(rendered.contains("[REDACTED]"));
        assert_eq!(credentials.secrets(), vec!["s3cr3t-token"]);
    }

    #[tokio::test]
    async fn missing_token_is_auth_required() {
        let store = MemoryStore::new();
        let id = CredentialId::oauth("github", "alice").unwrap();
        let remote = RemoteRef::new("https://example.com/pack.git")
            .unwrap()
            .with_auth(AuthSource::token("x-access-token", id).unwrap());
        let error = remote.load_credentials(&store).await.unwrap_err();
        assert_eq!(
            error.category(),
            crate::error::GitErrorCategory::AuthRequired
        );
    }
}
