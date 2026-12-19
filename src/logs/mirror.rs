use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use futures::stream::{FuturesUnordered, StreamExt};
use serde::Serialize;
use tracing::info;

use crate::http_client;
use crate::logs::AvailableLogDate;
use crate::platform::Platform;
use crate::state::AppState;
use crate::util::{self, NameRef};

/// How many instances a single mirror request will ask at most, so one slow
/// query can't fan out to the whole ranking.
const MAX_ATTEMPTS: usize = 3;

/// Year, month, day — day 0 for a month entry. Instances don't agree on
/// zero-padding, so dates are compared numerically rather than as strings.
type DateKey = (u32, u32, u32);

fn date_key(date: &AvailableLogDate) -> Option<DateKey> {
    let day = match &date.day {
        Some(day) => day.parse().ok()?,
        None => 0,
    };
    Some((date.year.parse().ok()?, date.month.parse().ok()?, day))
}

#[derive(Serialize)]
struct ListBody {
    #[serde(rename = "availableLogs")]
    available_logs: Vec<AvailableLogDate>,
}

/// Every date any of the instances has, newest first like a single
/// instance's own `/list`.
fn merge_lists(lists: &[Arc<Vec<AvailableLogDate>>]) -> Vec<AvailableLogDate> {
    let mut merged: BTreeMap<DateKey, &AvailableLogDate> = BTreeMap::new();
    for date in lists.iter().flat_map(|list| list.iter()) {
        if let Some(key) = date_key(date) {
            merged.entry(key).or_insert(date);
        }
    }
    merged.into_values().rev().cloned().collect()
}

/// The instances to try, best first. For a dated request that is every
/// instance whose list has the date — a month entry (user lists only go down
/// to the month) covers every day in it — so a day some instance has is never
/// asked of one that would 404 it. When the request isn't dated, or nobody
/// lists that date, it is the whole ranking.
fn candidate_instances(
    date: Option<(u32, u32, Option<u32>)>,
    instances: &[String],
    lists: &[Arc<Vec<AvailableLogDate>>],
) -> Vec<String> {
    let with_date = || -> Option<Vec<String>> {
        let (year, month, day) = date?;
        let has_date = |list: &Arc<Vec<AvailableLogDate>>| {
            list.iter().filter_map(date_key).any(|(y, m, d)| {
                y == year && m == month && (d == 0 || day.is_none_or(|day| d == day))
            })
        };
        let found: Vec<String> = instances
            .iter()
            .zip(lists)
            .filter(|&(_, list)| has_date(list))
            .map(|(instance, _)| instance.clone())
            .collect();
        (!found.is_empty()).then_some(found)
    };
    with_date().unwrap_or_else(|| instances.to_vec())
}

pub enum InvalidMirrorPath {
    Channel,
    User,
}

/// A mirrored log URL: `/list?channel=…&user=…`, or
/// `/channel/{c}[/user/{u}]/…` with either one by id (`channelid`, `userid`).
pub struct MirrorPath {
    channel: NameRef,
    user: Option<NameRef>,
    /// `/list`, which is answered from the ranking rather than proxied.
    list: bool,
    /// The user segment pair as the request spelled it, which Kick's
    /// instances are handed unchanged since they take a user by name.
    user_segment: String,
    /// Everything after the channel and user segments, query included.
    tail: String,
}

impl MirrorPath {
    /// Accepts an `id` keyword with a login (`/channelid/rubius`) as that
    /// login, and a plain one with an `id:` value (`/channel/id:123`) as
    /// that id.
    pub fn parse(platform: Platform, raw_url: &str) -> Result<MirrorPath, InvalidMirrorPath> {
        let (path, query) = raw_url.split_once('?').unwrap_or((raw_url, ""));
        let reference = |keyword: &str, value: &str| -> Option<NameRef> {
            let value = urlencoding::decode(value).unwrap_or(value.into());
            let value = util::format_username(&value);
            if keyword.ends_with("id") && util::is_numeric(&value) {
                return Some(NameRef::Id(value));
            }
            platform.parse_name(&value)
        };

        if path.trim_end_matches('/').eq_ignore_ascii_case("/list") {
            let mut channel = None;
            let mut user = None;
            for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
                match key.to_ascii_lowercase().as_str() {
                    key @ ("channel" | "channelid") => channel = Some(reference(key, value)),
                    key @ ("user" | "userid") => user = Some(reference(key, value)),
                    _ => {}
                }
            }
            return Ok(MirrorPath {
                channel: channel.flatten().ok_or(InvalidMirrorPath::Channel)?,
                user: user
                    .map(|user| user.ok_or(InvalidMirrorPath::User))
                    .transpose()?,
                list: true,
                user_segment: String::new(),
                tail: String::new(),
            });
        }

