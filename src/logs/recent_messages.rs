use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::logs::health::Permit;
use crate::logs::{AvailableLogDate, Elapsed, instance::get_instance};
use crate::platform::Platform;
use crate::state::AppState;
use crate::util;

const RECENT_MESSAGES_TIMEOUT: Duration = Duration::from_secs(5);
const RUSTLOG_DAY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a request that already has recent-messages lines keeps waiting
/// for the logs to merge into them, measured from its start. Chatterino
/// opens one request per joined channel, so a slow log instance must not be
/// able to hold each of them for its full timeout; past this the response
/// is recent-messages alone.
const LOG_MERGE_DEADLINE: Duration = Duration::from_secs(5);
const MAX_BACKFILL_DAYS: usize = 7;
const MAX_RETRIES: usize = 3;

/// Hard ceiling on the client-supplied `limit`. It is the only knob a caller
/// has over how much this endpoint allocates: it bounds both how many lines
/// the rustlog backfill asks each day for and how large the assembled
/// response grows, so an unclamped `?limit=999999999` was a single-request
/// out-of-memory. Real clients ask for far less than this — Chatterino
/// requests 800, and recent-messages2 itself caps at 1000 — so the ceiling
/// is generous enough to be invisible in practice.
const MAX_LIMIT: usize = 100_000;

