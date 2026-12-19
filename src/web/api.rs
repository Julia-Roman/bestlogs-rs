use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;

use crate::logs::instance::{self, get_instance};
use crate::logs::mirror::{InvalidMirrorPath, MirrorOutcome, MirrorPath, mirror_request};
use crate::logs::{namehistory::get_name_history, recent_messages::get_recent_messages};
use crate::platform::Platform;
use crate::state::AppState;
use crate::stats::spawn_stats;
use crate::util::{self, NameRef};

const X_SOURCE: HeaderName = HeaderName::from_static("x-source");

fn request_url(uri: &Uri) -> String {
    uri.path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| uri.path().to_string())
}

/// The URL a request came in on. A nested route's `Uri` has lost the
/// platform's prefix, which analytics should still see.
fn full_url(platform: Platform, uri: &Uri) -> String {
    format!("{}{}", platform.path(), request_url(uri))
}

fn json_status<T: serde::Serialize>(status: StatusCode, body: T) -> Response {
    (status, Json(body)).into_response()
}

fn text_status(status: StatusCode, body: impl Into<String>) -> Response {
    let mut response = (status, body.into()).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    response
}

/// Serializes a `DashMap` in place, as a JSON object.
///
/// `/instances` and `/channels` return every channel known to every instance.
/// Collecting them into an owned map and
/// handing that to `json!` made two further full copies before the serializer
/// ever saw the data: a deep clone of every `Channel`, then a
/// `serde_json::Value` tree several times larger again, both live at once and
/// once per concurrent request. Borrowing straight from the cache costs
/// nothing but a brief per-shard read lock.
///
/// Key order follows `DashMap`'s iteration rather than the sorted order the
/// `json!` happened to produce; JSON object order is not significant and no
/// client depends on it.
struct MapEntries<'a, V>(&'a DashMap<String, V>);

impl<V: Serialize> Serialize for MapEntries<'_, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for entry in self.0.iter() {
            map.serialize_entry(entry.key(), entry.value())?;
        }
        map.end()
    }
}

/// The same, as a JSON array of just the values.
struct MapValues<'a, K, V>(&'a DashMap<K, V>);

impl<K: Eq + Hash, V: Serialize> Serialize for MapValues<'_, K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for entry in self.0.iter() {
            seq.serialize_element(entry.value())?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct InstancesStats {
    count: usize,
    down: usize,
}

#[derive(Serialize)]
struct InstancesBody<'a> {
    instances: MapEntries<'a, crate::logs::channels::InstanceChannels>,
    #[serde(rename = "instancesStats")]
    instances_stats: InstancesStats,
}

#[derive(Serialize)]
struct ChannelsBody<'a> {
    channels: MapValues<'a, Arc<str>, crate::logs::Channel>,
    #[serde(rename = "instancesStats")]
    instances_stats: InstancesStats,
}

fn with_source(mut response: Response, source: &impl serde::Serialize) -> Response {
    if let Ok(value) = serde_json::to_string(source)
        && let Ok(header_value) = value.parse()
    {
        response.headers_mut().insert(X_SOURCE, header_value);
    }
    response
}

pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    let start = std::time::Instant::now();
    let (count, down) = state.caches.stats();
    let twitch = state.caches.unique_channels.len();
    let kick = state.kick.unique_channels.len();
    let mut instances: HashMap<String, usize> = HashMap::new();
    for caches in [&state.caches, &state.kick] {
        for entry in caches.instance_channels.iter() {
            *instances.entry(entry.key().clone()).or_default() += entry.value().len();
        }
    }

    // Twitch alone decides: its lists are the ones every instance serves.
    let status = if twitch == 0 {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };

    json_status(
        status,
        json!({
            "elapsed": crate::logs::Elapsed::since(start),
            "instancesStats": { "count": count, "down": down },
            "instances": instances,
            "channels": twitch + kick,
            "platforms": { "twitch": twitch, "kick": kick },
        }),
    )
}

pub async fn instances(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    spawn_stats(
        state.clone(),
        &headers,
        &full_url(platform, &uri),
        "instances",
        json!({}),
    );

    let caches = state.caches_of(platform);
    let (count, down) = caches.stats();

    json_status(
        StatusCode::OK,
        InstancesBody {
            instances: MapEntries(&caches.instance_channels),
            instances_stats: InstancesStats { count, down },
        },
    )
}