        let segments: Vec<&str> = path.splitn(6, '/').collect();
        let (channel, rest) = match segments.as_slice() {
            ["", keyword, value, rest @ ..] => {
                (reference(&keyword.to_ascii_lowercase(), value), rest)
            }
            _ => (None, &[][..]),
        };
        let channel = channel.ok_or(InvalidMirrorPath::Channel)?;

        let (user, user_segment, rest) = match rest {
            [keyword, value, rest @ ..]
                if matches!(keyword.to_ascii_lowercase().as_str(), "user" | "userid") =>
            {
                let user = reference(&keyword.to_ascii_lowercase(), value);
                let user = user.ok_or(InvalidMirrorPath::User)?;
                (Some(user), format!("/{keyword}/{value}"), rest)
            }
            rest => (None, String::new(), rest),
        };

        let mut tail: String = rest.iter().map(|segment| format!("/{segment}")).collect();
        if let Some((_, query)) = raw_url.split_once('?') {
            tail.push('?');
            tail.push_str(query);
        }
        Ok(MirrorPath {
            channel,
            user,
            list: false,
            user_segment,
            tail,
        })
    }

    /// The year, month and optional day the request is for, when its tail is
    /// `/{year}/{month}[/{day}]`.
    fn date(&self) -> Option<(u32, u32, Option<u32>)> {
        let path = self.tail.split('?').next().unwrap_or_default();
        let parts: Vec<&str> = path.trim_end_matches('/').split('/').skip(1).collect();
        let number = |part: &str, max_len: usize| -> Option<u32> {
            if part.len() > max_len || !util::is_numeric(part) {
                return None;
            }
            part.parse().ok()
        };
        let (year, month, day) = match parts.as_slice() {
            [year, month] => (year, month, None),
            [year, month, day] => (year, month, Some(number(day, 2)?)),
            _ => return None,
        };
        if year.len() != 4 {
            return None;
        }
        Some((number(year, 4)?, number(month, 2)?, day))
    }
}

pub enum MirrorOutcome {
    /// `get_instance` returned an error (channel/user not found, opted out, ...).
    NotFound {
        status: StatusCode,
        message: String,
    },
    /// The upstream endpoint responded with an HTML page instead of API data.
    InvalidEndpoint,
    /// Successful passthrough. The body is the upstream response streamed
    /// through unbuffered — a single `/channel/{name}/{year}/{month}` day of
    /// raw logs can be hundreds of megabytes, and buffering it (plus the
    /// compression layer's copy of it) meant peak memory scaled with the
    /// number of concurrent mirror requests times the largest log a client
    /// could ask for. Nothing here needs the whole body in memory.
    Proxied {
        status: StatusCode,
        content_type: Option<String>,
        content_length: Option<u64>,
        body: Body,
        source: Vec<String>,
    },
    UpstreamError(String),
}

