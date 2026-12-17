use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::stream::FuturesUnordered;

use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::http_client::LIST_TIMEOUT;
use crate::logs::health::Permit;
use crate::logs::{AvailableLogDate, Elapsed};
use crate::platform::Platform;
use crate::reload;
use crate::state::AppState;
use crate::twitch::TwitchUser;
use crate::util;

/// How much longer the fan-out keeps collecting once it has an answer worth
/// returning.
///
/// The instances are probed concurrently, so the useful ones cluster: the
/// grace window is measured from the first usable reply rather than from the
/// start of the request, which lets it adapt to the instance mix instead of
/// assuming one. Every instance that is within this of the quickest to answer
/// still gets ranked; the ones that are not keep running in the background
/// and land in the cache, so the next lookup of that channel ranks them too.
const FANOUT_RESULT_GRACE: Duration = Duration::from_secs(1);

/// Ceiling on the above: however late the first usable answer arrives, an
/// answerable lookup returns by this point. Instances still pending are left
/// running, so what this costs is a possibly incomplete ranking for one
/// request, and what it buys is that one overloaded host can no longer set
/// the response time of every request that touches it.
const FANOUT_SOFT_DEADLINE: Duration = Duration::from_secs(2);

/// The point at which a lookup answers with whatever it has, even nothing.
/// Above the per-probe ceiling (`http_client::LIST_TIMEOUT`) so that in
/// normal operation the probes' own timeouts are what bound the fan-out.
const FANOUT_HARD_DEADLINE: Duration = Duration::from_secs(6);

