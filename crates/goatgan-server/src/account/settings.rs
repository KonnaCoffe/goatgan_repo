//! The `security` and `email` parts of `goatgan.yaml`.
//!
//! Unknown keys are refused: a misspelled password rule would otherwise be
//! silently off.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SecurityConfig {
    pub password_rules: PasswordRules,
    /// How the server makes the first administrator.
    pub first_admin: FirstAdminMode,
}

/// `security.firstAdmin`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FirstAdminMode {
    /// The console's first screen asks for the administrator's name and
    /// password, with the one-time setup code from `<data>/setup.code`.
    #[default]
    Setup,
    /// The first start creates `admin` and writes a generated password to
    /// `<data>/admin.password`. Meant for unattended installs.
    Generate,
}

/// What a new password must satisfy, wherever it is set. By default only the
/// length is required.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PasswordRules {
    /// Characters, not bytes.
    pub min_length: usize,
    pub require_uppercase: bool,
    pub require_lowercase: bool,
    pub require_number: bool,
    /// An ASCII punctuation character.
    pub require_symbol: bool,
}

impl Default for PasswordRules {
    fn default() -> Self {
        Self {
            min_length: 8,
            require_uppercase: false,
            require_lowercase: false,
            require_number: false,
            require_symbol: false,
        }
    }
}

impl PasswordRules {
    /// `Err` says everything the password lacks.
    pub fn check(&self, password: &str) -> Result<(), String> {
        let has = |f: fn(&char) -> bool| password.chars().any(|c| f(&c));
        let missing: Vec<&str> = [
            (
                self.require_uppercase,
                has(|c| c.is_uppercase()),
                "an uppercase letter",
            ),
            (
                self.require_lowercase,
                has(|c| c.is_lowercase()),
                "a lowercase letter",
            ),
            (self.require_number, has(|c| c.is_numeric()), "a number"),
            (
                self.require_symbol,
                has(char::is_ascii_punctuation),
                "a symbol",
            ),
        ]
        .into_iter()
        .filter(|(required, present, _)| *required && !present)
        .map(|(_, _, what)| what)
        .collect();
        let short = password.chars().count() < self.min_length;
        let length = format!("be at least {} characters", self.min_length);
        let contain = format!("contain {}", missing.join(", "));
        match (short, missing.is_empty()) {
            (false, true) => Ok(()),
            (true, true) => Err(format!("password must {length}")),
            (false, false) => Err(format!("password must {contain}")),
            (true, false) => Err(format!("password must {length} and {contain}")),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    /// Plain connection upgraded with `STARTTLS`, which the server must offer.
    #[default]
    Starttls,
    /// TLS from the first byte.
    Tls,
    /// No encryption, for a relay on a trusted network.
    None,
}

/// The SMTP server password reset mail goes through.
#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct EmailConfig {
    pub host: String,
    /// Default: 587 (starttls), 465 (tls), 25 (none).
    pub port: Option<u16>,
    pub encryption: Encryption,
    /// Empty: no authentication.
    pub username: String,
    pub password: String,
    /// `Goatgan Repo <goatgan@example.com>` or just the address.
    pub from: String,
    pub reply_to: String,
}

impl fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("encryption", &self.encryption)
            .field("username", &self.username)
            .field("from", &self.from)
            .field("reply_to", &self.reply_to)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_rules_only_count_characters() {
        let r = PasswordRules::default();
        assert!(r.check("abcdefgh").is_ok());
        assert!(r.check("가나다라마바사아").is_ok());
        assert_eq!(
            r.check("가나다라").unwrap_err(),
            "password must be at least 8 characters"
        );
    }

    #[test]
    fn every_missing_kind_is_named() {
        let r: PasswordRules = serde_yaml::from_str(
            "{ minLength: 10, requireUppercase: true, requireLowercase: true, requireNumber: true, requireSymbol: true }",
        )
        .unwrap();
        assert!(r.check("Abcdefg-12").is_ok());
        assert_eq!(
            r.check("abc").unwrap_err(),
            "password must be at least 10 characters and contain an uppercase letter, a number, a symbol"
        );
        assert_eq!(
            r.check("ABCDEFGH-12").unwrap_err(),
            "password must contain a lowercase letter"
        );
    }

    #[test]
    fn misspelled_keys_are_refused() {
        assert!(serde_yaml::from_str::<SecurityConfig>("{ passwordRule: {} }").is_err());
        assert!(serde_yaml::from_str::<PasswordRules>("{ minLen: 20 }").is_err());
        assert!(serde_yaml::from_str::<EmailConfig>("{ hots: x }").is_err());
    }

    #[test]
    fn debug_hides_the_smtp_password() {
        let c = EmailConfig {
            password: "hunter2".into(),
            ..Default::default()
        };
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
