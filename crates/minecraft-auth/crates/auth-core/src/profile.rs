//! Username rules shared by every provider.
//!
//! Minecraft is picky about names: 3–16 characters, ASCII letters, digits and underscore.
//! Both the offline provider and the facade validate against the same rules.

use std::fmt;

/// Shortest allowed username.
pub const USERNAME_MIN_LEN: usize = 3;
/// Longest allowed username.
pub const USERNAME_MAX_LEN: usize = 16;

/// Returned by [`validate_username`] when a name breaks the rules.
///
/// The inner string is a human-readable explanation, safe to show in a UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidUsername(pub String);

impl fmt::Display for InvalidUsername {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidUsername {}

/// Checks that `username` is a valid Minecraft name: 3–16 characters, ASCII only,
/// letters (`A-Z`, `a-z`), digits (`0-9`) and underscore.
///
/// ```
/// # use auth_core::validate_username;
/// assert!(validate_username("Steve").is_ok());
/// assert!(validate_username("ab").is_err());
/// assert!(validate_username("bad name").is_err());
/// ```
pub fn validate_username(username: &str) -> Result<(), InvalidUsername> {
    let length = username.len();
    if !(USERNAME_MIN_LEN..=USERNAME_MAX_LEN).contains(&length) {
        return Err(InvalidUsername(format!(
            "username must be {USERNAME_MIN_LEN}-{USERNAME_MAX_LEN} characters long"
        )));
    }

    if !username
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(InvalidUsername(
            "username may only contain ASCII letters, digits and underscores".to_owned(),
        ));
    }

    Ok(())
}

/// Cleans up user input before validation: trims surrounding whitespace and cuts the
/// result to [`USERNAME_MAX_LEN`] chars.
///
/// It does not make an invalid name valid — call [`validate_username`] afterwards.
pub fn sanitize_username(username: &str) -> String {
    username.trim().chars().take(USERNAME_MAX_LEN).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_boundary_lengths() {
        assert!(validate_username("abc").is_ok());
        assert!(validate_username("abcd").is_ok());
        assert!(validate_username("abcdefghijklmnop").is_ok());
    }

    #[test]
    fn rejects_out_of_range_lengths() {
        assert!(validate_username("ab").is_err());
        assert!(validate_username("abcdefghijklmnopq").is_err());
        assert!(validate_username("").is_err());
    }

    #[test]
    fn rejects_non_ascii() {
        assert!(validate_username("Кирилл").is_err());
        assert!(validate_username("steve🚀").is_err());
        assert!(validate_username("café").is_err());
    }

    #[test]
    fn rejects_invalid_symbols() {
        assert!(validate_username("bad name").is_err());
        assert!(validate_username("dash-name").is_err());
        assert!(validate_username("dot.name").is_err());
        assert!(validate_username("under_score").is_ok());
    }

    #[test]
    fn sanitize_trims_and_truncates() {
        assert_eq!(sanitize_username("  Steve  "), "Steve");
        assert_eq!(
            sanitize_username("abcdefghijklmnopqrstuvwxyz"),
            "abcdefghijklmnop"
        );
        assert_eq!(sanitize_username("   "), "");
    }

    #[test]
    fn invalid_username_message_is_human() {
        let err = validate_username("ab").unwrap_err();
        assert!(err.to_string().contains("3-16"));
    }
}
