use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use axum::body::Body;
use futures::stream::{FuturesUnordered, StreamExt};
use regex::Regex;
use serde::Serialize;
use tracing::info;

use crate::http_client;
use crate::logs::AvailableLogDate;
use crate::platform::Platform;
use crate::state::AppState;
use crate::util::{self, CHANNEL_LINK_REGEX, USER_LINK_REGEX};

/// How many instances a single mirror request will ask at most, so one slow
/// query can't fan out to the whole ranking.
const MAX_ATTEMPTS: usize = 3;

/// A log request for a specific day (`/channel/{c}/{y}/{m}/{d}`) or month
/// (`/channel/{c}/user/{u}/{y}/{m}`), in either the name or id form.
static DATED_PATH_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^/channel(?:id)?/[^/]+(?:/user(?:id)?/[^/]+)?/([0-9]{4})/([0-9]{1,2})(?:/([0-9]{1,2}))?/?$",
    )
    .unwrap()
});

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

/// The instances to try for this path, best first. For a dated path that
/// is every instance whose list has the date — a month entry (user lists
/// only go down to the month) covers every day in it — so a day some
/// instance has is never asked of one that would 404 it. When the path
/// isn't dated, or nobody lists that date, it is the whole ranking.
fn candidate_instances(
    path: &str,
    instances: &[String],
    lists: &[Arc<Vec<AvailableLogDate>>],
) -> Vec<String> {
    let with_date = || -> Option<Vec<String>> {
        let caps = DATED_PATH_REGEX.captures(path)?;
        let year: u32 = caps[1].parse().ok()?;
        let month: u32 = caps[2].parse().ok()?;
        let day: Option<u32> = caps.get(3).and_then(|d| d.as_str().parse().ok());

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

/// Port of `extractValue`: pulls a channel/user token out of the raw mirror
/// URL, prefixing it with `id:` when that reference is id-style
/// (`channelid/123`). The original tests the whole URL for `id/<digits>`, so
/// a login ending in "id" followed by `/2026` turned every reference into a
/// bogus `id:<login>`; it only got away with it because its Twitch lookup
/// strips a non-numeric `id:` back off, which this port's validation does not.
pub fn extract_value(raw_url: &str, regex: &Regex) -> Option<String> {
    let formatted = util::format_username(raw_url);
    let captures = regex.captures(&formatted)?;
    let value = captures.name("value")?.as_str().to_string();
    if captures.name("id").is_some() && value.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("id:{value}"))
    } else {
        Some(value)
    }
}

/// The channel and user a Kick mirror URL names, an id as `id:{id}`.
///
/// Read from the path's segments and the query's pairs rather than with the
/// Twitch regexes: a Kick slug has `-` in it and no length worth assuming,
/// and its instances take a user by name, so a URL may name the channel by
/// id and the user by login, which a URL-wide id check would get wrong.
pub fn kick_refs(raw_url: &str) -> (Option<String>, Option<String>) {
    let formatted = util::format_username(raw_url);
    let (path, query) = formatted.split_once('?').unwrap_or((&formatted, ""));
    let named = |name: &str, id: &str, value: &str| -> Option<String> {
        match name {
            _ if value.is_empty() => None,
            _ if name == id => Some(format!("id:{value}")),
            _ => Some(value.to_string()),
        }
    };

    let mut channel = None;
    let mut user = None;
    if path.trim_end_matches('/') == "/list" {
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            match key {
                "channel" | "channelid" => channel = named(key, "channelid", value),
                "user" | "userid" => user = named(key, "userid", value),
                _ => {}
            }
        }
    } else {
        let mut segments = path.split('/').skip(1);
        if let (Some(kind), Some(value)) = (segments.next(), segments.next()) {
            channel = named(kind, "channelid", value);
        }
        if let (Some(kind @ ("user" | "userid")), Some(value)) = (segments.next(), segments.next())
        {
            user = named(kind, "userid", value);
        }
    }
    (channel, user)
}