pub async fn channels(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    spawn_stats(
        state.clone(),
        &headers,
        &full_url(platform, &uri),
        "channels",
        json!({}),
    );

    let caches = state.caches_of(platform);
    let (count, down) = caches.stats();

    json_status(
        StatusCode::OK,
        ChannelsBody {
            channels: MapValues(&caches.unique_channels),
            instances_stats: InstancesStats { count, down },
        },
    )
}

#[derive(Debug, Deserialize)]
pub struct ApiQuery {
    #[serde(default, deserialize_with = "util::deserialize_flag")]
    pretty: bool,
    #[serde(default, deserialize_with = "util::deserialize_flag")]
    plain: bool,
}

/// The channel and user a lookup route names, or the error it is rejected
/// with. The user's error wins when both are invalid, as in the original.
fn parse_lookup(
    platform: Platform,
    channel: &str,
    user: Option<&str>,
) -> Result<(NameRef, Option<NameRef>), String> {
    let user = user
        .map(|user| {
            platform
                .parse_name(user)
                .ok_or_else(|| format!("Invalid username or user ID: {user}"))
        })
        .transpose()?;
    let channel = platform
        .parse_name(channel)
        .ok_or_else(|| format!("Invalid channel or channel ID: {channel}"))?;
    Ok((channel, user))
}

/// The Umami event data for a channel (and optional user) lookup.
fn lookup_stats(channel: &str, user: Option<&str>) -> serde_json::Value {
    let mut data = json!({ "channel": channel });
    if let Some(user) = user {
        data["user"] = json!(user);
    }
    data
}

async fn api_lookup(
    state: Arc<AppState>,
    platform: Platform,
    headers: HeaderMap,
    uri: Uri,
    channel_raw: String,
    user_raw: Option<String>,
    query: ApiQuery,
) -> Response {
    let channel = util::format_username(&channel_raw);
    let user = user_raw.as_deref().map(util::format_username);

    spawn_stats(
        state.clone(),
        &headers,
        &full_url(platform, &uri),
        "api",
        lookup_stats(&channel, user.as_deref()),
    );

    let result = match parse_lookup(platform, &channel, user.as_deref()) {
        Ok((channel, user)) => {
            get_instance(
                &state,
                platform,
                &channel,
                user.as_ref(),
                false,
                query.pretty,
            )
            .await
        }
        Err(error) => instance::rejected(&state, platform, error),
    };

    if query.plain {
        let links = result.links(user.is_some());
        let body = links
            .full_link
            .first()
            .or(result.error.as_ref())
            .cloned()
            .unwrap_or_default();

        with_source(text_status(result.status, body), &links.instances)
    } else {
        json_status(result.status, result)
    }
}

pub async fn api_channel(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    Path(channel): Path<String>,
    Query(query): Query<ApiQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    api_lookup(state, platform, headers, uri, channel, None, query).await
}

pub async fn api_channel_user(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    Path((channel, user)): Path<(String, String)>,
    Query(query): Query<ApiQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    api_lookup(state, platform, headers, uri, channel, Some(user), query).await
}

