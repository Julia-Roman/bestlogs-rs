use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dashmap::DashMap;
use moka::future::Cache;

use crate::config::Config;
use crate::http_client;
use crate::logs::channels::InstanceChannels;
use crate::logs::health::InstanceHealth;
use crate::logs::instance::UserProbe;
use crate::logs::search::{SearchIndex, SearchIndexBuilder};
use crate::logs::{AvailableLogDate, Channel};
use crate::platform::Platform;
use crate::twitch::TwitchUser;
use crate::util::{self, NameRef};

/// How long a `/list` (or user-availability) probe result stays cached
/// between full reloads. Matches how long rustlog itself tells clients to
/// cache the same response (`Cache-Control: max-age=600`), so we're never
/// staler than upstream already considers acceptable. Only successful
/// probes are cached (see `logs/instance.rs`) — a timeout or 5xx isn't
/// remembered, so the very next request retries instead of being stuck
/// with a bad result for up to 10 minutes.
pub const LIST_CACHE_TTL: Duration = Duration::from_secs(600);

/// Memory budgets for the request-driven caches, in **bytes** rather than
/// entry counts.
///
/// Bounding by entry count is what let this process reach ~10 GB in
/// production: an entry's *size* is unbounded, and a `list_data` value for a
/// channel with years of daily logs is a `Vec` of a few thousand
/// `AvailableLogDate`s — hundreds of kilobytes each. Capping that at 100_000
/// entries caps nothing that matters. The key space is
/// `instance × channel`, so ~6k distinct channels across ~16 instances was
/// enough to fill it, which any crawler or Chatterino mirror client reaches
/// well inside the 10-minute TTL.
///
/// These are the tuning knobs if the cache hit rate turns out to be too low
/// on a busy deployment; the total ceiling is their sum.
const LIST_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const STATUS_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const INFO_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// Per-allocation overhead charged on top of payload bytes by the weighers
/// below. An `AvailableLogDate` is three separate tiny heap allocations, so
/// counting only string lengths would understate its real footprint several
/// times over and put the budgets back to being fiction.
const ALLOC_OVERHEAD: usize = 32;

fn string_weight(value: &str) -> usize {
    value.len() + ALLOC_OVERHEAD
}

fn clamp_weight(bytes: usize) -> u32 {
    bytes.min(u32::MAX as usize) as u32
}

/// A `/list` probe of one instance for one channel: (instance key, channel id).
pub type ListKey = (String, String);

