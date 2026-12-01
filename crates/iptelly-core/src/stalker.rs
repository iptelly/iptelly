// Stalker (Ministra) portals: the middleware MAG-style set-top boxes log in
// to. A box is known to the portal by its MAC address, which it sends in a
// cookie, with a serial number and device ID made from it; the portal
// answers with a token for the rest of the session.
//
// Channels, films and episodes have no stream URL of their own, only a
// "cmd" that the portal turns into a short-lived link when it's played
// (create_link). They're stored as stalker: links (see Link) and opened
// through stream_url.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::{StreamExt, stream};
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, COOKIE, REFERER};
use rusqlite::Transaction;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::join;
use tokio::sync::Mutex;
use url::{Url, form_urlencoded};

use crate::types::{Channel, ChannelPreserve, Season, Source};
use crate::{failover, log, media_type, sql};

/// The user agent of a MAG box, which portals often insist on. A source's
/// own user agent replaces it.
pub const USER_AGENT: &str = "Mozilla/5.0 (QtEmbedded; U; Linux; C) AppleWebKit/533.3 \
     (KHTML, like Gecko) MAG200 stbapp ver: 2 rev: 250 Safari/533.3";
const X_USER_AGENT: &str = "Model: MAG250; Link: WiFi";
const MODEL: &str = "MAG250";
const FIRMWARE: &str = "ImageDescription: 0.2.18-r23-250; ImageDate: Wed Aug 29 10:49:53 EEST \
     2018; PORTAL version: 5.6.2; API Version: JS API version: 343; STB API version: 146; \
     Player Engine version: 0x58c";

const SCHEME: &str = "stalker:";
const LIVE: &str = "itv";
const VOD: &str = "vod";
const SERIES: &str = "series";
const VOD_SERIES: &str = "vod-series";
// The "all" category every list has, which repeats the others.
const ALL: &str = "*";
// Pages are asked for this many at a time, and so are categories, so a
// refresh has at most PAGE_REQUESTS * CATEGORY_REQUESTS requests open.
const PAGE_REQUESTS: usize = 3;
const CATEGORY_REQUESTS: usize = 2;

// How many channels, films and series the portal has sent since a load
// began, for showing progress.
static LOADED: AtomicU64 = AtomicU64::new(0);

fn count_loaded(items: usize) {
    LOADED.fetch_add(items as u64, Ordering::Relaxed);
}

/// How many channels, films and series the load under way has received so
/// far. Loads of two portals at once share the count.
pub fn loaded() -> u64 {
    LOADED.load(Ordering::Relaxed)
}
// What portals send when they don't say how many items a page has.
const DEFAULT_PAGE_ITEMS: u64 = 14;
// A list that claims more pages than this is cut short.
const MAX_PAGES: u64 = 5000;