/// A Kick mirror URL with its channel swapped for the resolved id. The user
/// stays as the request named them.
fn kick_request_url(raw_url: &str, channel_id: &str) -> String {
    let rest = raw_url
        .splitn(4, '/')
        .nth(3)
        .map(|rest| format!("/{rest}"))
        .unwrap_or_else(|| {
            raw_url
                .find('?')
                .map(|at| raw_url[at..].to_string())
                .unwrap_or_default()
        });
    format!("/channelid/{channel_id}{rest}")
}

pub enum MirrorOutcome {
    /// `get_instance` returned an error (channel/user not found, opted out, ...).
    NotFound {
        status: u16,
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
        status: u16,
        content_type: Option<String>,
        content_length: Option<u64>,
        body: Body,
        source: Vec<String>,
    },
    UpstreamError(String),
}

/// Port of `logsApi`: resolves the best instance for the channel/user
/// embedded in the URL, rewrites the path to use resolved Twitch ids, and
/// proxies the request through to that instance — bringing in the next one
/// in the ranking when it errors, 5xxs or is slow to start answering.
/// `/list` is the exception: it is answered locally with the union of every
/// instance's dates.
///
/// `channel` and `user` are what `extract_value` pulled out of `raw_url`.
pub async fn mirror_request(
    state: &Arc<AppState>,
    platform: Platform,
    raw_url: &str,
    channel: &str,
    user: Option<&str>,
) -> MirrorOutcome {
    let data =
        crate::logs::instance::get_instance(state, platform, channel, user, false, false, None)
            .await;

    if let Some(error) = data.error {
        return MirrorOutcome::NotFound {
            status: data.status,
            message: error,
        };
    }

    let path = raw_url.split('?').next().unwrap_or(raw_url);
    let ranked = &data.links(user.is_some()).instances;
    let lists = if user.is_some() {
        &data.user_lists
    } else {
        &data.channel_lists
    };

    let source = ranked.clone();

    if path.eq_ignore_ascii_case("/list") {
        let body = ListBody {
            available_logs: merge_lists(lists),
        };
        let body = match serde_json::to_vec(&body) {
            Ok(body) => body,
            Err(err) => return MirrorOutcome::UpstreamError(err.to_string()),
        };
        return MirrorOutcome::Proxied {
            status: 200,
            content_type: Some("application/json".to_string()),
            content_length: Some(body.len() as u64),
            body: Body::from(body),
            source,
        };
    }

    // Instances whose breaker is open go last rather than being dropped: a
    // tripped instance may still be the only one holding the requested day.
    let mut candidates = candidate_instances(path, ranked, lists);
    candidates.sort_by_key(|link| {
        state
            .health
            .is_tripped(&platform.health_key(health_host(state, link)))
    });
    candidates.truncate(MAX_ATTEMPTS);
    if candidates.is_empty() {
        return MirrorOutcome::NotFound {
            status: 404,
            message: "No channel logs found".to_string(),
        };
    }

    let channel_id = match &data.request.channel {
        Some(c) => c.id.clone(),
        None => {
            return MirrorOutcome::NotFound {
                status: 404,
                message: "Invalid channel".to_string(),
            };
        }
    };

    let request_url = match platform {
        Platform::Kick => kick_request_url(raw_url, &channel_id),
        Platform::Twitch => {
            let mut request_url = CHANNEL_LINK_REGEX
                .replace(raw_url, |caps: &regex::Captures| {
                    format!("{}channelid{}{channel_id}", &caps["start"], &caps["sep"])
                })
                .into_owned();

            if user.is_some()
                && let Some(user_info) = &data.request.user
            {
                let user_id = user_info.id.clone();
                request_url = USER_LINK_REGEX
                    .replace(&request_url, |caps: &regex::Captures| {
                        format!("{}userid{}{user_id}", &caps["start"], &caps["sep"])
                    })
                    .into_owned();
            }
            request_url
        }
    };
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
    let status = response.status().as_u16();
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