/// Response body for the recent-messages endpoints.
///
/// Serialized straight from this struct rather than built as a
/// `serde_json::Value`: routing every message through a `Value` tree meant a
/// second full copy of the entire message list (each `String` re-boxed into a
/// `Value`, which is several times the size of the line itself) alive at the
/// same time as the first, purely to hand it to the serializer.
///
/// Fields are ordered alphabetically to reproduce the old `json!` output
/// byte for byte — `serde_json` is built without `preserve_order` here, so
/// its maps serialize in `BTreeMap` (sorted-key) order.
#[derive(Debug, Serialize)]
pub struct RecentMessagesResponse {
    pub count: usize,
    pub elapsed: Elapsed,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub instance: Vec<String>,
    pub messages: Vec<String>,
    pub request: Value,
    #[serde(serialize_with = "util::serialize_status")]
    pub status: StatusCode,
    pub status_message: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RmResponse {
    #[serde(default)]
    messages: Vec<String>,
    error: Option<String>,
    error_code: Option<String>,
    status_message: Option<String>,
}

/// `None` means the instance is currently tripped (see `logs/health.rs`) and
/// was skipped without a request. Chatterino opens one of these per joined
/// channel the moment it connects, so an unresponsive first-choice instance
/// used to cost every one of those requests a full timeout before the
/// fallback was even tried.
async fn fetch_messages(
    state: &AppState,
    instance: &str,
    channel: &str,
    query: &str,
) -> Option<(StatusCode, RmResponse)> {
    let timeout = match state.health.permit(instance) {
        Permit::Fetch(timeout) => timeout.min(RECENT_MESSAGES_TIMEOUT),
        Permit::CachedOnly => return None,
    };

    let mut url = format!("https://{instance}/api/v2/recent-messages/{channel}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }

    let started = Instant::now();
    let response = state.http.get(&url).timeout(timeout).send().await;
    match response {
        Ok(res) => {
            let status = res.status();
            if status.is_server_error() {
                state.health.record_failure(instance, status.as_str());
            } else {
                state.health.record_success(instance, started.elapsed());
            }
            let body = res.json::<RmResponse>().await.unwrap_or_default();
            Some((status, body))
        }
        Err(err) => {
            state.health.record_failure(instance, &err.to_string());
            Some((StatusCode::INTERNAL_SERVER_ERROR, RmResponse::default()))
        }
    }
}

fn tag<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (tags, _) = line.strip_prefix('@')?.split_once(' ')?;
    tags.split(';')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn timestamp(line: &str) -> Option<i64> {
    tag(line, "tmi-sent-ts")
        .or_else(|| tag(line, "rm-received-ts"))
        .and_then(|ts| ts.parse().ok())
}

/// Identifies the same event across recent-messages and rustlog. Lines
/// without a message ID (CLEARCHAT, which both sources keep) fall back to
/// their timestamp and target user: the text after the tags can't be
/// compared, as the two sources format a CLEARCHAT's trailing parameter
/// differently. `None` means the line can't be matched and is always kept.
fn dedup_key(line: &str) -> Option<(&str, &str)> {
    if let Some(id) = tag(line, "id") {
        return Some((id, ""));
    }
    let sent = tag(line, "tmi-sent-ts")?;
    Some((sent, tag(line, "target-user-id").unwrap_or("")))
}

/// Tags a backfilled line the way Chatterino expects historical replay
/// messages to look: `historical=1` first, and an `rm-received-ts` beside the
/// `tmi-sent-ts`. Port of the tail of `fetchRustlogs`.
fn tag_historical(line: &str) -> String {
    let Some((tags, rest)) = line.strip_prefix('@').and_then(|line| line.split_once(' ')) else {
        return format!("@historical=1 {line}");
    };
    let mut tagged = String::with_capacity(line.len() + 48);
    tagged.push_str("@historical=1");
    for tag in tags.split(';') {
        tagged.push(';');
        tagged.push_str(tag);
        if let Some(sent) = tag.strip_prefix("tmi-sent-ts=") {
            tagged.push_str(";rm-received-ts=");
            tagged.push_str(sent);
        }
    }
    tagged.push(' ');
    tagged.push_str(rest);
    tagged
}

/// Union of the rustlog lines and the recent-messages ones, ordered by
/// Twitch timestamp and cut to the newest `limit`. The two overlap rather
/// than meet at a clean boundary: rustlog flushes in batches and so trails
/// the live tail, while recent-messages can be missing stretches rustlog
/// has. Where both hold a message the recent-messages copy is kept, since
/// only it carries `rm-deleted=1`. Rustlog lines at or after `cutoff` are
/// left out.
fn merge(
    mut logged: Vec<String>,
    recent: Vec<String>,
    limit: usize,
    cutoff: Option<i64>,
) -> Vec<String> {
    {
        let seen: HashSet<(&str, &str)> = recent.iter().filter_map(|m| dedup_key(m)).collect();
        logged.retain(|m| {
            if let Some(cutoff) = cutoff
                && timestamp(m).is_some_and(|ts| ts >= cutoff)
            {
                return false;
            }
            dedup_key(m).is_none_or(|key| !seen.contains(&key))
        });
    }

    let mut keyed: Vec<(i64, String)> = Vec::with_capacity(logged.len() + recent.len());
    for source in [logged, recent] {
        // A line with no timestamp of its own stays behind the one it followed.
        let mut last = 0;
        for message in source {
            last = timestamp(&message).unwrap_or(last);
            keyed.push((last, message));
        }
    }
    keyed.sort_by_key(|(ts, _)| *ts);

    let excess = keyed.len().saturating_sub(limit);
    keyed.into_iter().skip(excess).map(|(_, m)| m).collect()
}

/// Port of `fetchRustlogs`: pulls one day's raw IRC log lines from a rustlog
/// instance for backfill.
async fn fetch_rustlog_day(
    state: &AppState,
    instance_link: &str,
    channel_id: &str,
    date: &AvailableLogDate,
    limit: usize,
) -> anyhow::Result<Vec<String>> {
    let day = date.day.as_deref().unwrap_or("1");
    let url = format!(
        "{instance_link}/channelid/{channel_id}/{}/{}/{day}?limit={limit}&raw&reverse",
        date.year, date.month
    );

    let body = state
        .http
        .get(&url)
        .timeout(RUSTLOG_DAY_TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    Ok(body
        .lines()
        .rev()
        .filter(|line| !line.is_empty())
        .map(tag_historical)
        .collect())
}

/// Fetches the newest `limit` lines from one instance, walking up to
/// `MAX_BACKFILL_DAYS` of `days` (newest first), and returns them oldest
/// first. The result has to be contiguous, so a failed day ends the walk
/// instead of being skipped; a failure on the newest day fails the instance.
async fn fetch_backfill(
    state: &AppState,
    instance_link: &str,
    channel_id: &str,
    days: &[AvailableLogDate],
    limit: usize,
) -> anyhow::Result<Vec<String>> {
    let mut fetched: Vec<Vec<String>> = Vec::new();
    let mut total = 0usize;

    for (index, date) in days.iter().take(MAX_BACKFILL_DAYS).enumerate() {
        if total >= limit {
            break;
        }
        match fetch_rustlog_day(state, instance_link, channel_id, date, limit - total).await {
            Ok(lines) => {
                total += lines.len();
                fetched.push(lines);
            }
            Err(err) if index == 0 => return Err(err),
            Err(_) => break,
        }
    }

    let mut merged = Vec::with_capacity(total);
    for day in fetched.into_iter().rev() {
        merged.extend(day);
    }
    Ok(merged)
}

/// Logged history for `channel` from the best-ranked log instance (the first
/// configured one whenever it has the channel), trying the next-ranked one
/// when an instance fails, up to `MAX_RETRIES` failures. Returns the link of
/// the instance it came from along with the lines, oldest first.
async fn backfill(
    state: &Arc<AppState>,
    channel: &str,
    limit: usize,
) -> Option<(String, Vec<String>)> {
    let channel_ref = Platform::Twitch.parse_name(channel)?;
    let logs = get_instance(state, Platform::Twitch, &channel_ref, None, false, false).await;
    let channel_id = logs.request.channel.as_ref().map_or("", |c| c.id.as_str());

    let mut instances = logs.channel_logs.instances;
    if let Some(first_key) = state.config.justlogs_instances.keys().next() {
        let main_instance = format!("https://{first_key}");
        if let Some(index) = instances.iter().position(|i| *i == main_instance) {
            instances[..=index].rotate_right(1);
        }
    }

    let mut failures = 0usize;
    for link in instances {
        if failures == MAX_RETRIES {
            break;
        }
        let host = link.strip_prefix("https://").unwrap_or(&link);
        let days = &logs.logged_data.list;
        match fetch_backfill(state, &link, channel_id, days, limit).await {
            Ok(lines) => {
                info!(
                    "[{host}] Channel: {channel} | 200 - {} messages",
                    lines.len()
                );
                return Some((link, lines));
            }
            Err(err) => {
                error!("[{host}] Channel: {channel} | Failed loading messages: {err}");
                failures += 1;
            }
        }
    }

    error!(
        "[RecentMessages] Channel: {channel} | Failed to fetch logs from {failures} instance(s)"
    );
    None
}

struct RecentFetch {
    messages: Vec<String>,
    status_message: Option<String>,
    error_code: Option<String>,
    error: Option<String>,
    status: StatusCode,
    instance: String,
}

/// Asks the configured recent-messages instances in order and returns the
/// first one that has messages; when none does, the last one's error.
async fn fetch_recent(state: &AppState, channel: &str, raw_query: &str) -> RecentFetch {
    let mut messages: Vec<String> = Vec::new();
    let mut status_message: Option<String> = None;
    let mut error_code: Option<String> = None;
    let mut error: Option<String> = None;
    let mut status = StatusCode::INTERNAL_SERVER_ERROR;
    let mut rm_instance = String::new();

    for entry in state.config.recentmessages_instances.keys() {
        let Some((status_code, body)) = fetch_messages(state, entry, channel, raw_query).await
        else {
            error!("[{entry}] Channel: {channel} | Skipped, instance is unresponsive");
            continue;
        };
        status_message = body.status_message.clone();
        rm_instance = format!("https://{entry}");
        status = status_code;

        // Filtered before the emptiness check: an instance holding nothing
        // but a ROOMSTATE has no messages either, and the next one may.
        let filtered: Vec<String> = body
            .messages
            .into_iter()
            .filter(|m| !m.contains(":tmi.twitch.tv ROOMSTATE #"))
            .collect();

        if status_code == StatusCode::OK && !filtered.is_empty() {
            error_code = body.error_code;
            error = body.error;
            info!(
                "[{entry}] Channel: {channel} | {} - {} messages",
                status_code.as_u16(),
                filtered.len()
            );
            messages = filtered;
            break;
        }

        error_code = Some(
            body.error_code
                .unwrap_or_else(|| "internal_server_error".to_string()),
        );
        error = Some(
            body.error
                .unwrap_or_else(|| "Internal Server Error".to_string()),
        );
        error!(
            "[{entry}] Channel: {channel} | {} - {}",
            status_code.as_u16(),
            error.as_deref().unwrap_or("")
        );
    }

    RecentFetch {
        messages,
        status_message,
        error_code,
        error,
        status,
        instance: rm_instance,
    }
}

/// Port of `Utils.getRecentMessages`: queries recent-messages instances for
/// live history, then (unless `rm_only=true`) merges in the newest `limit`
/// lines of the best-ranked rustlog instance, read day by day up to 7 days.
pub async fn get_recent_messages(
    state: &Arc<AppState>,
    channel: &str,
    query: &HashMap<String, String>,
    raw_query: &str,
) -> RecentMessagesResponse {
    let start = Instant::now();

    let limit: usize = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .filter(|&n: &usize| n > 0)
        .unwrap_or(1000)
        .min(MAX_LIMIT);
    let rm_only = query.get("rm_only").map(String::as_str) == Some("true");

    let logs = async {
        if rm_only {
            None
        } else {
            backfill(state, channel, limit).await
        }
    };
    let recent = fetch_recent(state, channel, raw_query);
    tokio::pin!(logs, recent);

    let mut early = None;
    let recent = loop {
        tokio::select! {
            fetched = &mut recent => break fetched,
            logged = &mut logs, if early.is_none() => early = Some(logged),
        }
    };
    let logged = match early {
        Some(logged) => logged,
        // With nothing from recent-messages the logs are the whole answer.
        None if recent.messages.is_empty() => logs.await,
        None => {
            let deadline = tokio::time::Instant::from_std(start + LOG_MERGE_DEADLINE);
            match tokio::time::timeout_at(deadline, logs).await {
                Ok(logged) => logged,
                Err(_) => {
                    warn!("[RecentMessages] Channel: {channel} | Logs missed the merge deadline");
                    None
                }
            }
        }
    };

    let RecentFetch {
        mut messages,
        status_message,
        mut error_code,
        mut error,
        mut status,
        instance: rm_instance,
    } = recent;

    let mut instance = vec![rm_instance];

    if let Some((link, logged)) = logged {
        // These make recent-messages hide or rewrite lines that rustlog
        // would hand straight back, so rustlog only extends the history
        // behind what recent-messages returned.
        let reshaped = [
            "hide_moderation_messages",
            "hide_moderated_messages",
            "clearchat_to_notice",
        ]
        .iter()
        .any(|flag| query.get(*flag).map(String::as_str) == Some("true"));
        let first_ts = messages.iter().find_map(|m| timestamp(m));
        let before = query.get("before").and_then(|v| v.parse::<i64>().ok());
        let cutoff = match (before, first_ts.filter(|_| reshaped)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        messages = merge(logged, std::mem::take(&mut messages), limit, cutoff);
        instance.push(link);
        error_code = None;
        error = None;
        status = StatusCode::OK;
    }

    let mut request = json!({ "channel": channel, "limit": limit });
    if let Value::Object(map) = &mut request {
        for (key, value) in query {
            if key == "channel" || key == "limit" {
                continue;
            }
            let coerced = match value.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                other => Value::String(other.to_string()),
            };
            map.insert(key.clone(), coerced);
        }
    }

    info!(
        "[RecentMessages] Channel: {channel} | {} - [{}/{limit}] | {instance:?} | {:.2}ms",
        status.as_u16(),
        messages.len(),
        start.elapsed().as_secs_f64() * 1000.0
    );

    RecentMessagesResponse {
        count: messages.len(),
        elapsed: Elapsed::since(start),
        error,
        error_code,
        instance,
        messages,
        request,
        status,
        status_message,
    }
}