/// Port of `logsApi`: resolves the best instance for the channel/user the
/// URL names, rewrites the path to use resolved ids, and proxies the request
/// through to that instance — bringing in the next one in the ranking when it
/// errors, 5xxs or is slow to start answering. `/list` is the exception: it is
/// answered locally with the union of every instance's dates.
pub async fn mirror_request(
    state: &Arc<AppState>,
    platform: Platform,
    request: &MirrorPath,
) -> MirrorOutcome {
    let data = crate::logs::instance::get_instance(
        state,
        platform,
        &request.channel,
        request.user.as_ref(),
        false,
        false,
    )
    .await;

    if let Some(error) = data.error {
        return MirrorOutcome::NotFound {
            status: data.status,
            message: error,
        };
    }

    let has_user = request.user.is_some();
    let ranked = &data.links(has_user).instances;
    let lists = if has_user {
        &data.user_lists
    } else {
        &data.channel_lists
    };

    let source = ranked.clone();

    if request.list {
        let body = ListBody {
            available_logs: merge_lists(lists),
        };
        let body = match serde_json::to_vec(&body) {
            Ok(body) => body,
            Err(err) => return MirrorOutcome::UpstreamError(err.to_string()),
        };
        return MirrorOutcome::Proxied {
            status: StatusCode::OK,
            content_type: Some("application/json".to_string()),
            content_length: Some(body.len() as u64),
            body: Body::from(body),
            source,
        };
    }

    // Instances whose breaker is open go last rather than being dropped: a
    // tripped instance may still be the only one holding the requested day.
    let mut candidates = candidate_instances(request.date(), ranked, lists);
    candidates.sort_by_key(|link| {
        state
            .health
            .is_tripped(&platform.health_key(health_host(state, link)))
    });
    candidates.truncate(MAX_ATTEMPTS);
    if candidates.is_empty() {
        return MirrorOutcome::NotFound {
            status: StatusCode::NOT_FOUND,
            message: "No channel logs found".to_string(),
        };
    }

    // Both are set whenever `get_instance` answered without an error.
    let channel_id = data.request.channel.as_ref().map_or("", |c| c.id.as_str());
    let user_segment = match (platform, &data.request.user) {
        (Platform::Twitch, Some(user)) if has_user => format!("/userid/{}", user.id),
        // The spelling of the login the instances answered for.
        (Platform::Kick, Some(user)) if has_user && !user.login.is_empty() => {
            format!("/user/{}", user.login)
        }
        _ => request.user_segment.clone(),
    };
    let request_url = format!("/channelid/{channel_id}{user_segment}{}", request.tail);
    let path = request_url.split('?').next().unwrap_or_default();
    let prefix = platform.path();

    let fetch = |instance_link: &str| {
        let request = state
            .http
            .get(format!("{instance_link}{prefix}{request_url}"))
            .timeout(http_client::MIRROR_TIMEOUT)
            .send();
        let host = platform
            .health_key(health_host(state, instance_link))
            .into_owned();
        async move { (host, request.await) }
    };

    // Hedged rather than sequential: an instance that hasn't started
    // answering within `MIRROR_HEDGE_DELAY` is not abandoned, the next one is
    // just asked as well, and whichever responds first is served. A stalled
    // instance therefore costs one hedge delay, while a query that is slow
    // everywhere (a search across a huge channel) still gets its answer
    // instead of an error. `send` resolves once the response headers are in,
    // so the delay only bounds the wait for an instance to start answering;
    // the body stays under the request's own overall timeout. Returning drops
    // `pending`, which cancels the requests that lost.
    let mut pending = FuturesUnordered::new();
    let mut remaining = candidates.iter();
    let mut last_error = String::new();
    let mut unanswered = None;

    loop {
        if pending.is_empty() {
            match remaining.next() {
                Some(link) => pending.push(fetch(link)),
                None => break,
            }
        }

        let finished = if remaining.len() == 0 {
            pending.next().await
        } else {
            match tokio::time::timeout(http_client::MIRROR_HEDGE_DELAY, pending.next()).await {
                Ok(finished) => finished,
                Err(_) => {
                    if let Some(link) = remaining.next() {
                        info!("Mirror of {path} is slow to answer; also asking {link}");
                        pending.push(fetch(link));
                    }
                    continue;
                }
            }
        };
        let Some((host, result)) = finished else {
            continue;
        };

        match result {
            Err(err) => {
                last_error = err.to_string();
                state.health.record_failure(&host, &last_error);
            }
            // Any other 4xx is the instance's answer and goes back to the
            // client; a 5xx is only passed through when nobody else has a
            // better one.
            Ok(response) if response.status().is_server_error() => {
                state
                    .health
                    .record_failure(&host, response.status().as_str());
                unanswered = Some(response);
            }
            // A 429 or 403 says nothing about the logs, only that this
            // instance won't serve us, so the next one is asked instead. It is
            // not a health failure: the instance is up, and tripping its
            // breaker would also pull it out of the fan-out.
            Ok(response)
                if matches!(
                    response.status(),
                    reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::FORBIDDEN
                ) =>
            {
                info!(
                    "Mirror of {path} got a {} from {host}; trying the next instance",
                    response.status().as_u16()
                );
                unanswered = Some(response);
            }
            Ok(response) => return proxied(response, source),
        }
    }

    match unanswered {
        Some(response) => proxied(response, source),
        None => MirrorOutcome::UpstreamError(last_error),
    }
}

fn proxied(response: reqwest::Response, source: Vec<String>) -> MirrorOutcome {
    let status = response.status();
    let content_length = response.content_length();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if content_type
        .as_deref()
        .is_some_and(|ct| ct.contains("text/html"))
    {
        return MirrorOutcome::InvalidEndpoint;
    }

    MirrorOutcome::Proxied {
        status,
        content_type,
        content_length,
        // `reqwest::Body` is itself an `http_body::Body`, so the upstream
        // response pipes straight into the outgoing one without reqwest's
        // `stream` feature (and its wasm dependency tree) in the mix.
        body: Body::new(reqwest::Body::from(response)),
        source,
    }
}

/// The key `logs/health.rs` tracks an instance under, from its `https://{key}`
/// link.
fn health_host<'a>(state: &'a AppState, instance_link: &'a str) -> &'a str {
    state.instance_host(
        instance_link
            .strip_prefix("https://")
            .unwrap_or(instance_link),
    )
}
