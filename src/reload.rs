use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;
use tracing::{error, info};

use crate::http_client;
use crate::logs::Channel;
use crate::logs::channels::InstanceChannels;
use crate::platform::Platform;
use crate::state::AppState;

pub const RELOAD_INTERVAL: Duration = Duration::from_secs(60 * 60);
const DOWN_RECHECK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
struct ChannelsResponse {
    #[serde(default)]
    channels: Vec<Channel>,
}

/// Port of `Utils.loadInstanceChannels`: refreshes each justlog/rustlog
/// instance's channel list. With `only_error` set, only instances currently
/// flagged down are rechecked, and the shared "last updated" state / derived
/// caches are left untouched (matching the original's error-recheck pass).
pub async fn load_instance_channels(
    state: &Arc<AppState>,
    platform: Platform,
    only_error: bool,
    timeout: Duration,
) {
    let caches = state.caches_of(platform);
    let tag = match platform {
        Platform::Twitch => "Logs",
        Platform::Kick => "Kick logs",
    };
    let instances: Vec<String> = if only_error {
        state
            .instances(platform)
            .filter(|key| {
                caches
                    .instance_channels
                    .get(*key)
                    .map(|entry| entry.is_empty())
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    } else {
        state.instances(platform).cloned().collect()
    };

    if instances.is_empty() {
        if !only_error && platform == Platform::Twitch {
            info!("[{tag}] No instances found");
        }
        return;
    }

    let mut working = 0usize;
    let mut pending: FuturesUnordered<_> = instances
        .iter()
        .map(|key| {
            let state = state.clone();
            let key = key.clone();
            async move {
                let host = state.instance_host(&key);
                let result = state
                    .http
                    .get(format!("https://{host}{}/channels", platform.path()))
                    .timeout(timeout)
                    .send()
                    .await;

                let outcome = async {
                    let response = result?.error_for_status()?;
                    let body: ChannelsResponse = response.json().await?;
                    if body.channels.is_empty() {
                        anyhow::bail!("No channels found");
                    }
                    Ok::<_, anyhow::Error>(body.channels)
                }
                .await;

                (key, outcome)
            }
        })
        .collect();

    // Applied as each one arrives, so one slow instance doesn't hold back
    // every other instance's list for the length of its download.
    while let Some((key, outcome)) = pending.next().await {
        match outcome {
            Ok(mut channels) => {
                for channel in &mut channels {
                    intern(&caches.unique_channels, channel);
                }
                if !only_error {
                    info!("[{key}] Loaded {} channels", channels.len());
                }
                working += 1;
                caches
                    .instance_channels
                    .insert(key, InstanceChannels::new(channels));
            }
            Err(err) => {
                if !only_error {
                    error!("[{key}] Failed loading channels: {err}");
                }
                // A list that failed to refresh stays in use: a slow or
                // briefly unreachable instance usually still serves lookups,
                // and one that is really down is handled by the breaker in
                // `logs/health.rs`.
                caches
                    .instance_channels
                    .entry(key)
                    .or_insert_with(InstanceChannels::empty);
            }
        }
    }

    // A recheck that brought an instance back adds channels too, so the
    // index is rebuilt for those as well rather than staying an hour stale.
    // Sorting the whole channel set is long enough to stall a request
    // worker, so it goes on a blocking thread.
    if !only_error || working > 0 {
        let index = {
            let state = state.clone();
            tokio::task::spawn_blocking(move || state.caches_of(platform).rebuild_search_index())
                .await
        };

        match index {
            Ok(index) if !only_error => info!(
                "[{tag}] Search index: {} channels, {:.1} MB",
                index.len(),
                index.footprint_bytes() as f64 / (1024.0 * 1024.0)
            ),
            Ok(_) => {}
            Err(err) => error!("[{tag}] Failed rebuilding the search index: {err}"),
        }
    }

    if !only_error {
        if platform == Platform::Twitch {
            state.mark_updated();
        }
        caches.clear_derived();
        info!(
            "[{tag}] Loaded {} unique channels from {}/{} instances",
            caches.unique_channels.len(),
            working,
            caches.instance_channels.len()
        );
    }
}

/// Points `channel` at the strings `unique` already holds for it, so every
/// instance listing a channel shares one copy, or records it there when it is
/// new or has been renamed.
fn intern(unique: &DashMap<Arc<str>, Channel>, channel: &mut Channel) {
    match unique.entry(channel.user_id.clone()) {
        Entry::Occupied(entry) if entry.get().name == channel.name => {
            *channel = entry.get().clone();
        }
        Entry::Occupied(mut entry) => {
            entry.insert(channel.clone());
        }
        Entry::Vacant(entry) => {
            entry.insert(channel.clone());
        }
    }
}

/// Spawns the two background refresh loops, matching
/// `loopLoadInstanceChannels` (full reload, 1h) and `loopErrorInstanceChannels`
/// (down-instance recheck, 1m). The caller does not await these — the server
/// starts accepting connections immediately while channels load in the
/// background, same as the original.
pub fn spawn_loops(state: Arc<AppState>) {
    for platform in Platform::ALL {
        spawn_loop(state.clone(), platform, false, RELOAD_INTERVAL);
        spawn_loop(state.clone(), platform, true, DOWN_RECHECK_INTERVAL);
    }
}

fn spawn_loop(state: Arc<AppState>, platform: Platform, only_error: bool, period: Duration) {
    tokio::spawn(async move {
        load_instance_channels(&state, platform, only_error, http_client::CHANNELS_TIMEOUT).await;
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            interval.tick().await;
            load_instance_channels(&state, platform, only_error, http_client::CHANNELS_TIMEOUT)
                .await;
        }
    });
}