#[derive(Deserialize)]
struct ListResponse {
    #[serde(default, rename = "availableLogs")]
    available_logs: Vec<AvailableLogDate>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPersonInfo {
    pub login: String,
    pub id: String,
    pub banned: bool,
}

impl From<&TwitchUser> for RequestPersonInfo {
    fn from(u: &TwitchUser) -> Self {
        RequestPersonInfo {
            login: u.login.clone(),
            id: u.id.clone(),
            banned: u.banned,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RequestInfo {
    pub channel: Option<RequestPersonInfo>,
    pub user: Option<RequestPersonInfo>,
    pub forced: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Available {
    pub user: bool,
    pub channel: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggedData {
    pub list: Arc<Vec<AvailableLogDate>>,
    pub days: usize,
    pub since: Option<AvailableLogDate>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinksBlock {
    pub count: usize,
    pub instances: Vec<String>,
    pub full_link: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OptedOut {
    pub count: usize,
    pub instances: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LastUpdated {
    pub unix: i64,
    pub utc: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstancesInfo {
    pub count: usize,
    pub down: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceResult {
    pub error: Option<String>,
    pub status: u16,
    pub instances_info: InstancesInfo,
    pub request: RequestInfo,
    pub available: Available,
    pub logged_data: LoggedData,
    pub user_logs: LinksBlock,
    pub channel_logs: LinksBlock,
    pub opted_out: OptedOut,
    pub last_updated: LastUpdated,
    pub elapsed: Elapsed,
    /// Each ranked instance's channel day list, index-aligned with
    /// `channel_logs.instances`.
    #[serde(skip)]
    pub channel_lists: Vec<Arc<Vec<AvailableLogDate>>>,
    /// Each ranked instance's user month list, index-aligned with
    /// `user_logs.instances`.
    #[serde(skip)]
    pub user_lists: Vec<Arc<Vec<AvailableLogDate>>>,
}

impl InstanceResult {
    /// The ranking a lookup answers with: the user's when one was asked for,
    /// the channel's otherwise.
    pub fn links(&self, for_user: bool) -> &LinksBlock {
        if for_user {
            &self.user_logs
        } else {
            &self.channel_logs
        }
    }
}

/// What every per-instance probe of one lookup shares, handed to each
/// spawned probe behind one `Arc` rather than cloned field by field.
struct Lookup {
    platform: Platform,
    /// As shown in links: the login, or `id:{id}` for a banned channel.
    channel: String,
    channel_id: String,
    user: Option<UserRef>,
    force: bool,
    pretty: bool,
    banned: bool,
    /// How many alive instances list the channel, which is how many could
    /// answer for one that is slow.
    carriers: u32,
}

/// The requested user, as links name them and as an instance is asked for
/// them: by id on Twitch, and on Kick, which has no lookup to resolve one
/// with, by whichever of the two the request gave.
struct UserRef {
    name: String,
    param: &'static str,
    value: String,
}

impl Lookup {
    /// What the instances' own pages and the site's take to show Kick.
    fn platform_query(&self) -> &'static str {
        match self.platform {
            Platform::Twitch => "",
            Platform::Kick => "&p=kick",
        }
    }

    fn channel_link(&self, key: &str) -> String {
        let channel = &self.channel;
        let platform = self.platform_query();
        if self.pretty {
            format!("https://lurkology.com/logs?c={channel}{platform}")
        } else {
            format!("https://{key}/?channel={channel}{platform}")
        }
    }

    fn user_link(&self, key: &str, user: &str) -> String {
        let channel = &self.channel;
        let platform = self.platform_query();
        if self.pretty {
            format!("https://lurkology.com/logs?c={channel}&u={user}{platform}")
        } else {
            format!("https://{key}/?channel={channel}&username={user}{platform}")
        }
    }
}

/// One instance's ranking entry.
struct Ranked {
    link: String,
    full_link: String,
    /// The channel's day list on this instance, which is what it ranks by.
    days: Arc<Vec<AvailableLogDate>>,
}

fn links_block<'a>(ranked: impl Iterator<Item = &'a Ranked>) -> LinksBlock {
    let (instances, full_link): (Vec<_>, Vec<_>) = ranked
        .map(|entry| (entry.link.clone(), entry.full_link.clone()))
        .unzip();
    LinksBlock {
        count: instances.len(),
        instances,
        full_link,
    }
}

/// A user-availability probe's answer: the status, plus the months the user
/// has logs for when it was a 2xx.
#[derive(Clone)]
pub struct UserProbe {
    pub status: u16,
    pub months: Arc<Vec<AvailableLogDate>>,
}

/// Outcome of probing a single instance for a channel (and optionally a
/// user)'s logs. An enum instead of a status code + loosely-related
/// `Option` fields, so a caller can never observe an invariant violation
/// (e.g. "status says available but the link is missing") — the compiler
/// guarantees every variant carries exactly the data it needs.
enum GetLogsOutcome {
    /// The instance has no working channel list at all right now.
    Down,
    /// The instance is up but doesn't have this channel.
    ChannelNotFound,
    /// The instance is up and has the channel, but the user (or channel)
    /// opted out of logging.
    OptedOut { link: String },
    /// The channel is logged; no user was requested (or its status wasn't
    /// checked).
    ChannelOnly(Ranked),
    /// The channel (and, if requested, the user) are logged here.
    Available {
        channel: Ranked,
        user: Ranked,
        months: Arc<Vec<AvailableLogDate>>,
    },
}

/// Sends one `/list` probe, reporting it to the health tracker if it fails.
///
/// Only a transport failure (timeout, refused connection, TLS error) or a
/// 5xx counts against the instance. A 403/404 is an answer — for an
/// opted-out or unlogged channel a routine one — and must never trip the
/// breaker.
async fn send_list_probe(
    state: &AppState,
    platform: Platform,
    host: &str,
    query: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    let health = platform.health_key(host);
    let response = match state
        .http
        .get(format!("https://{host}{}/list", platform.path()))
        .query(query)
        .timeout(timeout)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            state.health.record_failure(&health, &err.to_string());
            return Err(err.into());
        }
    };

    let status = response.status();
    if status.is_server_error() {
        state.health.record_failure(&health, status.as_str());
        anyhow::bail!("{host} responded with {status}");
    }
    Ok(response)
}

/// A `/list` probe for the channel's day count.
async fn fetch_list(
    state: &AppState,
    host: &str,
    lookup: &Lookup,
    timeout: Duration,
) -> anyhow::Result<Arc<Vec<AvailableLogDate>>> {
    let started = Instant::now();
    let query = [("channelid", lookup.channel_id.as_str())];
    let response = send_list_probe(state, lookup.platform, host, &query, timeout).await?;
    let body: ListResponse = response.error_for_status()?.json().await?;
    state
        .health
        .record_success(&lookup.platform.health_key(host), started.elapsed());
    Ok(Arc::new(body.available_logs))
}

async fn fetch_user_status(
    state: &AppState,
    host: &str,
    lookup: &Lookup,
    user: &UserRef,
    timeout: Duration,
) -> anyhow::Result<UserProbe> {
    let started = Instant::now();
    let query = [
        ("channelid", lookup.channel_id.as_str()),
        (user.param, user.value.as_str()),
    ];
    let response = send_list_probe(state, lookup.platform, host, &query, timeout).await?;
    let status = response.status();

    // The body is the same `availableLogs` shape as a channel probe, only
    // by month. A 2xx with a body that doesn't parse still means the user is
    // logged there, so it is not allowed to turn into a failure.
    let months = if status.is_success() {
        response
            .json::<ListResponse>()
            .await
            .map(|body| body.available_logs)
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    state
        .health
        .record_success(&lookup.platform.health_key(host), started.elapsed());
    Ok(UserProbe {
        status: status.as_u16(),
        months: Arc::new(months),
    })
}

/// Resolves this instance's day list for the channel, going through the
/// shared cache unless the caller forced a refresh.
///
/// `None` means the instance cannot contribute to this request at all: its
/// breaker is open and nothing is cached for the channel.
async fn cached_list(
    state: &AppState,
    host: &str,
    lookup: &Lookup,
    cache_key: String,
    permit: Permit,
) -> Option<Arc<Vec<AvailableLogDate>>> {
    let caches = state.caches_of(lookup.platform);
    let timeout = match permit {
        Permit::Fetch(timeout) => timeout,
        // Tripped: an already-cached list is still perfectly good to rank
        // with, it just doesn't get refreshed from a host that isn't
        // answering.
        Permit::CachedOnly => return caches.list_data.get(&cache_key).await,
    };

    let fetch = fetch_list(state, host, lookup, timeout);
    let channel = &lookup.channel;

    if lookup.force {
        let fetched = match fetch.await {
            Ok(list) => list,
            Err(err) => {
                error!("[{host}] Failed loading {channel} length: {err}");
                Arc::new(Vec::new())
            }
        };
        caches.list_data.insert(cache_key, fetched.clone()).await;
        Some(fetched)
    } else {
        match caches.list_data.try_get_with(cache_key, fetch).await {
            Ok(list) => Some(list),
            Err(err) => {
                error!("[{host}] Failed loading {channel} length: {err}");
                Some(Arc::new(Vec::new()))
            }
        }
    }
}

/// The same, for the user-availability probe. `None` is "not known" — either
/// the breaker is open with nothing cached, or the probe failed — and leaves
/// the instance contributing channel logs only.
async fn cached_status(
    state: &AppState,
    host: &str,
    lookup: &Lookup,
    user: &UserRef,
    cache_key: String,
    permit: Permit,
) -> Option<UserProbe> {
    let caches = state.caches_of(lookup.platform);
    let timeout = match permit {
        Permit::Fetch(timeout) => timeout,
        Permit::CachedOnly => return caches.status_codes.get(&cache_key).await,
    };

    let fetch = fetch_user_status(state, host, lookup, user, timeout);

    if lookup.force {
        let resolved = fetch.await.ok()?;
        caches
            .status_codes
            .insert(cache_key, resolved.clone())
            .await;
        Some(resolved)
    } else {
        match caches.status_codes.try_get_with(cache_key, fetch).await {
            Ok(status) => Some(status),
            Err(err) => {
                let channel = &lookup.channel;
                let user = &user.name;
                error!("[{host}] Failed checking {channel}/{user} status: {err}");
                None
            }
        }
    }
}

/// Port of `Utils.getLogs`: probes a single instance for a channel (and
/// optionally a user)'s logs and classifies availability.
///
/// The `/list` probes are cached with `try_get_with` (see `state.rs` for the
/// TTL): concurrent requests for the same channel on the same instance
/// coalesce into a single upstream call instead of each firing their own,
/// and a failed probe is never cached — only a genuine answer (including a
/// genuinely empty list) is, so a timeout or 5xx self-heals on the very
/// next request rather than being stuck for the rest of the cache's TTL.
///
/// Takes owned arguments because `get_instance` spawns this per instance:
/// a probe that outlives the request's deadline is left running to populate
/// the cache rather than cancelled.
async fn get_logs(state: Arc<AppState>, key: String, lookup: Arc<Lookup>) -> GetLogsOutcome {
    // A binary search against the live map entry rather than a scan of it
    // (let alone a cloned-out `Vec`). Every alive instance is probed on
    // every lookup and the lists are enormous, so a linear membership test
    // made each request do a string comparison per listed channel before
    // it could touch the network. The guard is dropped before the first
    // `.await` below, so it can't hold a shard lock against `reload`'s
    // writes. See `logs/channels.rs` for how the entry is ordered.
    let caches = state.caches_of(lookup.platform);
    let (channel_known, instance_down) = match caches.instance_channels.get(&key) {
        Some(entry) => (entry.contains(&lookup.channel_id), entry.is_empty()),
        // Not loaded yet: matches the previous `unwrap_or_default()` empty
        // list — nothing known, and reported down for a banned-channel lookup.
        None => (false, true),
    };

    if !lookup.banned && !channel_known {
        return GetLogsOutcome::ChannelNotFound;
    }
    if instance_down {
        return GetLogsOutcome::Down;
    }

    // Only resolved once this instance is actually going to be queried —
    // they allocate, and the two early returns above are the common case.
    let host = state.instance_host(&key);
    let permit = match state.health.permit(&lookup.platform.health_key(host)) {
        // The adaptive timeout drops a slow host so the others can answer
        // for it, which only works while there are others: the fewer
        // archives carry the channel, the longer each gets, up to the whole
        // `LIST_TIMEOUT` for the only one. Cut short there, a cold `/list`
        // of a busy channel would read as a channel with no logs.
        Permit::Fetch(timeout) => Permit::Fetch(timeout.max(LIST_TIMEOUT / lookup.carriers.max(1))),
        permit => permit,
    };
    let list_cache_key = format!("logs:list:{key}:id-{}", lookup.channel_id);
    let link = format!("https://{key}");
    let full_link = lookup.channel_link(&key);

    let Some(user) = &lookup.user else {
        return match cached_list(&state, host, &lookup, list_cache_key, permit).await {
            Some(days) => GetLogsOutcome::ChannelOnly(Ranked {
                link,
                full_link,
                days,
            }),
            None => GetLogsOutcome::Down,
        };
    };

    let by = if user.param == "userid" {
        "id"
    } else {
        "login"
    };
    let status_cache_key = format!(
        "logs:instance:{key}:id-{}:{by}-{}",
        lookup.channel_id, user.value
    );

    // The day list and the user-availability probe are independent GETs to
    // the same host, so issue them together. Run sequentially, a cold user
    // lookup paid two full round-trips at every instance, and the slowest
    // instance set the latency of the whole fan-out.
    let (days, probe) = tokio::join!(
        cached_list(&state, host, &lookup, list_cache_key, permit),
        cached_status(&state, host, &lookup, user, status_cache_key, permit)
    );

    let Some(days) = days else {
        return GetLogsOutcome::Down;
    };
    let channel = Ranked {
        link,
        full_link,
        days,
    };

    match probe {
        Some(probe) if probe.status == 403 => GetLogsOutcome::OptedOut { link: channel.link },
        Some(probe) if probe.status / 100 == 2 => GetLogsOutcome::Available {
            user: Ranked {
                link: channel.link.clone(),
                full_link: lookup.user_link(&key, &user.name),
                days: channel.days.clone(),
            },
            channel,
            months: probe.months,
        },
        _ => GetLogsOutcome::ChannelOnly(channel),
    }
}

/// Port of `Utils.getInstance`: resolves the channel (and optional user) from
/// the instances' channel lists or Twitch GQL, ranks every alive instance by
/// log-day count, and assembles the same aggregate response shape as the
/// original.
pub async fn get_instance(
    state: &Arc<AppState>,
    platform: Platform,
    channel: &str,
    user: Option<&str>,
    force: bool,
    pretty: bool,
    pre_error: Option<String>,
) -> InstanceResult {
    let start = Instant::now();
    let mut error = pre_error;
    let mut status: u16 = 200;
    let mut down_sites = 0usize;
    let mut abandoned = 0usize;

    let mut request = RequestInfo {
        channel: None,
        user: None,
        forced: force,
    };

    if force {
        reload::load_instance_channels(state, platform, false, crate::http_client::RELOAD_TIMEOUT)
            .await;
    }

    // A channel some instance already lists is resolved from that list, so
    // only channels nobody logs cost a Twitch lookup. The lists don't say
    // whether a channel is banned, which is why the fan-out below asks the
    // instances by id: that works for a banned channel, a login doesn't.
    let known = state.known_channel(platform, channel);
    let (channel_info, user_info) = tokio::join!(
        async {
            match (known, platform) {
                (Some(c), _) => Some(RequestPersonInfo {
                    login: c.name.to_string(),
                    id: c.user_id.to_string(),
                    banned: false,
                }),
                (None, Platform::Twitch) => crate::twitch::get_info(state, channel)
                    .await
                    .ok()
                    .map(|info| (&info).into()),
                // Kick has no lookup to ask: a channel no instance lists has
                // no logs anywhere.
                (None, Platform::Kick) => None,
            }
        },
        async {
            match (user, platform) {
                (Some(u), Platform::Twitch) => Some(crate::twitch::get_info(state, u).await),
                _ => None,
            }
        }
    );

    let mut channel = channel.to_string();
    let mut banned = false;
    if let Some(info) = &channel_info {
        request.channel = Some(info.clone());
        banned = info.banned;
        if info.banned {
            channel = format!("id:{}", info.id);
        }
    } else {
        error = Some(format!("The channel does not exist: {channel}"));
    }

    let mut user_ref: Option<UserRef> = None;
    if let Some(user) = user {
        match (platform, user_info) {
            (Platform::Twitch, Some(Ok(info))) => {
                request.user = Some((&info).into());
                user_ref = Some(UserRef {
                    name: if info.banned {
                        format!("id:{}", info.id)
                    } else {
                        user.to_string()
                    },
                    param: "userid",
                    value: info.id,
                });
            }
            (Platform::Kick, _) => {
                let id = util::USER_ID_REGEX
                    .is_match(user)
                    .then(|| util::strip_id_prefix(user));
                request.user = Some(RequestPersonInfo {
                    login: if id.is_some() { "" } else { user }.to_string(),
                    id: id.unwrap_or_default().to_string(),
                    banned: false,
                });
                user_ref = Some(UserRef {
                    name: user.to_string(),
                    param: if id.is_some() { "userid" } else { "user" },
                    value: id.unwrap_or(user).to_string(),
                });
            }
            _ => {
                error = Some(format!("The user does not exist: {user}"));
            }
        }
    }
    let resolved_user: Option<String> = match &user_ref {
        Some(user) => Some(user.name.clone()),
        None => user.map(str::to_string),
    };

    let mut opt_outs: Vec<String> = Vec::new();
    let mut channel_ranked: Vec<Ranked> = Vec::new();
    let mut user_ranked: Vec<(Ranked, Arc<Vec<AvailableLogDate>>)> = Vec::new();

    if error.is_none() {
        let channel_id = channel_info
            .as_ref()
            .map(|info| info.id.clone())
            .unwrap_or_default();
        let alive = state.alive_instances(platform);
        let caches = state.caches_of(platform);
        // A banned channel is on no list, and every alive instance is asked.
        let carriers = if banned {
            alive.len()
        } else {
            alive
                .iter()
                .filter(|key| {
                    caches
                        .instance_channels
                        .get(**key)
                        .is_some_and(|entry| entry.contains(&channel_id))
                })
                .count()
        };
        let lookup = Arc::new(Lookup {
            platform,
            channel: channel.clone(),
            channel_id,
            carriers: u32::try_from(carriers).unwrap_or(u32::MAX),
            user: user_ref,
            force,
            pretty,
            banned,
        });
        // Each instance is probed on its own task rather than as one big
        // `join_all`, so a probe that is still running when the deadline
        // below expires is *left running* instead of cancelled: it finishes
        // into the shared cache, and the next request for that channel gets
        // it for free.
        let mut probes: FuturesUnordered<_> = alive
            .into_iter()
            .map(|key| tokio::spawn(get_logs(state.clone(), key.to_string(), lookup.clone())))
            .collect();

        // Until the request has an answer worth returning, the wait is bounded
        // by the hard deadline; from that point on it is bounded by the grace
        // window instead. A forced refresh is an explicit "go get me fresh
        // data" and never arms the grace window, so it waits for everything.
        let started_at = tokio::time::Instant::now();
        let soft_deadline = started_at + FANOUT_SOFT_DEADLINE;
        let mut deadline = Box::pin(tokio::time::sleep_until(started_at + FANOUT_HARD_DEADLINE));
        let mut grace_armed = force;

        while !probes.is_empty() {
            tokio::select! {
                biased;

                Some(joined) = probes.next() => {
                    match joined {
                        Ok(GetLogsOutcome::Down) => down_sites += 1,
                        Ok(GetLogsOutcome::Available { channel, user, months }) => {
                            channel_ranked.push(channel);
                            user_ranked.push((user, months));
                        }
                        Ok(GetLogsOutcome::ChannelOnly(channel)) => channel_ranked.push(channel),
                        Ok(GetLogsOutcome::ChannelNotFound) => {}
                        Ok(GetLogsOutcome::OptedOut { link }) => opt_outs.push(link),
                        Err(err) => {
                            down_sites += 1;
                            error!("[Logs] Instance probe failed: {err}");
                        }
                    }
                }
                _ = &mut deadline => break,
            }

            // Cutting the fan-out short is only worth it once there is an
            // answer to the question that was actually asked: for a user
            // lookup, channel logs alone would still report "no user logs
            // found" while a slow instance was about to say otherwise.
            let answered =
                !channel_ranked.is_empty() && (resolved_user.is_none() || !user_ranked.is_empty());
            if answered && !grace_armed {
                grace_armed = true;
                deadline
                    .as_mut()
                    .reset((tokio::time::Instant::now() + FANOUT_RESULT_GRACE).min(soft_deadline));
            }
        }

        // Stragglers count as down for this request only — they are still
        // running, and whatever they return lands in the cache.
        abandoned = probes.len();
        down_sites += abandoned;

        channel_ranked.sort_by_key(|entry| std::cmp::Reverse(entry.days.len()));
        user_ranked.sort_by_key(|(entry, _)| std::cmp::Reverse(entry.days.len()));

        if !opt_outs.is_empty() && channel_ranked.is_empty() {
            error = Some("User or channel has opted out".to_string());
            status = 403;
        } else if channel_ranked.is_empty() {
            error = Some("No channel logs found".to_string());
            status = 404;
        } else if user_ranked.is_empty() && resolved_user.is_some() {
            error = Some("No user logs found".to_string());
            status = 404;
        }
    } else {
        status = 404;
    }

    let channel_list = channel_ranked
        .first()
        .map(|entry| entry.days.clone())
        .unwrap_or_default();

    if let Some(info) = &channel_info
        && info.banned
        && !channel_ranked.is_empty()
    {
        let user_id: std::sync::Arc<str> = info.id.as_str().into();
        state.caches.unique_channels.insert(
            user_id.clone(),
            crate::logs::Channel {
                name: info.login.as_str().into(),
                user_id,
            },
        );
    }

    info!(
        "[Logs] Channel: {}{channel}{} | {:.2}ms{}",
        if platform == Platform::Kick {
            "kick:"
        } else {
            ""
        },
        resolved_user
            .as_ref()
            .map(|u| format!(" - User: {u}"))
            .unwrap_or_default(),
        start.elapsed().as_secs_f64() * 1000.0,
        if abandoned > 0 {
            format!(" | answered without {abandoned} slow instance(s)")
        } else {
            String::new()
        }
    );

    let last_updated_ms = state.last_updated_ms();
    let since = channel_list.last().cloned();
    let days = channel_list.len();
    let channel_logs = links_block(channel_ranked.iter());
    let user_logs = links_block(user_ranked.iter().map(|(entry, _)| entry));

    InstanceResult {
        error,
        status,
        instances_info: InstancesInfo {
            count: state.instances(platform).count(),
            down: down_sites,
        },
        request,
        available: Available {
            user: user_logs.count > 0,
            channel: channel_logs.count > 0,
        },
        logged_data: LoggedData {
            list: channel_list,
            days,
            since,
        },
        user_logs,
        channel_logs,
        opted_out: OptedOut {
            count: opt_outs.len(),
            instances: opt_outs,
        },
        last_updated: LastUpdated {
            unix: last_updated_ms / 1000,
            utc: util::to_utc_string(last_updated_ms),
        },
        elapsed: Elapsed::since(start),
        channel_lists: channel_ranked.into_iter().map(|entry| entry.days).collect(),
        user_lists: user_ranked.into_iter().map(|(_, months)| months).collect(),
    }
}
