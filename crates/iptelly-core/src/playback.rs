// What any player needs to play a channel: its URLs, the HTTP headers the
// provider expects, and the playback settings. mpv and VLC turn this into
// command-line options; an app with its own player (on a TV, say) gets it
// from request() and hands it to that player.

use std::collections::HashMap;

use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::settings::get_settings;
use crate::types::{Channel, ChannelHttpHeaders, Settings, Source};
use crate::{log, media_type, source_type, sql, stalker, xtream};

#[derive(Clone, PartialEq, Debug, Default, Deserialize, Serialize)]
pub struct PlayRequest {
    pub title: String,
    /// The channel's URL, followed by the rest of the season when it's an
    /// episode, to play one after another.
    pub urls: Vec<String>,
    pub user_agent: Option<String>,
    pub referrer: Option<String>,
    pub origin: Option<String>,
    /// Accept invalid TLS certificates.
    pub ignore_ssl: bool,
    /// A live stream: reconnect when it ends rather than stopping.
    pub live: bool,
    /// Remember where playback stopped. Not for live streams.
    pub save_position: bool,
    /// Start from the remembered position. Episodes always start at the
    /// beginning.
    pub resume: bool,
    pub hardware_decoding: bool,
    pub stream_caching: bool,
    /// 0-100.
    pub volume: Option<u8>,
}

/// How to play `channel`, for an app that plays it itself.
pub async fn request(channel: &Channel) -> Result<PlayRequest> {
    let source = get_source(channel);
    let links = links(&source, &channel_urls(channel)?).await?;
    build(channel, &source, &get_settings()?, Some(&links))
}

pub(crate) fn get_source(channel: &Channel) -> Option<Source> {
    channel.source_id.and_then(|id| {
        sql::get_source_from_id(id)
            .with_context(|| format!("failed to fetch source with id {}", id))
            .ok()
    })
}

/// What the stored URLs of a source's channels open as. Xtream channels keep
/// only their path ("/live/user/pass/1.ts"), which goes on whichever of the
/// source's servers is working. Stalker channels keep a link the portal
/// turns into a stream URL when it's played. Other channels keep their
/// whole URL.
#[derive(Default)]
pub struct Links {
    server: Option<String>,
    stalker: HashMap<String, String>,
}

impl Links {
    /// The URL to open for a stored one. None for a Stalker link the portal
    /// didn't give a stream for.
    pub fn open(&self, url: &str) -> Option<String> {
        if stalker::is_link(url) {
            return self.stalker.get(url).cloned();
        }
        Some(full_url(url, self.server.as_deref()))
    }
}

// Stalker episodes after the one played are asked for this many at a time.
const STALKER_LINK_REQUESTS: usize = 4;

/// What `urls`, stored URLs of the source's channels, open as. The first
/// has to open; later ones (the rest of a season) are left out if they
/// can't.
pub async fn links(source: &Option<Source>, urls: &[String]) -> Result<Links> {
    let mut links = Links::default();
    let Some(source) = source else {
        return Ok(links);
    };
    match source.source_type {
        source_type::XTREAM => links.server = Some(xtream::stream_server(source).await?),
        source_type::STALKER => {
            let mut urls: Vec<String> = urls
                .iter()
                .filter(|url| stalker::is_link(url))
                .cloned()
                .collect();
            if urls.is_empty() {
                return Ok(links);
            }
            let rest = urls.split_off(1);
            let first = urls.remove(0);
            let stream = stalker::stream_url(source, &first).await?;
            links.stalker.insert(first, stream);
            let rest: Vec<(String, Result<String>)> = stream::iter(rest)
                .map(|url| {
                    let source = source.clone();
                    async move {
                        let stream = stalker::stream_url(&source, &url).await;
                        (url, stream)
                    }
                })
                .buffered(STALKER_LINK_REQUESTS)
                .collect()
                .await;
            for (url, stream) in rest {
                match stream {
                    Ok(stream) => {
                        links.stalker.insert(url, stream);
                    }
                    Err(e) => log::log(format!("Left an episode out of the playlist: {e:#}")),
                }
            }
        }
        _ => {}
    }
    Ok(links)
}

