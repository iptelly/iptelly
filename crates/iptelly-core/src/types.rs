use std::{
    collections::HashMap,
    sync::{Arc, atomic::AtomicBool},
    thread::JoinHandle,
};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Clone, PartialEq, Debug, Default, Deserialize, Serialize)]
pub struct Channel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    pub url: Option<String>,
    pub group: Option<String>,
    pub image: Option<String>,
    pub media_type: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    pub favorite: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tv_archive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub season_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_num: Option<i64>,
    pub hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tvg_id: Option<String>,
    pub is_adult: bool,
    // Out of 10, for movies and series from Xtream sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
}

// How many live channels, movies and series a source has.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize, Default)]
pub struct SourceCounts {
    pub channels: u64,
    pub movies: u64,
    pub series: u64,
}

// A movie or series' details, from its Xtream info page.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize, Default)]
pub struct MediaInfo {
    pub plot: Option<String>,
    pub cast: Option<String>,
    pub director: Option<String>,
    pub genre: Option<String>,
    pub year: Option<String>,
    // A movie's length, or a series' episode length.
    pub duration_secs: Option<u64>,
    pub rating: Option<f64>,
    pub backdrop: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize, Default)]
pub struct Season {
    pub id: Option<i64>,
    pub name: String,
    pub season_number: i64,
    pub image: Option<String>,
    pub series_id: u64,
    pub source_id: i64,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct SeriesEpisode {
    pub channel: Channel,
    pub season_name: String,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct SeasonDownloadInfo {
    pub series_name: String,
    pub episodes: Vec<Channel>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct Source {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    // An M3U URL source's playlist link, or an Xtream source's server
    // ("http://host:port").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    // Backups for url, tried in order when it doesn't answer (see urls()).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_2: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_3: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    pub source_type: u8,
    pub use_tvg_id: Option<bool>,
    pub enabled: bool,
    pub user_agent: Option<String>,
    pub max_streams: Option<u8>,
    pub stream_user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_updated: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epg_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epg_retention_days: Option<u16>,
    // Xtream: what live channels play as, "ts" (MPEG-TS) or "m3u8" (HLS).
    // Unset is MPEG-TS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    // Xtream: whether an update loads the TV channels, and the movies and
    // series. Unset is yes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_live: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_vod: Option<bool>,
    // The local IP address the source's traffic binds to, in place of the
    // one in Settings > Network interface. Unset uses that setting, and
    // utils::SYSTEM_INTERFACE lets the system pick whatever it says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_interface: Option<String>,
    // Stalker: the MAC address the portal knows the account by, and the
    // serial number and device ID to send in place of the ones made from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

impl Source {
    /// The source's URLs in the order they're tried, blank ones left out.
    pub fn urls(&self) -> Vec<String> {
        [&self.url, &self.url_2, &self.url_3]
            .into_iter()
            .flatten()
            .map(|url| url.trim())
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .collect()
    }
}

// An Xtream account's expiry (a Unix time; None for one that doesn't
// expire) and how many streams it can play at once.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct XtreamAccount {
    pub expires: Option<i64>,
    pub max_connections: Option<u32>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct XtreamStatus {
    pub user_info: XtreamStatusUserInfo,
    #[serde(default)]
    pub server_info: Option<XtreamServerInfo>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct XtreamStatusUserInfo {
    pub exp_date: serde_json::Value,
    #[serde(default)]
    pub max_connections: serde_json::Value,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct XtreamServerInfo {
    pub timezone: Option<String>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct Settings {
    pub recording_path: Option<String>,
    pub mpv_params: Option<String>,
    pub use_stream_caching: Option<bool>,
    pub default_view: Option<u8>,
    pub volume: Option<u8>,
    pub refresh_on_start: Option<bool>,
    pub restream_port: Option<u16>,
    pub enable_tray_icon: Option<bool>,
    pub zoom: Option<u16>,
    pub default_sort: Option<u8>,
    pub enable_hwdec: Option<bool>,
    pub always_ask_save: Option<bool>,
    pub enable_gpu: Option<bool>,
    // "modern" (default, unset) or "classic" - toggles which CSS custom
    // property values apply, see styles.css's :root[data-theme="classic"].
    pub theme: Option<String>,
    // "mpv" (default, unset) or "vlc" - which player handles playback.
    // Recording always uses mpv regardless of this.
    pub player: Option<String>,
    pub vlc_params: Option<String>,
    // A literal local IP address (not an interface name) outgoing traffic
    // binds to: HTTP requests (playlists, EPG, downloads, images) and the
    // streams mpv and ffmpeg open. A source's own network_interface takes
    // its place for that source - see utils::local_address().
    pub network_interface: Option<String>,
    // Skips loading channel/movie/series poster images and EPG data.
    pub lightweight_mode: Option<bool>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct Filters {
    pub query: Option<String>,
    pub source_ids: Vec<i64>,
    pub media_types: Option<Vec<u8>>,
    pub view_type: u8,
    pub page: u8,
    pub series_id: Option<i64>,
    pub group_id: Option<i64>,
    pub use_keywords: bool,
    pub sort: u8,
    pub season: Option<i64>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize, Default)]
pub struct ChannelHttpHeaders {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<i64>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    pub http_origin: Option<String>,
    pub ignore_ssl: Option<bool>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct CustomChannel {
    pub data: Channel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<ChannelHttpHeaders>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct Group {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub name: String,
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<i64>,
    pub hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<u8>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct IdName {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct CustomChannelExtraData {
    pub headers: Option<ChannelHttpHeaders>,
    pub group: Option<Group>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct ExportedGroup {
    pub group: Group,
    pub channels: Vec<CustomChannel>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct ExportedSource {
    pub source: Source,
    pub groups: Vec<ExportedGroup>,
    pub channels: Vec<CustomChannel>,
}

// One entry per configured source in a whole-app export (Settings > Export
// data) - unlike ExportedSource above (which captures a *custom* source's
// own groups/channels, for sharing one playlist with someone else), this
// just carries the source's own config plus whichever of its channels/
// groups carry a favourite/history/hidden flag or custom headers, reusing
// the exact same name-keyed preserve mechanism a refresh already uses to
// survive its own delete-and-reinsert (see sql::get_preserve/
// restore_preserve) - a fresh import has no matching ids yet either.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct ExportedSourceData {
    pub source: Source,
    pub preserve: Vec<ChannelPreserve>,
}

// Whole-app backup produced by Settings > Export data: every configured
// source (credentials included - see sql::import_source_full), their
// favourites/history/hidden channels+categories, general settings, the
// adult PIN (as its already-hashed form, never the plaintext PIN), and
// download history (metadata only - never the downloaded files themselves).
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct AppDataExport {
    pub version: u32,
    pub settings: Settings,
    pub adult_pin_hash: Option<String>,
    pub sources: Vec<ExportedSourceData>,
    pub downloads: Vec<DownloadHistoryItem>,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct EPG {
    pub epg_id: String,
    pub title: String,
    pub description: String,
    pub start_time: String,
    pub start_timestamp: i64,
    pub end_time: String,
    pub end_timestamp: i64,
    pub timeshift_url: Option<String>,
    pub has_archive: bool,
    pub now_playing: bool,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct EPGNotify {
    pub epg_id: String,
    pub title: String,
    pub start_timestamp: i64,
    pub channel_name: String,
}

#[derive(Debug, Default)]
pub struct AppState {
    pub notify_stop: Arc<AtomicBool>,
    pub thread_handle: Option<JoinHandle<Result<(), anyhow::Error>>>,
    pub restream_stop_signal: Arc<AtomicBool>,

    pub play_stop: HashMap<i64, IndexMap<String, CancellationToken>>,
    // Explicit user pause/cancel for downloads, separate from play_stop
    // above (which still handles eviction by handle_max_streams's
    // per-source connection cap, unchanged) - keyed by download_id, one
    // entry per currently-running download.
    pub download_controls: HashMap<String, tokio::sync::watch::Sender<DownloadControl>>,
    // Set for the remainder of this run once the correct adult PIN is
    // entered (see settings::verify_adult_pin) - deliberately never
    // persisted, so it always resets back to locked on app restart.
    pub adult_unlocked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadControl {
    Running,
    Pause,
    Cancel,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct DownloadHistoryItem {
    pub id: String,
    pub channel_id: Option<i64>,
    pub source_id: Option<i64>,
    pub name: String,
    pub path: String,
    pub status: String,
    pub downloaded_bytes: i64,
    pub total_bytes: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

// Emitted on the "progress-{download_id}" event - byte counts included
// alongside the percentage so the UI can show a "123 MB / 1.2 GB" style
// readout, not just a bare percentage.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct DownloadProgress {
    pub progress: f64,
    pub downloaded_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct NetworkInfo {
    pub port: u16,
    pub local_ips: Vec<String>,
    pub wan_ip: String,
}

// A pickable local interface/address for Settings > Network interface -
// distinct from NetworkInfo above, which is about the re-stream feature's
// LAN-facing address, not which local address outgoing requests bind to.
#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct NetworkInterface {
    pub name: String,
    pub ip: String,
}

#[derive(Clone, PartialEq, Debug, Deserialize, Serialize)]
pub struct ChannelPreserve {
    pub name: String,
    pub favorite: bool,
    pub last_watched: Option<usize>,
    pub hidden: Option<bool>,
    #[serde(default)]
    pub is_group: bool,
    // Refreshing a source deletes and re-inserts all of its channels with
    // new ids (see sql::wipe/restore_preserve) - without carrying custom
    // headers across that too, any per-channel User-Agent/Referrer/Origin/
    // ignore_ssl override was silently lost on every refresh, since
    // channel_http_headers is keyed by the now-deleted old channel id.
    #[serde(default)]
    pub headers: Option<ChannelHttpHeaders>,
}
