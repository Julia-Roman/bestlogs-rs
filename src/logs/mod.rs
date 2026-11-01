pub mod channels;
pub mod health;
pub mod instance;
pub mod mirror;
pub mod namehistory;
pub mod recent_messages;
pub mod search;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A channel entry as returned by a justlog/rustlog instance's `/channels`.
///
/// The strings are `Arc`s so every instance listing a channel, and
/// `unique_channels`, can point at one copy (`reload.rs` interns them): one
/// instance lists nearly every known channel, so owned strings kept the whole
/// channel set in memory twice.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Channel {
    pub name: Arc<str>,
    #[serde(rename = "userID")]
    pub user_id: Arc<str>,
}

/// One entry of an instance's `/list` `availableLogs` array: a day (channel
/// logs) or a month (user logs).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AvailableLogDate {
    pub year: String,
    pub month: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Elapsed {
    pub ms: f64,
    pub s: f64,
}

impl Elapsed {
    pub fn since(start: std::time::Instant) -> Elapsed {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        Elapsed {
            ms: (ms * 100.0).round() / 100.0,
            s: (ms / 10.0).round() / 100.0,
        }
    }
}