/// A user-availability probe: (instance key, channel id, the query parameter
/// the user is given by, its value).
pub type UserProbeKey = (String, String, &'static str, String);

fn list_weight(key_bytes: usize, list: &Arc<Vec<AvailableLogDate>>) -> u32 {
    let dates: usize = list
        .iter()
        .map(|date| {
            size_of::<AvailableLogDate>()
                + string_weight(&date.year)
                + string_weight(&date.month)
                + date.day.as_deref().map_or(0, string_weight)
        })
        .sum();
    clamp_weight(key_bytes + dates + ALLOC_OVERHEAD)
}

fn user_weight(key: &NameRef, user: &TwitchUser) -> u32 {
    clamp_weight(
        string_weight(key.value())
            + size_of::<TwitchUser>()
            + string_weight(&user.name)
            + string_weight(&user.login)
            + string_weight(&user.avatar)
            + string_weight(&user.id),
    )
}

pub struct Caches {
    /// Per-instance channel list; an empty one means the instance is
    /// considered down (matches the original's `instanceChannels`).
    pub instance_channels: DashMap<String, InstanceChannels>,
    /// All channels seen across every instance, keyed by Twitch user id.
    pub unique_channels: DashMap<Arc<str>, Channel>,
    /// `unique_channels` arranged for login search, rebuilt by `reload.rs`
    /// once a refresh has finished. Read as a cheap `Arc` clone, so a
    /// rebuild never blocks a search beyond the swap itself; a channel
    /// discovered mid-request (`logs/instance.rs`) is therefore searchable
    /// from the next reload rather than immediately.
    pub search_index: RwLock<Arc<SearchIndex>>,
    /// Behind an `Arc` so the ~16 per-request copies of a channel's date
    /// list (one per probed instance, plus the ranked/response copies) are
    /// refcount bumps instead of deep clones of a few thousand `String`s.
    pub list_data: Cache<ListKey, Arc<Vec<AvailableLogDate>>>,
    pub user_probes: Cache<UserProbeKey, UserProbe>,
    /// Unlike the original (which never expires this cache), a TTL is
    /// applied here to avoid unbounded growth over long uptimes.
    pub info_data: Cache<NameRef, TwitchUser>,
}

impl Caches {
    fn new() -> Caches {
        Caches {
            instance_channels: DashMap::new(),
            unique_channels: DashMap::new(),
            search_index: RwLock::new(Arc::new(SearchIndex::empty())),
            list_data: Cache::builder()
                .max_capacity(LIST_CACHE_BYTES)
                .weigher(
                    |(instance, channel): &ListKey, list: &Arc<Vec<AvailableLogDate>>| {
                        list_weight(string_weight(instance) + string_weight(channel), list)
                    },
                )
                .time_to_live(LIST_CACHE_TTL)
                .build(),
            user_probes: Cache::builder()
                .max_capacity(STATUS_CACHE_BYTES)
                .weigher(
                    |(instance, channel, _, user): &UserProbeKey, probe: &UserProbe| {
                        let key_bytes =
                            string_weight(instance) + string_weight(channel) + string_weight(user);
                        list_weight(key_bytes, &probe.months)
                    },
                )
                .time_to_live(LIST_CACHE_TTL)
                .build(),
            info_data: Cache::builder()
                .max_capacity(INFO_CACHE_BYTES)
                .weigher(user_weight)
                .time_to_live(Duration::from_secs(60 * 60))
                .build(),
        }
    }

    pub fn search_index(&self) -> Arc<SearchIndex> {
        self.search_index
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Rebuilds the login search index from `unique_channels`.
    ///
    /// The new index is built before the lock is taken, so searches keep
    /// serving the previous one for the whole build and only ever wait on
    /// the pointer swap.
    pub fn rebuild_search_index(&self) -> Arc<SearchIndex> {
        let mut builder = SearchIndexBuilder::with_capacity(self.unique_channels.len());
        for entry in self.unique_channels.iter() {
            let channel = entry.value();
            builder.push(&channel.name, &channel.user_id);
        }
        let index = builder.finish();

        let index = Arc::new(index);
        *self
            .search_index
            .write()
            .unwrap_or_else(|err| err.into_inner()) = index.clone();
        index
    }

    /// Matches `loadInstanceChannels`'s full-reload behaviour of clearing
    /// the derived list/status caches once channel lists are refreshed.
    pub fn clear_derived(&self) {
        self.list_data.invalidate_all();
        self.user_probes.invalidate_all();
    }

    /// Port of `checkInstances`: counts entries currently tracked, and how
    /// many are flagged down (an empty channel list).
    pub fn stats(&self) -> (usize, usize) {
        let count = self.instance_channels.len();
        let down = self
            .instance_channels
            .iter()
            .filter(|e| e.value().is_empty())
            .count();
        (count, down)
    }
}

pub struct AppState {
    pub config: Config,
    pub http: reqwest::Client,
    /// Per-host request-path health, driving the fan-out's circuit breaking
    /// and adaptive timeouts (see `logs/health.rs`).
    pub health: InstanceHealth,
    pub version: String,
    pub commit: String,
    /// Twitch's caches, and the Twitch user lookups.
    pub caches: Caches,
    /// Kick's channel lists and probe results. A Kick id says nothing about
    /// the Twitch user with the same number, so nothing is shared.
    pub kick: Caches,
    pub last_updated_ms: AtomicI64,
    pub started_at_ms: i64,
}

impl AppState {
    pub fn new(config: Config) -> AppState {
        AppState {
            http: http_client::build_client(config.force_ipv4),
            config,
            health: InstanceHealth::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: env!("GIT_COMMIT_HASH").to_string(),
            caches: Caches::new(),
            kick: Caches::new(),
            last_updated_ms: AtomicI64::new(util::now_ms()),
            started_at_ms: util::now_ms(),
        }
    }

    pub fn last_updated_ms(&self) -> i64 {
        self.last_updated_ms.load(Ordering::Relaxed)
    }

    pub fn mark_updated(&self) {
        self.last_updated_ms
            .store(util::now_ms(), Ordering::Relaxed);
    }

    pub fn caches_of(&self, platform: Platform) -> &Caches {
        match platform {
            Platform::Twitch => &self.caches,
            Platform::Kick => &self.kick,
        }
    }

    /// The configured instances that carry `platform`'s logs.
    pub fn instances(&self, platform: Platform) -> impl Iterator<Item = &String> {
        self.config
            .justlogs_instances
            .iter()
            .filter(move |(_, meta)| platform == Platform::Twitch || meta.kick)
            .map(|(key, _)| key)
    }

    /// The hostname actually queried for an instance: its configured
    /// `alternate`, or the instance key itself.
    pub fn instance_host<'a>(&'a self, key: &'a str) -> &'a str {
        self.config
            .justlogs_instances
            .get(key)
            .and_then(|meta| meta.alternate.as_deref())
            .unwrap_or(key)
    }

    /// Resolves a channel from the instances' own channel lists, without
    /// asking Twitch, a Kick login in any of its spellings. The lists carry
    /// no ban status.
    pub fn known_channel(&self, platform: Platform, channel: &NameRef) -> Option<Channel> {
        let caches = self.caches_of(platform);
        match channel {
            NameRef::Id(id) => caches
                .unique_channels
                .get(id.as_str())
                .map(|entry| entry.clone()),
            NameRef::Login(login) => platform.spellings(login).iter().find_map(|login| {
                caches
                    .instance_channels
                    .iter()
                    .find_map(|entry| entry.find_login(login).cloned())
            }),
        }
    }

    /// Instances not currently flagged as down (i.e. with a non-empty last
    /// loaded channel list, or not loaded yet).
    ///
    /// Borrowed from the config rather than cloned: this runs once per
    /// lookup and the keys outlive any single request.
    pub fn alive_instances(&self, platform: Platform) -> Vec<&str> {
        let caches = self.caches_of(platform);
        self.instances(platform)
            .filter(|key| {
                caches
                    .instance_channels
                    .get(*key)
                    .map(|entry| !entry.is_empty())
                    .unwrap_or(true)
            })
            .map(String::as_str)
            .collect()
    }
}
