use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::logs::search;
use crate::platform::Platform;
use crate::reload::RELOAD_INTERVAL;
use crate::state::AppState;
use crate::twitch::get_info;
use crate::util::NameRef;

pub async fn meta(State(state): State<Arc<AppState>>) -> Response {
    let umami = state
        .config
        .umami_stats
        .as_ref()
        .filter(|u| !u.id.is_empty())
        .map(|u| json!({ "url": u.url, "id": u.id }));

    Json(json!({
        "version": state.version,
        "commit": state.commit,
        "instances": state.config.justlogs_instances.keys().collect::<Vec<_>>(),
        "kickInstances": state.instances(Platform::Kick).collect::<Vec<_>>(),
        "umami": umami,
    }))
    .into_response()
}

pub async fn contact(State(state): State<Arc<AppState>>) -> Response {
    let creator = match get_info(&state, &NameRef::Login("zonianmidian".to_string())).await {
        Ok(info) => {
            json!({ "name": info.name, "login": info.login, "avatar": info.avatar, "id": info.id })
        }
        Err(_) => {
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                "Failed to resolve creator info",
            )
                .into_response();
        }
    };

    Json(json!({ "creator": creator })).into_response()
}

pub async fn status(State(state): State<Arc<AppState>>) -> Response {
    let instances: serde_json::Map<String, serde_json::Value> = state
        .config
        .justlogs_instances
        .iter()
        .map(|(key, meta)| {
            let channels = state
                .caches
                .instance_channels
                .get(key)
                .map_or(0, |entry| entry.len());
            let mut instance =
                json!({ "maintainer": meta.maintainer, "channels": channels, "up": channels > 0 });
            if meta.kick {
                instance["kickChannels"] = json!(
                    state
                        .kick
                        .instance_channels
                        .get(key)
                        .map_or(0, |entry| entry.len())
                );
            }
            (key.clone(), instance)
        })
        .collect();

    Json(json!({
        "instances": instances,
        "lastUpdate": state.last_updated_ms(),
        "nextUpdate": RELOAD_INTERVAL.as_millis() as u64,
        "uptime": state.started_at_ms,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    /// `kick` searches Kick's channels and `all` both platforms', each
    /// result then naming its own. Absent, it is Twitch's alone, in the
    /// shape the route always had.
    platform: Option<String>,
}

/// One list out of each platform's results: a login that is the query
/// itself first, then the two in turn, each in its own order. Ranking them
/// against each other by length would leave Kick, with a tenth of Twitch's
/// channels, out of most lists.
fn merge_platforms(
    query: &str,
    results: Vec<(Platform, Vec<crate::logs::Channel>)>,
) -> Vec<serde_json::Value> {
    let mut merged: Vec<(bool, usize, Platform, crate::logs::Channel)> = results
        .into_iter()
        .flat_map(|(platform, channels)| {
            channels
                .into_iter()
                .enumerate()
                .map(move |(place, channel)| (&*channel.name != query, place, platform, channel))
        })
        .collect();
    merged.sort_by_key(|&(inexact, place, _, _)| (inexact, place));
    merged.truncate(search::MAX_RESULTS);
    merged
        .into_iter()
        .map(|(_, _, platform, channel)| {
            json!({ "name": channel.name, "userID": channel.user_id, "platform": platform.name() })
        })
        .collect()
}

fn bad_request(message: &str) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({ "error": message })),
    )
        .into_response()
}

pub async fn search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchQuery>,
) -> Response {
    let query = params
        .q
        .unwrap_or_default()
        .trim()
        .trim_start_matches('#')
        .to_ascii_lowercase();

    if query.is_empty() {
        return bad_request("Missing search query");
    }

    if query.len() > search::MAX_QUERY_LEN {
        return bad_request("Search query too long");
    }

    let find = |platform: Platform| {
        state
            .caches_of(platform)
            .search_index()
            .search_spellings(&platform.spellings(&query), search::MAX_RESULTS)
    };

    match params.platform.as_deref() {
        None | Some("twitch") => {
            Json(json!({ "query": query, "channels": find(Platform::Twitch) })).into_response()
        }
        Some("kick") => {
            Json(json!({ "query": query, "channels": find(Platform::Kick) })).into_response()
        }
        Some("all") => {
            let results = Platform::ALL.map(|platform| (platform, find(platform)));
            let channels = merge_platforms(&query, results.into());
            Json(json!({ "query": query, "channels": channels })).into_response()
        }
        Some(_) => bad_request("Unknown platform"),
    }
}
