use std::borrow::Cow;

use crate::util::{self, NameRef};

/// Which chat platform a lookup is about. Kick's routes are Twitch's under
/// `/kick`, here and on the instances that carry Kick logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Twitch,
    Kick,
}

impl Platform {
    pub const ALL: [Platform; 2] = [Platform::Twitch, Platform::Kick];

    /// The path prefix of this platform's routes.
    pub fn path(self) -> &'static str {
        match self {
            Platform::Twitch => "",
            Platform::Kick => "/kick",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Platform::Twitch => "twitch",
            Platform::Kick => "kick",
        }
    }

    /// The key `logs/health.rs` tracks a host's routes for this platform
    /// under. Kick's get their own: they answer at their own pace, and
    /// timing them against Twitch's would time them out, then trip the
    /// breaker for both.
    pub fn health_key(self, host: &str) -> Cow<'_, str> {
        match self {
            Platform::Twitch => Cow::Borrowed(host),
            Platform::Kick => Cow::Owned(format!("{host}/kick")),
        }
    }

    /// The logins a Kick login may be filed under, the given one first. Kick
    /// has turned a username's `_` into `-` for its slug since, but older
    /// channels and users kept theirs, and people type either.
    pub fn spellings(self, login: &str) -> Vec<String> {
        let mut out = vec![login.to_string()];
        if self == Platform::Kick {
            for spelling in [login.replace('_', "-"), login.replace('-', "_")] {
                if !out.contains(&spelling) {
                    out.push(spelling);
                }
            }
        }
        out
    }

    /// Validates an already-normalized channel or user reference: `id:` and
    /// digits, or a login. Kick slugs keep the `-` a username's `_` turns
    /// into, and run well past Twitch's 25 characters.
    pub fn parse_name(self, input: &str) -> Option<NameRef> {
        if let Some(id) = input.strip_prefix("id:") {
            return util::is_numeric(id).then(|| NameRef::Id(id.to_string()));
        }
        let (max_len, dash) = match self {
            Platform::Twitch => (25, false),
            Platform::Kick => (100, true),
        };
        let bytes = input.as_bytes();
        let valid = bytes.len() <= max_len
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || (dash && b == b'-'));
        valid.then(|| NameRef::Login(input.to_ascii_lowercase()))
    }
}