/// `mac` as portals want it ("00:1A:79:12:34:AB"), from any of the usual
/// ways of writing one. None if it isn't a MAC address.
pub fn normalize_mac(mac: &str) -> Option<String> {
    let hex: String = mac
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect();
    if hex.len() != 12 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_uppercase();
    let pairs: Vec<&str> = (0..12).step_by(2).map(|i| &hex[i..i + 2]).collect();
    Some(pairs.join(":"))
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

// What the portal is told about the box. The serial number and device ID
// are made from the MAC unless the source gives its own, for portals that
// check them against a real box's.
struct Device {
    mac: String,
    serial: String,
    device_id: String,
    signature: String,
}

impl Device {
    fn of(source: &Source) -> Result<Device> {
        let mac = source
            .mac_address
            .as_deref()
            .and_then(normalize_mac)
            .context("The source needs a MAC address, like 00:1A:79:12:34:AB")?;
        let given = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let serial =
            given(&source.serial_number).unwrap_or_else(|| sha256_hex(&mac)[..13].to_string());
        let device_id = given(&source.device_id).unwrap_or_else(|| sha256_hex(&mac));
        let signature = sha256_hex(&format!("{serial}{mac}"));
        Ok(Device {
            mac,
            serial,
            device_id,
            signature,
        })
    }

    fn cookie(&self) -> String {
        let mac: String = form_urlencoded::byte_serialize(self.mac.as_bytes()).collect();
        format!("mac={mac}; stb_lang=en; timezone=UTC")
    }
}

/// Where a portal's API might be, for an address as providers give it: often
/// the box's start page (".../c/"), sometimes the API itself. Most portals
/// answer at /portal.php or /stalker_portal/server/load.php.
pub fn api_candidates(portal: &str) -> Vec<String> {
    let portal = portal.trim();
    let with_scheme = if portal.contains("://") {
        portal.to_string()
    } else {
        format!("http://{portal}")
    };
    let Ok(url) = Url::parse(&with_scheme) else {
        return Vec::new();
    };
    let origin = url.origin();
    if !origin.is_tuple() {
        return Vec::new();
    }
    let origin = origin.ascii_serialization();
    let path = url.path().trim_end_matches('/');
    let mut candidates = Vec::new();
    let folder = if path.ends_with(".php") {
        candidates.push(format!("{origin}{path}"));
        ""
    } else {
        path.strip_suffix("/c").unwrap_or(path)
    };
    for folder in [folder, ""] {
        for api in [
            "/portal.php",
            "/server/load.php",
            "/stalker_portal/server/load.php",
        ] {
            let candidate = format!("{origin}{folder}{api}");
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

// The page a box loads the portal from, which it sends as the referrer.
fn start_page(api: &str) -> String {
    let folder = api
        .strip_suffix("/server/load.php")
        .or_else(|| api.rsplit_once('/').map(|(folder, _)| folder))
        .unwrap_or(api);
    format!("{folder}/c/")
}

/// A stored link to something on a portal.
#[derive(Clone, PartialEq, Debug)]
pub enum Link {
    /// A channel (module "itv") or a film or episode ("vod"), played through
    /// create_link. An episode of a film-list series has its number.
    Play {
        module: String,
        cmd: String,
        episode: Option<u32>,
    },
    /// A series from the portal's series list, by its id.
    Series { id: String },
    /// A series in the film list, with its episodes' numbers.
    VodSeries { cmd: String, episodes: Vec<u32> },
}

/// Whether `url` is a stored Stalker link rather than one a player can open.
pub fn is_link(url: &str) -> bool {
    url.starts_with(SCHEME)
}

impl Link {
    pub fn parse(url: &str) -> Option<Link> {
        let (kind, query) = url.strip_prefix(SCHEME)?.split_once('?')?;
        let args: HashMap<String, String> = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        let arg = |name: &str| args.get(name).cloned();
        match kind {
            LIVE | VOD => Some(Link::Play {
                module: kind.to_string(),
                cmd: arg("cmd")?,
                episode: arg("series").and_then(|n| n.parse().ok()),
            }),
            SERIES => Some(Link::Series { id: arg("id")? }),
            VOD_SERIES => Some(Link::VodSeries {
                cmd: arg("cmd")?,
                episodes: arg("episodes")?
                    .split(',')
                    .filter_map(|n| n.parse().ok())
                    .collect(),
            }),
            _ => None,
        }
    }

    pub fn to_url(&self) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        let kind = match self {
            Link::Play {
                module,
                cmd,
                episode,
            } => {
                query.append_pair("cmd", cmd);
                if let Some(episode) = episode {
                    query.append_pair("series", &episode.to_string());
                }
                module.as_str()
            }
            Link::Series { id } => {
                query.append_pair("id", id);
                SERIES
            }
            Link::VodSeries { cmd, episodes } => {
                let episodes: Vec<String> = episodes.iter().map(u32::to_string).collect();
                query.append_pair("cmd", cmd);
                query.append_pair("episodes", &episodes.join(","));
                VOD_SERIES
            }
        };
        format!("{SCHEME}{kind}?{}", query.finish())
    }
}

/// The id a Stalker series' seasons and episodes are stored under, made
/// from its link since portals' series ids aren't always numbers. Always
/// fits an i64, as the database and the UI keep it.
pub fn series_key(url: &str) -> u64 {
    // FNV-1a, which stays the same from one run to the next.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash & i64::MAX as u64
}

#[derive(Deserialize)]
struct Envelope<T> {
    js: T,
}

#[derive(Deserialize)]
struct Handshake {
    #[serde(default)]
    token: String,
}

#[derive(Deserialize, Default)]
struct Category {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    censored: Value,
}

#[derive(Deserialize, Default)]
struct Page {
    #[serde(default)]
    total_items: Value,
    #[serde(default)]
    max_page_items: Value,
    #[serde(default)]
    data: Value,
}

impl Page {
    // Entries that aren't what an item looks like are skipped, rather than
    // losing the whole page.
    fn items(self) -> Vec<Item> {
        match self.data {
            Value::Array(items) => items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
struct Item {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    logo: Option<String>,
    #[serde(default)]
    screenshot_uri: Option<String>,
    #[serde(default)]
    tv_genre_id: Value,
    #[serde(default)]
    xmltv_id: Option<String>,
    #[serde(default)]
    censored: Value,
    #[serde(default)]
    is_series: Value,
    // A series' episode numbers.
    #[serde(default)]
    series: Value,
    #[serde(default)]
    series_number: Value,
    #[serde(default)]
    rating_imdb: Value,
}

#[derive(Deserialize)]
struct CreatedLink {
    #[serde(default)]
    cmd: String,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn number(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

// Portals send flags as true, 1 or "1".
fn flag(value: &Value) -> bool {
    value.as_bool().unwrap_or_else(|| number(value) == Some(1))
}

fn episode_numbers(value: &Value) -> Vec<u32> {
    match value {
        Value::Array(numbers) => numbers
            .iter()
            .filter_map(number)
            .filter_map(|n| u32::try_from(n).ok())
            .collect(),
        _ => Vec::new(),
    }
}

// The URL in a cmd, which comes after the player's name ("ffmpeg http://...").
fn stream_in(cmd: &str) -> Option<String> {
    cmd.split_whitespace()
        .find(|part| part.contains("://"))
        .map(str::to_string)
}

fn preview(text: &str) -> String {
    text.chars().take(200).collect()
}

// A logged-in connection to a portal.
struct Session {
    client: Client,
    api: String,
    referer: String,
    cookie: String,
    token: String,
    // The source's settings the session was made with, so one made before
    // the source was edited isn't used.
    made_for: String,
}

impl Session {
    async fn call<T: DeserializeOwned>(&self, params: &[(&'static str, String)]) -> Result<T> {
        request(
            &self.client,
            &self.api,
            &self.referer,
            &self.cookie,
            Some(&self.token),
            params,
        )
        .await
    }

    // An image path on the portal as a whole URL. Bare file names can't be
    // placed, so they're left out.
    fn image(&self, path: Option<&str>) -> Option<String> {
        let path = path?.trim();
        if path.contains("://") {
            return Some(path.to_string());
        }
        if !path.starts_with('/') {
            return None;
        }
        let origin = Url::parse(&self.api).ok()?.origin().ascii_serialization();
        Some(format!("{origin}{path}"))
    }

    // Every page of a list, the first page saying how many there are.
    async fn all_pages(&self, params: &[(&'static str, String)]) -> Result<Vec<Item>> {
        let with_page = |page: u64| {
            let mut params = params.to_vec();
            params.push(("p", page.to_string()));
            params
        };
        let first: Page = self.call(&with_page(1)).await?;
        let per_page = number(&first.max_page_items)
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_PAGE_ITEMS);
        let pages = number(&first.total_items)
            .unwrap_or(0)
            .div_ceil(per_page)
            .min(MAX_PAGES);
        let mut items = first.items();
        count_loaded(items.len());
        let rest: Vec<Result<Vec<Item>>> = stream::iter(2..=pages)
            .map(|page| {
                let params = with_page(page);
                async move {
                    let items = self.call::<Page>(&params).await?.items();
                    count_loaded(items.len());
                    Ok(items)
                }
            })
            .buffered(PAGE_REQUESTS)
            .collect()
            .await;
        for page in rest {
            match page {
                Ok(page) => items.extend(page),
                Err(e) => log::log(format!("Skipped a page of a Stalker list: {e:?}")),
            }
        }
        Ok(items)
    }
}

// The HTTP status of a portal's refusal.
#[derive(Debug)]
struct HttpStatus(u16);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

// A portal that's too busy (429, 5xx) or slow to answer, which may answer
// if asked again. A server that can't be reached isn't retried, so the
// source's next one is tried instead.
fn worth_retrying(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        if let Some(HttpStatus(status)) = cause.downcast_ref::<HttpStatus>() {
            return *status == 429 || *status >= 500;
        }
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_timeout() && !e.is_connect())
    })
}

// A request asked again after each of these waits while worth_retrying.
// Portals refuse pages when asked for too many at once, which a refresh
// does.
const RETRY_WAITS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];
// How long a request can take before it's given up on (and retried).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

async fn request<T: DeserializeOwned>(
    client: &Client,
    api: &str,
    referer: &str,
    cookie: &str,
    token: Option<&str>,
    params: &[(&'static str, String)],
) -> Result<T> {
    let mut waits = RETRY_WAITS.iter();
    loop {
        match request_once(client, api, referer, cookie, token, params).await {
            Err(e) if worth_retrying(&e) => match waits.next() {
                Some(wait) => {
                    log::log(format!("Asking the portal again in {wait:?}: {e:#}"));
                    tokio::time::sleep(*wait).await;
                }
                None => return Err(e),
            },
            result => return result,
        }
    }
}

async fn request_once<T: DeserializeOwned>(
    client: &Client,
    api: &str,
    referer: &str,
    cookie: &str,
    token: Option<&str>,
    params: &[(&'static str, String)],
) -> Result<T> {
    let mut url = Url::parse(api)?;
    url.query_pairs_mut()
        .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())))
        .append_pair("JsHttpRequest", "1-xml");
    let what = params
        .iter()
        .find(|(name, _)| *name == "action")
        .map_or("a request", |(_, action)| action.as_str());
    // Only the action: the query has the device's serial number and IDs.
    log::log(format!("Stalker request to {api}: {what}"));
    let mut request = client
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .header(COOKIE, cookie)
        .header(REFERER, referer)
        .header("X-User-Agent", X_USER_AGENT);
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(anyhow::Error::new(HttpStatus(status.as_u16()))
            .context(format!("The portal refused {what}: {}", preview(&body))));
    }
    let envelope: Envelope<T> = serde_json::from_str(&body).map_err(|e| {
        anyhow!(
            "The portal's answer to {what} wasn't understood ({e}). It said: {}",
            preview(&body)
        )
    })?;
    Ok(envelope.js)
}

fn user_agent(source: &Source) -> String {
    source
        .user_agent
        .as_deref()
        .map(str::trim)
        .filter(|ua| !ua.is_empty())
        .unwrap_or(USER_AGENT)
        .to_string()
}

fn made_for(source: &Source) -> String {
    format!(
        "{:?}",
        (
            source.urls(),
            &source.mac_address,
            &source.serial_number,
            &source.device_id,
            &source.user_agent,
            &source.network_interface,
        )
    )
}

// A refused or unreachable server, rather than a portal that isn't at
// that address: no use trying the server's other API addresses.
fn unreachable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.is_connect() || e.is_timeout())
}

async fn login(source: &Source) -> Result<Session> {
    let device = Device::of(source)?;
    let client = crate::utils::new_http_client(&user_agent(source), Some(source))?;
    let cookie = device.cookie();
    let (_, session) = failover::first_working(source.id, source.urls(), |server| {
        let (client, device, cookie) = (&client, &device, &cookie);
        async move {
            let candidates = api_candidates(&server);
            if candidates.is_empty() {
                bail!("{server} isn't a portal address");
            }
            let mut failures = Vec::new();
            for api in candidates {
                match login_at(client, &api, device, cookie).await {
                    Ok(session) => return Ok(session),
                    Err(e) if unreachable(&e) => return Err(e),
                    Err(e) => failures.push(format!("{api}: {e:#}")),
                }
            }
            bail!("No portal answered at {server}:\n{}", failures.join("\n"))
        }
    })
    .await?;
    Ok(Session {
        made_for: made_for(source),
        ..session
    })
}

async fn login_at(client: &Client, api: &str, device: &Device, cookie: &str) -> Result<Session> {
    let referer = start_page(api);
    let handshake: Handshake = request(
        client,
        api,
        &referer,
        cookie,
        None,
        &[
            ("type", "stb".into()),
            ("action", "handshake".into()),
            ("token", String::new()),
            ("prehash", "0".into()),
        ],
    )
    .await?;
    if handshake.token.is_empty() {
        bail!("The portal didn't give a token");
    }
    let session = Session {
        client: client.clone(),
        api: api.to_string(),
        referer,
        cookie: cookie.to_string(),
        token: handshake.token,
        made_for: String::new(),
    };
    // The profile is what tells the portal which box this is. Some portals
    // work without it, so only a blocked account stops here.
    let metrics = serde_json::json!({
        "mac": device.mac,
        "sn": device.serial,
        "model": MODEL,
        "type": "STB",
        "uid": device.device_id,
        "random": "",
    });
    let profile: Result<Value> = session
        .call(&[
            ("type", "stb".into()),
            ("action", "get_profile".into()),
            ("hd", "1".into()),
            ("ver", FIRMWARE.into()),
            ("num_banks", "2".into()),
            ("sn", device.serial.clone()),
            ("stb_type", MODEL.into()),
            ("client_type", "STB".into()),
            ("image_version", "218".into()),
            ("video_out", "hdmi".into()),
            ("device_id", device.device_id.clone()),
            ("device_id2", device.device_id.clone()),
            ("signature", device.signature.clone()),
            ("auth_second_step", "1".into()),
            ("hw_version", "1.7-BD-00".into()),
            ("not_valid_token", "0".into()),
            ("metrics", metrics.to_string()),
            ("api_signature", "262".into()),
            ("prehash", "0".into()),
            ("timestamp", chrono::Utc::now().timestamp().to_string()),
        ])
        .await;
    match profile {
        Ok(profile) => {
            if let Some(message) = profile.get("block_msg").and_then(text) {
                bail!("The portal blocked this device: {message}");
            }
        }
        Err(e) => log::log(format!("The portal didn't send a profile: {e:?}")),
    }
    Ok(session)
}

static SESSIONS: LazyLock<Mutex<HashMap<i64, Arc<Session>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// The source's session: the one already open, or a new one when there's
// none, it was made before the source changed, or `fresh` asks for one.
async fn session(source: &Source, fresh: bool) -> Result<Arc<Session>> {
    if !fresh
        && let Some(id) = source.id
        && let Some(session) = SESSIONS.lock().await.get(&id)
        && session.made_for == made_for(source)
    {
        return Ok(session.clone());
    }
    let session = Arc::new(login(source).await?);
    if let Some(id) = source.id {
        SESSIONS.lock().await.insert(id, session.clone());
    }
    Ok(session)
}

// A call on the source's session, logging in again once if it fails,
// since tokens expire.
async fn call<T: DeserializeOwned>(
    source: &Source,
    params: &[(&'static str, String)],
) -> Result<T> {
    match session(source, false).await?.call(params).await {
        Ok(value) => Ok(value),
        Err(e) => {
            log::log(format!("Logging in to the portal again after: {e:#}"));
            session(source, true).await?.call(params).await
        }
    }
}

// Every page of a list on the source's session, logging in again once if
// the first page fails.
async fn all_pages(source: &Source, params: &[(&'static str, String)]) -> Result<Vec<Item>> {
    match session(source, false).await?.all_pages(params).await {
        Ok(items) => Ok(items),
        Err(e) => {
            log::log(format!("Logging in to the portal again after: {e:#}"));
            session(source, true).await?.all_pages(params).await
        }
    }
}

/// The URL a player opens for a stored Play link: a fresh one from the
/// portal, or, if the portal won't make one, the URL in the link itself
/// when it's a real one.
pub async fn stream_url(source: &Source, url: &str) -> Result<String> {
    let Some(Link::Play {
        module,
        cmd,
        episode,
    }) = Link::parse(url)
    else {
        bail!("This isn't something a Stalker portal can play");
    };
    let mut params = vec![
        ("type", module),
        ("action", "create_link".to_string()),
        ("cmd", cmd.clone()),
        ("forced_storage", "0".to_string()),
        ("disable_ad", "0".to_string()),
        ("download", "0".to_string()),
    ];
    if let Some(episode) = episode {
        params.push(("series", episode.to_string()));
    }
    let created = call::<CreatedLink>(source, &params).await;
    let direct = stream_in(&cmd).filter(|url| !url.contains("://localhost"));
    match created {
        Ok(link) => match stream_in(&link.cmd) {
            Some(url) => Ok(url),
            None => direct.context("The portal didn't give a link to play"),
        },
        Err(e) => direct.ok_or(e),
    }
}

/// Loads a portal's channels, films and series into the database: a new
/// source, or, with `wipe`, a refresh of an existing one.
pub async fn get_stalker(mut source: Source, wipe: bool) -> Result<()> {
    LOADED.store(0, Ordering::Relaxed);
    let session = session(&source, true).await?;
    let live_on = source.include_live != Some(false);
    let vod_on = source.include_vod != Some(false);
    let (live, films, series) = join!(
        async {
            match live_on {
                true => live(&session).await,
                false => Ok(Vec::new()),
            }
        },
        async {
            match vod_on {
                true => films(&session).await,
                false => Ok(Vec::new()),
            }
        },
        async {
            match vod_on {
                true => series_list(&session).await,
                false => Ok(Vec::new()),
            }
        },
    );
    let mut channels = Vec::new();
    let mut failures = Vec::new();
    for (what, list) in [("channels", live), ("films", films), ("series", series)] {
        match list {
            Ok(list) => channels.extend(list),
            Err(e) => {
                log::log(format!("Failed to load the portal's {what}: {e:?}"));
                failures.push(format!("Failed to load the {what}: {e:#}"));
            }
        }
    }
    if failures.len() == 3 {
        bail!(
            "Couldn't load '{}' from the portal:\n{}",
            source.name,
            failures.join("\n")
        );
    }
    if channels.is_empty() {
        bail!(
            "The portal sent no channels, films or series for '{}'. Check that the MAC address \
             is the one your provider registered.",
            source.name
        );
    }
    let mut sql = sql::get_conn()?;
    let tx = sql.transaction()?;
    let mut preserve: Vec<ChannelPreserve> = Vec::new();
    if wipe {
        let id = source.id.context("no source id")?;
        preserve = sql::get_preserve(&tx, id).unwrap_or_default();
        preserve.extend(sql::consume_pending_preserve(&tx, id)?);
        sql::wipe(&tx, id)?;
    } else {
        source.id = Some(sql::create_or_find_source_by_name(&tx, &source)?);
    }
    let source_id = source.id.context("no source id")?;
    store(&tx, channels, source_id)?;
    if wipe {
        sql::restore_preserve(&tx, source_id, preserve)?;
    }
    sql::analyze(&tx)?;
    tx.commit()?;
    Ok(())
}

// Each kind's categories are stored on their own, as Xtream's are, since a
// portal can have a TV and a film category of the same name.
fn store(tx: &Transaction, mut channels: Vec<Channel>, source_id: i64) -> Result<()> {
    for kind in [media_type::LIVESTREAM, media_type::MOVIE, media_type::SERIE] {
        let mut groups = HashMap::new();
        let mut of_kind = Vec::new();
        for mut channel in channels.extract_if(.., |c| c.media_type == kind) {
            channel.source_id = Some(source_id);
            sql::set_channel_group_id(&mut groups, &mut channel, tx, &source_id)
                .unwrap_or_else(|e| log::log(format!("{e:?}")));
            of_kind.push(channel);
        }
        sql::insert_channels_batch(tx, &of_kind)?;
    }
    Ok(())
}

async fn categories(session: &Session, module: &str) -> Result<Vec<(String, String, bool)>> {
    let action = if module == LIVE {
        "get_genres"
    } else {
        "get_categories"
    };
    let categories: Vec<Category> = session
        .call(&[("type", module.to_string()), ("action", action.to_string())])
        .await?;
    Ok(categories
        .into_iter()
        .filter_map(|c| {
            let id = text(&c.id).filter(|id| id != ALL)?;
            let title = c
                .title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())?;
            Some((id, title, flag(&c.censored)))
        })
        .collect())
}

fn blank_channel(item: &Item, media_type: u8, group: Option<String>) -> Option<Channel> {
    Some(Channel {
        name: item.name.as_deref()?.trim().to_string(),
        media_type,
        group,
        stream_id: number(&item.id),
        hidden: Some(false),
        is_adult: flag(&item.censored),
        ..Default::default()
    })
    .filter(|channel| !channel.name.is_empty())
}

async fn live(session: &Session) -> Result<Vec<Channel>> {
    let genres: HashMap<String, (String, bool)> = categories(session, LIVE)
        .await
        .unwrap_or_else(|e| {
            log::log(format!("The portal sent no TV categories: {e:?}"));
            Vec::new()
        })
        .into_iter()
        .map(|(id, title, adult)| (id, (title, adult)))
        .collect();
    // Most portals send every channel at once; the rest page through them.
    let all: Result<Page> = session
        .call(&[
            ("type", LIVE.to_string()),
            ("action", "get_all_channels".to_string()),
        ])
        .await;
    let items = match all.map(Page::items) {
        Ok(items) if !items.is_empty() => {
            count_loaded(items.len());
            items
        }
        _ => {
            session
                .all_pages(&[
                    ("type", LIVE.to_string()),
                    ("action", "get_ordered_list".to_string()),
                    ("genre", ALL.to_string()),
                    ("sortby", "number".to_string()),
                ])
                .await?
        }
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let genre = text(&item.tv_genre_id).and_then(|id| genres.get(&id));
            let mut channel = blank_channel(
                item,
                media_type::LIVESTREAM,
                genre.map(|(title, _)| title.clone()),
            )?;
            channel.url = Some(
                Link::Play {
                    module: LIVE.to_string(),
                    cmd: item.cmd.clone()?,
                    episode: None,
                }
                .to_url(),
            );
            channel.image = session.image(item.logo.as_deref());
            channel.tvg_id = item.xmltv_id.clone().filter(|id| !id.trim().is_empty());
            channel.is_adult |= genre.is_some_and(|(_, adult)| *adult);
            Some(channel)
        })
        .collect())
}

// Each of a module's categories with its items, a few categories at a time.
async fn by_category(session: &Session, module: &str) -> Result<Vec<(String, bool, Vec<Item>)>> {
    let categories = categories(session, module).await?;
    let lists: Vec<(String, bool, Result<Vec<Item>>)> = stream::iter(categories)
        .map(|(id, title, adult)| async move {
            let items = session
                .all_pages(&[
                    ("type", module.to_string()),
                    ("action", "get_ordered_list".to_string()),
                    ("category", id),
                    ("sortby", "added".to_string()),
                ])
                .await;
            (title, adult, items)
        })
        .buffer_unordered(CATEGORY_REQUESTS)
        .collect()
        .await;
    Ok(lists
        .into_iter()
        .filter_map(|(title, adult, items)| match items {
            Ok(items) => Some((title, adult, items)),
            Err(e) => {
                log::log(format!("Skipped the category '{title}': {e:?}"));
                None
            }
        })
        .collect())
}

fn rating(item: &Item) -> Option<f64> {
    let rating: f64 = text(&item.rating_imdb)?.parse().ok()?;
    (rating > 0.0 && rating <= 10.0).then_some(rating)
}

// The film list, which on some portals has series in it too.
async fn films(session: &Session) -> Result<Vec<Channel>> {
    let mut channels = Vec::new();
    for (title, adult, items) in by_category(session, VOD).await? {
        for item in items {
            let Some(cmd) = item.cmd.clone() else {
                continue;
            };
            let episodes = episode_numbers(&item.series);
            let series = flag(&item.is_series) || !episodes.is_empty();
            let kind = if series {
                media_type::SERIE
            } else {
                media_type::MOVIE
            };
            let Some(mut channel) = blank_channel(&item, kind, Some(title.clone())) else {
                continue;
            };
            channel.url = Some(match series {
                true => Link::VodSeries { cmd, episodes }.to_url(),
                false => Link::Play {
                    module: VOD.to_string(),
                    cmd,
                    episode: None,
                }
                .to_url(),
            });
            channel.image = session.image(item.screenshot_uri.as_deref());
            channel.rating = rating(&item);
            channel.is_adult |= adult;
            channels.push(channel);
        }
    }
    Ok(channels)
}

// The series list, which only newer portals have.
async fn series_list(session: &Session) -> Result<Vec<Channel>> {
    let categories = match by_category(session, SERIES).await {
        Ok(categories) => categories,
        Err(e) => {
            log::log(format!("The portal has no series list: {e:?}"));
            return Ok(Vec::new());
        }
    };
    let mut channels = Vec::new();
    for (title, adult, items) in categories {
        for item in items {
            let Some(id) = text(&item.id) else { continue };
            let Some(mut channel) = blank_channel(&item, media_type::SERIE, Some(title.clone()))
            else {
                continue;
            };
            channel.url = Some(Link::Series { id }.to_url());
            channel.image = session.image(item.screenshot_uri.as_deref());
            channel.rating = rating(&item);
            channel.is_adult |= adult;
            channels.push(channel);
        }
    }
    Ok(channels)
}

struct NewSeason {
    name: String,
    number: i64,
    image: Option<String>,
    // Each episode's number, name and link.
    episodes: Vec<(i64, String, String)>,
}

fn numbered_episodes(cmd: &str, numbers: &[u32]) -> Vec<(i64, String, String)> {
    numbers
        .iter()
        .map(|&n| {
            let link = Link::Play {
                module: VOD.to_string(),
                cmd: cmd.to_string(),
                episode: Some(n),
            };
            (i64::from(n), format!("Episode {n}"), link.to_url())
        })
        .collect()
}

// The season number in a name like "Season 2", if there is one.
fn season_number(name: &str) -> Option<i64> {
    let digits: String = name
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

async fn seasons(source: &Source, series_id: &str) -> Result<Vec<NewSeason>> {
    let list = |season_id: String| {
        vec![
            ("type", SERIES.to_string()),
            ("action", "get_ordered_list".to_string()),
            ("movie_id", series_id.to_string()),
            ("season_id", season_id),
            ("episode_id", "0".to_string()),
        ]
    };
    let items = all_pages(source, &list("0".to_string())).await?;
    let mut seasons = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let name = item
            .name
            .clone()
            .unwrap_or_else(|| format!("Season {}", index + 1));
        let season = season_number(&name)
            .or_else(|| number(&item.series_number).and_then(|n| i64::try_from(n).ok()))
            .unwrap_or(index as i64 + 1);
        let numbers = episode_numbers(&item.series);
        // A season lists its episodes' numbers, played through its own cmd,
        // or, on some portals, has to be asked for its episodes.
        let episodes = match (&item.cmd, numbers.is_empty()) {
            (Some(cmd), false) => numbered_episodes(cmd, &numbers),
            _ => {
                let Some(season_id) = text(&item.id) else {
                    continue;
                };
                all_pages(source, &list(season_id))
                    .await?
                    .iter()
                    .enumerate()
                    .filter_map(|(i, episode)| {
                        let n = number(&episode.series_number)
                            .and_then(|n| i64::try_from(n).ok())
                            .unwrap_or(i as i64 + 1);
                        let link = Link::Play {
                            module: VOD.to_string(),
                            cmd: episode.cmd.clone()?,
                            episode: None,
                        };
                        let name = episode.name.clone().unwrap_or(format!("Episode {n}"));
                        Some((n, name, link.to_url()))
                    })
                    .collect()
            }
        };
        seasons.push(NewSeason {
            name,
            number: season,
            image: item.screenshot_uri.clone().filter(|i| i.contains("://")),
            episodes,
        });
    }
    Ok(seasons)
}

/// Loads a series' seasons and episodes, the first time it's opened.
pub async fn get_episodes(channel: Channel) -> Result<()> {
    let url = channel.url.clone().context("no url")?;
    let source_id = channel.source_id.context("no source id")?;
    let series_id = series_key(&url);
    if sql::series_has_episodes(series_id, source_id).unwrap_or_else(|e| {
        log::log(format!("{e:?}"));
        false
    }) {
        return Ok(());
    }
    let source = sql::get_source_from_id(source_id)?;
    let seasons = match Link::parse(&url) {
        Some(Link::VodSeries { cmd, episodes }) => vec![NewSeason {
            name: "Season 1".to_string(),
            number: 1,
            image: None,
            episodes: numbered_episodes(&cmd, &episodes),
        }],
        Some(Link::Series { id }) => seasons(&source, &id).await?,
        _ => bail!("This isn't a series on a Stalker portal"),
    };
    sql::do_tx(|tx| {
        for season in seasons {
            let season_id = sql::insert_season(
                tx,
                Season {
                    name: season.name,
                    season_number: season.number,
                    image: season.image.or_else(|| channel.image.clone()),
                    series_id,
                    source_id,
                    ..Default::default()
                },
            )?;
            for (number, name, link) in season.episodes {
                sql::insert_channel(
                    tx,
                    Channel {
                        name,
                        url: Some(link),
                        media_type: media_type::MOVIE,
                        source_id: Some(source_id),
                        series_id: Some(series_id),
                        season_id: Some(season_id),
                        episode_num: Some(number),
                        hidden: Some(false),
                        ..Default::default()
                    },
                )?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_mac_addresses() {
        let mac = Some("00:1A:79:12:34:AB".to_string());
        assert_eq!(normalize_mac("00:1a:79:12:34:ab"), mac);
        assert_eq!(normalize_mac("00-1A-79-12-34-AB"), mac);
        assert_eq!(normalize_mac(" 001A791234AB "), mac);
        assert_eq!(normalize_mac("00:1A:79:12:34"), None);
        assert_eq!(normalize_mac("00:1A:79:12:34:AG"), None);
    }

    #[test]
    fn finds_the_api_from_the_start_page() {
        assert_eq!(
            api_candidates("http://portal.example:8080/c/")[0],
            "http://portal.example:8080/portal.php"
        );
        assert_eq!(
            api_candidates("portal.example/stalker_portal/c/")[1],
            "http://portal.example/stalker_portal/server/load.php"
        );
        assert_eq!(
            api_candidates("http://portal.example/stalker_portal/server/load.php")[0],
            "http://portal.example/stalker_portal/server/load.php"
        );
        assert!(api_candidates("not a url at all").is_empty());
    }

    #[test]
    fn start_page_is_beside_the_api() {
        assert_eq!(
            start_page("http://p.example/stalker_portal/server/load.php"),
            "http://p.example/stalker_portal/c/"
        );
        assert_eq!(
            start_page("http://p.example/portal.php"),
            "http://p.example/c/"
        );
    }

    #[test]
    fn links_survive_being_stored() {
        for link in [
            Link::Play {
                module: LIVE.to_string(),
                cmd: "ffmpeg http://localhost/ch/1234_".to_string(),
                episode: None,
            },
            Link::Play {
                module: VOD.to_string(),
                cmd: "/media/file_99.mpg".to_string(),
                episode: Some(3),
            },
            Link::Series {
                id: "5165:5165".to_string(),
            },
            Link::VodSeries {
                cmd: "eyJ0eXBlIjoibW92aWUifQ==".to_string(),
                episodes: vec![1, 2, 10],
            },
        ] {
            let url = link.to_url();
            assert!(is_link(&url));
            assert_eq!(Link::parse(&url), Some(link));
        }
        assert_eq!(Link::parse("http://example.com/live/1.ts"), None);
    }

    #[test]
    fn series_keys_are_stable_and_fit_an_i64() {
        let key = series_key("stalker:series?id=1");
        assert_eq!(key, series_key("stalker:series?id=1"));
        assert_ne!(key, series_key("stalker:series?id=2"));
        assert!(i64::try_from(key).is_ok());
    }

    #[test]
    fn device_is_made_from_the_mac() {
        let mut source = crate::sql::get_custom_source("portal".to_string());
        source.mac_address = Some("00:1a:79:00:00:01".to_string());
        let device = Device::of(&source).unwrap();
        assert_eq!(device.mac, "00:1A:79:00:00:01");
        assert_eq!(device.serial.len(), 13);
        assert_eq!(device.device_id.len(), 64);
        assert!(
            device
                .cookie()
                .starts_with("mac=00%3A1A%3A79%3A00%3A00%3A01;")
        );

        source.serial_number = Some(" ABC123 ".to_string());
        source.device_id = Some("DEVICE".to_string());
        let device = Device::of(&source).unwrap();
        assert_eq!(device.serial, "ABC123");
        assert_eq!(device.device_id, "DEVICE");

        source.mac_address = None;
        assert!(Device::of(&source).is_err());
    }

    #[test]
    fn reads_portal_values_in_any_shape() {
        assert_eq!(number(&json!("14")), Some(14));
        assert_eq!(number(&json!(14)), Some(14));
        assert!(flag(&json!("1")) && flag(&json!(1)) && flag(&json!(true)));
        assert!(!flag(&json!("0")) && !flag(&json!(null)));
        assert_eq!(episode_numbers(&json!([1, "2", "x"])), vec![1, 2]);
        assert_eq!(episode_numbers(&json!("")), Vec::<u32>::new());
    }

    #[test]
    fn finds_the_stream_in_a_cmd() {
        assert_eq!(
            stream_in("ffmpeg http://host/play/live.php?stream=1").as_deref(),
            Some("http://host/play/live.php?stream=1")
        );
        assert_eq!(stream_in("/media/file_1.mpg"), None);
    }

    #[test]
    fn pages_skip_entries_that_arent_items() {
        let page: Page = serde_json::from_value(json!({
            "total_items": "2",
            "max_page_items": 14,
            "data": [{"id": "1", "name": "One", "cmd": "c1"}, "junk"]
        }))
        .unwrap();
        let items = page.items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name.as_deref(), Some("One"));
    }

    #[test]
    fn busy_portals_are_asked_again() {
        let refusal = |status| anyhow::Error::new(HttpStatus(status)).context("refused");
        assert!(worth_retrying(&refusal(503)));
        assert!(worth_retrying(&refusal(429)));
        assert!(!worth_retrying(&refusal(404)));
        assert!(!worth_retrying(&anyhow!("not understood")));
    }

    #[test]
    fn season_numbers_come_from_the_name() {
        assert_eq!(season_number("Season 12"), Some(12));
        assert_eq!(season_number("Specials"), None);
    }
}
