use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use crate::util;

/// Kick slugs keep the `-` a username's `_` turns into, and run well past
/// Twitch's 25 characters.
static KICK_USER_CHAN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9][a-z0-9_-]{0,99}$|^id:([0-9]+)$").unwrap());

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

    pub fn is_user_or_channel(self, input: &str) -> bool {
        match self {
            Platform::Twitch => util::is_user_or_channel(input),
            Platform::Kick => KICK_USER_CHAN_REGEX.is_match(input),
        }
    }
}