/// A stored URL of the source's channel, ready to open.
pub async fn open_url(source: &Option<Source>, url: &str) -> Result<String> {
    links(source, &[url.to_string()])
        .await?
        .open(url)
        .context("The portal didn't give a link to play")
}

/// A channel URL as stored, on `server` if it's only a path.
pub fn full_url(url: &str, server: Option<&str>) -> String {
    match server {
        Some(server) if url.starts_with('/') => format!("{server}{url}"),
        _ => url.to_string(),
    }
}

/// `channel` with its URL ready to open, for anything that hands it to
/// another program or the clipboard.
pub async fn resolve(mut channel: Channel) -> Result<Channel> {
    if let Some(url) = &channel.url {
        channel.url = Some(open_url(&get_source(&channel), url).await?);
    }
    Ok(channel)
}

/// The stored URLs played for `channel`: its own, then, for an episode,
/// the rest of its season.
pub fn channel_urls(channel: &Channel) -> Result<Vec<String>> {
    let mut urls = vec![channel.url.clone().context("no url")?];
    if channel.episode_num.is_some() {
        urls.extend(sql::find_all_episodes_after(channel)?);
    }
    Ok(urls)
}

/// The request for `channel`. Without `links`, its stored URLs are played
/// as they are.
pub(crate) fn build(
    channel: &Channel,
    source: &Option<Source>,
    settings: &Settings,
    links: Option<&Links>,
) -> Result<PlayRequest> {
    let headers = sql::get_channel_headers_by_id(channel.id.context("no channel id?")?)?;
    let urls = channel_urls(channel)?;
    let urls: Vec<String> = match links {
        Some(links) => urls.iter().filter_map(|url| links.open(url)).collect(),
        None => urls,
    };
    crate::log::log_url(
        "Playing",
        urls.first()
            .context("The portal didn't give a link to play")?,
    );
    // Catch-up/timeshift streams commonly don't start exactly on a clean
    // keyframe boundary (the server seeks into an already-recorded
    // segment), which hardware decoding tends to choke on - confirmed via
    // testing: the same URL played fine with --hwdec=no but produced
    // "non-existing PPS referenced" / decoder failures with --hwdec=auto.
    // Regular live/VOD playback is unaffected and keeps using hwdec.
    let is_timeshift = urls[0].contains("/timeshift/");
    let live = channel.media_type == media_type::LIVESTREAM;
    let mut request = PlayRequest {
        title: channel.name.clone(),
        urls,
        live,
        save_position: !live,
        resume: channel.episode_num.is_none(),
        hardware_decoding: settings.enable_hwdec.unwrap_or(true) && !is_timeshift,
        stream_caching: settings.use_stream_caching != Some(false),
        volume: settings.volume,
        ..Default::default()
    };
    set_headers(&mut request, headers, source);
    Ok(request)
}

