use std::fmt;

use axum::http::StatusCode;
use serde::{Deserialize, Deserializer, Serializer};

/// A channel or user as a request names it: by login, or as `id:{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NameRef {
    Login(String),
    Id(String),
}

impl NameRef {
    /// The login or the bare id.
    pub fn value(&self) -> &str {
        match self {
            NameRef::Login(login) => login,
            NameRef::Id(id) => id,
        }
    }
}

/// The original's spelling, which links and error messages repeat back.
impl fmt::Display for NameRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameRef::Login(login) => f.write_str(login),
            NameRef::Id(id) => write!(f, "id:{id}"),
        }
    }
}

/// Validates an already-normalized channel or user reference: `id:` and
/// digits, or a Twitch login.
pub fn parse_name(input: &str) -> Option<NameRef> {
    if let Some(id) = input.strip_prefix("id:") {
        return is_numeric(id).then(|| NameRef::Id(id.to_string()));
    }
    let bytes = input.as_bytes();
    let valid = bytes.len() <= 25
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then(|| NameRef::Login(input.to_ascii_lowercase()))
}

pub fn is_numeric(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Query flags count as set only when they are `true`, case aside, as in the
/// original.
pub fn deserialize_flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.is_some_and(|value| value.eq_ignore_ascii_case("true")))
}

pub fn serialize_status<S: Serializer>(
    status: &StatusCode,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_u16(status.as_u16())
}

/// Path/query params reaching here are already percent-decoded by axum's
/// extractors, so this only needs to mirror the character stripping +
/// lowercasing half of the original `formatUsername`.
pub fn format_username(input: &str) -> String {
    input
        .chars()
        .filter(|c| !matches!(c, '@' | '#' | ','))
        .collect::<String>()
        .to_lowercase()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Matches JS `Date.prototype.toUTCString()`, e.g. "Thu, 01 Jan 1970 00:00:00 GMT".
pub fn to_utc_string(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}