fn error_redirect(status: StatusCode, message: &str) -> Response {
    let location = format!(
        "/error?code={}&message={}",
        status.as_u16(),
        urlencoding::encode(message)
    );
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

#[derive(Debug, Deserialize)]
pub struct RdrQuery {
    #[serde(default, deserialize_with = "util::deserialize_flag")]
    pretty: bool,
}

async fn rdr_lookup(
    state: Arc<AppState>,
    platform: Platform,
    headers: HeaderMap,
    channel_raw: String,
    user_raw: Option<String>,
    query: RdrQuery,
) -> Response {
    let channel = util::format_username(&channel_raw);
    let user = user_raw.as_deref().map(util::format_username);

    let Some(channel_ref) = platform.parse_name(&channel) else {
        let message = format!("Invalid channel or channel ID: {channel}");
        return error_redirect(StatusCode::BAD_REQUEST, &message);
    };
    let user_ref = match user
        .as_deref()
        .map(|user| (user, platform.parse_name(user)))
    {
        None => None,
        Some((_, Some(user))) => Some(user),
        Some((user, None)) => {
            let message = format!("Invalid username or user ID: {user}");
            return error_redirect(StatusCode::BAD_REQUEST, &message);
        }
    };

    let result = get_instance(
        &state,
        platform,
        &channel_ref,
        user_ref.as_ref(),
        false,
        query.pretty,
    )
    .await;

    if let Some(error) = &result.error {
        return error_redirect(result.status, error);
    }

    spawn_stats(
        state.clone(),
        &headers,
        &format!("{}/rdr/{channel_raw}", platform.path()),
        "rdr",
        lookup_stats(&channel, user.as_deref()),
    );

    match result.links(user.is_some()).full_link.first().cloned() {
        Some(target) => (StatusCode::FOUND, [(header::LOCATION, target)]).into_response(),
        None => error_redirect(StatusCode::NOT_FOUND, "No channel logs found"),
    }
}

pub async fn rdr_channel(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    Path(channel): Path<String>,
    Query(query): Query<RdrQuery>,
    headers: HeaderMap,
) -> Response {
    rdr_lookup(state, platform, headers, channel, None, query).await
}

pub async fn rdr_channel_user(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    Path((channel, user)): Path<(String, String)>,
    Query(query): Query<RdrQuery>,
    headers: HeaderMap,
) -> Response {
    rdr_lookup(state, platform, headers, channel, Some(user), query).await
}

pub async fn namehistory(
    State(state): State<Arc<AppState>>,
    Path(user): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let mut stat_data = json!({});
    if let Some(login) = user.strip_prefix("login:") {
        stat_data["login"] = json!(login);
    } else {
        stat_data["id"] = json!(user.strip_prefix("id:").unwrap_or(&user));
    }
    spawn_stats(
        state.clone(),
        &headers,
        &request_url(&uri),
        "namehistory",
        stat_data,
    );

    match get_name_history(&state, &user).await {
        Ok(result) => {
            let response = (StatusCode::OK, Json(result.name_history)).into_response();
            with_source(response, &result.source_instances)
        }
        Err(message) => json_status(StatusCode::BAD_REQUEST, json!({ "error": message })),
    }
}

pub async fn recent_messages(
    State(state): State<Arc<AppState>>,
    Path(channel): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let channel = util::format_username(&channel);
    spawn_stats(
        state.clone(),
        &headers,
        &request_url(&uri),
        "recent-messages",
        json!({ "channel": channel.clone() }),
    );

    let result = get_recent_messages(&state, &channel, &query, uri.query().unwrap_or("")).await;
    let source = result.instance.clone();

    let response = (result.status, Json(result)).into_response();
    with_source(response, &source)
}

/// Sends no analytics event: Chatterino-style clients hit this for every log
/// page they load, which made it ~80% of the Umami database.
pub async fn mirror(
    State(state): State<Arc<AppState>>,
    Extension(platform): Extension<Platform>,
    uri: Uri,
) -> Response {
    let request = match MirrorPath::parse(platform, &request_url(&uri)) {
        Ok(request) => request,
        Err(InvalidMirrorPath::Channel) => {
            return text_status(StatusCode::NOT_FOUND, "Invalid channel or channel ID");
        }
        Err(InvalidMirrorPath::User) => {
            return text_status(StatusCode::NOT_FOUND, "Invalid username or user ID");
        }
    };

    match mirror_request(&state, platform, &request).await {
        MirrorOutcome::NotFound { status, message } => text_status(status, message),
        MirrorOutcome::InvalidEndpoint => text_status(StatusCode::BAD_REQUEST, "Invalid endpoint"),
        MirrorOutcome::UpstreamError(err) => text_status(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Internal error - {err}"),
        ),
        MirrorOutcome::Proxied {
            status,
            content_type,
            content_length,
            body,
            source,
        } => {
            let content_type =
                content_type.unwrap_or_else(|| "application/octet-stream".to_string());
            let mut response = Response::new(body);
            *response.status_mut() = status;
            if let Ok(value) = content_type.parse() {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            // Forwarded when upstream declared one; the compression layer
            // strips it again if it ends up compressing the stream.
            if let Some(length) = content_length
                && let Ok(value) = length.to_string().parse()
            {
                response.headers_mut().insert(header::CONTENT_LENGTH, value);
            }
            if response.status().is_success() {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("public, max-age=60, s-maxage=60"),
                );
            }
            with_source(response, &source)
        }
    }
}