fn set_headers(
    request: &mut PlayRequest,
    headers: Option<ChannelHttpHeaders>,
    source: &Option<Source>,
) {
    let headers = headers.unwrap_or_default();
    request.user_agent = headers
        .user_agent
        .or_else(|| source.as_ref().and_then(|s| s.stream_user_agent.clone()))
        .or_else(|| {
            // A portal's streams expect the box that logged in to play them.
            let source = source.as_ref()?;
            (source.source_type == source_type::STALKER).then(|| {
                source
                    .user_agent
                    .clone()
                    .unwrap_or_else(|| stalker::USER_AGENT.to_string())
            })
        });
    request.referrer = headers.referrer;
    request.origin = headers.http_origin;
    request.ignore_ssl = headers.ignore_ssl == Some(true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{settings, test_db};

    fn source_with_user_agent(user_agent: &str) -> Option<Source> {
        let mut source = sql::get_custom_source("unused".to_string());
        source.stream_user_agent = Some(user_agent.to_string());
        Some(source)
    }

    fn with_headers(headers: Option<ChannelHttpHeaders>, source: &Option<Source>) -> PlayRequest {
        let mut request = PlayRequest::default();
        set_headers(&mut request, headers, source);
        request
    }

    #[test]
    fn xtream_paths_go_on_the_server() {
        assert_eq!(
            full_url("/live/u/p/1.ts", Some("http://backup.example:8080")),
            "http://backup.example:8080/live/u/p/1.ts"
        );
    }

    #[test]
    fn whole_urls_are_left_alone() {
        let url = "http://example.com/live/1.ts";
        assert_eq!(full_url(url, Some("http://backup.example")), url);
        // A local file in an M3U source has no server.
        assert_eq!(full_url("/home/me/video.mp4", None), "/home/me/video.mp4");
    }

    #[test]
    fn no_headers_without_channel_headers_or_a_source() {
        assert_eq!(with_headers(None, &None), PlayRequest::default());
    }

    #[test]
    fn prefers_the_channel_user_agent_over_the_source() {
        let request = with_headers(
            Some(ChannelHttpHeaders {
                user_agent: Some("Channel UA".to_string()),
                ..Default::default()
            }),
            &source_with_user_agent("Source UA"),
        );
        assert_eq!(request.user_agent.as_deref(), Some("Channel UA"));
    }

    #[test]
    fn falls_back_to_the_source_user_agent() {
        let request = with_headers(None, &source_with_user_agent("Source UA"));
        assert_eq!(request.user_agent.as_deref(), Some("Source UA"));
    }

    #[test]
    fn passes_the_channel_headers() {
        let request = with_headers(
            Some(ChannelHttpHeaders {
                referrer: Some("https://referrer.example".to_string()),
                http_origin: Some("https://origin.example".to_string()),
                ignore_ssl: Some(true),
                ..Default::default()
            }),
            &None,
        );
        assert_eq!(
            request.referrer.as_deref(),
            Some("https://referrer.example")
        );
        assert_eq!(request.origin.as_deref(), Some("https://origin.example"));
        assert!(request.ignore_ssl);
    }

    #[tokio::test]
    async fn describes_a_livestream_with_default_settings() {
        let _db = test_db::lock();
        let source = test_db::add_source("playback livestream");
        let channel = test_db::add_channel(
            &source,
            test_db::channel(
                "News",
                "http://example.com/live/1.ts",
                media_type::LIVESTREAM,
            ),
            None,
        );
        assert_eq!(
            request(&channel).await.unwrap(),
            PlayRequest {
                title: "News".to_string(),
                urls: vec!["http://example.com/live/1.ts".to_string()],
                live: true,
                resume: true,
                hardware_decoding: true,
                stream_caching: true,
                ..Default::default()
            }
        );
    }

    #[tokio::test]
    async fn movies_save_their_position() {
        let _db = test_db::lock();
        let source = test_db::add_source("playback movie");
        let channel = test_db::add_channel(
            &source,
            test_db::channel("Film", "http://example.com/movie/1.mkv", media_type::MOVIE),
            None,
        );
        let request = request(&channel).await.unwrap();
        assert!(request.save_position && request.resume);
        assert!(!request.live);
    }

    #[tokio::test]
    async fn applies_playback_settings() {
        let _db = test_db::lock();
        test_db::set_setting(settings::ENABLE_HWDEC, "false");
        test_db::set_setting(settings::USE_STREAM_CACHING, "false");
        test_db::set_setting(settings::VOLUME, "50");
        let source = test_db::add_source("playback settings");
        let channel = test_db::add_channel(
            &source,
            test_db::channel(
                "News",
                "http://example.com/live/1.ts",
                media_type::LIVESTREAM,
            ),
            None,
        );
        let request = request(&channel).await.unwrap();
        assert!(!request.hardware_decoding);
        assert!(!request.stream_caching);
        assert_eq!(request.volume, Some(50));
    }
}
