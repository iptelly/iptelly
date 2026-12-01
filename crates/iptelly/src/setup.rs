// Adding a source.

use std::cell::RefCell;
use std::time::Duration;

use anyhow::{Context, Result};
use iptelly_core::types::Source;
use iptelly_core::{api, app_data, m3u, share, source_type, sql, stalker, xtream};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{AppWindow, Page, SetupState};

thread_local! {
    static NAME_CHECK: RefCell<Timer> = RefCell::new(Timer::default());
    static PROGRESS: Timer = Timer::default();
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

// While a Stalker portal loads, which can take minutes, shows how much it
// has sent so far.
fn show_progress(window: &AppWindow) {
    let weak = window.as_weak();
    PROGRESS.with(|timer| {
        timer.start(TimerMode::Repeated, PROGRESS_INTERVAL, move || {
            let Some(window) = weak.upgrade() else { return };
            let loaded = stalker::loaded();
            let progress = if loaded == 0 {
                "Logging in to the portal...".to_string()
            } else {
                format!("{} channels, films and series so far", thousands(loaded))
            };
            window.global::<SetupState>().set_progress(progress.into());
        })
    });
}

fn stop_progress(window: &AppWindow) {
    PROGRESS.with(Timer::stop);
    window.global::<SetupState>().set_progress("".into());
}

// 12345 as "12,345".
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn setup(window: &AppWindow) {
    let state = window.global::<SetupState>();

    let weak = window.as_weak();
    state.on_name_edited(move |name| {
        let weak = weak.clone();
        let name = name.trim().to_string();
        NAME_CHECK.with_borrow(|timer| {
            timer.start(
                TimerMode::SingleShot,
                Duration::from_millis(300),
                move || {
                    let name = name.clone();
                    if name.is_empty() {
                        if let Some(window) = weak.upgrade() {
                            window.global::<SetupState>().set_name_taken(false);
                        }
                        return;
                    }
                    let checked = name.clone();
                    crate::spawn(
                        crate::blocking(move || sql::source_name_exists(&checked)),
                        move |window, result| {
                            let state = window.global::<SetupState>();
                            // Ignore the answer if the name has changed since.
                            if state.get_name().trim() == name {
                                state.set_name_taken(result.unwrap_or(false));
                            }
                        },
                    );
                },
            )
        });
    });

    let weak = window.as_weak();
    state.on_submit(move || {
        if let Some(window) = weak.upgrade() {
            submit(&window);
        }
    });

    let weak = window.as_weak();
    state.on_back(move || {
        if let Some(window) = weak.upgrade() {
            window.set_page(Page::Home);
        }
    });

    state.on_import_backup(|| {
        crate::spawn(
            async {
                let Some(path) = rfd::AsyncFileDialog::new()
                    .set_title("Select an exported data file")
                    .add_filter("IPTelly backup", &["otva"])
                    .pick_file()
                    .await
                else {
                    return Ok(false);
                };
                let path = path.path().to_string_lossy().into_owned();
                crate::blocking(move || app_data::import_app_data(path)).await?;
                Ok(true)
            },
            |window, result| match result {
                Ok(true) => {
                    crate::show_toast(window, "Data imported successfully");
                    crate::start();
                }
                Ok(false) => {}
                Err(e) => crate::show_error(window, &e.context("Failed to import data")),
            },
        );
    });

    let weak = window.as_weak();
    state.on_delete_everything(move || {
        if let Some(window) = weak.upgrade() {
            crate::settings_page::confirm_delete_everything(&window);
        }
    });
}

pub fn show(window: &AppWindow, can_go_back: bool) {
    let state = window.global::<SetupState>();
    state.set_can_go_back(can_go_back);
    state.set_loading(false);
    window.set_page(Page::Setup);
}

fn optional(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn source_from_form(state: &SetupState) -> Source {
    let source_type = state.get_source_type() as u8;
    let has_login = source_type == source_type::XTREAM;
    let has_url = matches!(
        source_type,
        source_type::M3U_LINK | source_type::XTREAM | source_type::STALKER
    );
    let stalker = |text: slint::SharedString| {
        if source_type == source_type::STALKER {
            optional(&text)
        } else {
            None
        }
    };
    let url = |text: slint::SharedString| if has_url { optional(&text) } else { None };
    Source {
        id: None,
        name: state.get_name().trim().to_string(),
        url: url(state.get_url()),
        url_2: url(state.get_url_2()),
        url_3: url(state.get_url_3()),
        username: if has_login {
            optional(&state.get_username())
        } else {
            None
        },
        password: if has_login {
            optional(&state.get_password())
        } else {
            None
        },
        source_type,
        use_tvg_id: matches!(source_type, source_type::M3U | source_type::M3U_LINK)
            .then(|| state.get_use_tvg_id()),
        enabled: true,
        user_agent: if has_url {
            optional(&state.get_user_agent())
        } else {
            None
        },
        max_streams: None,
        stream_user_agent: None,
        last_updated: None,
        epg_url: if source_type == source_type::CUSTOM {
            None
        } else {
            optional(&state.get_epg_url())
        },
        timezone: None,
        epg_retention_days: None,
        output_format: None,
        include_live: None,
        include_vod: None,
        network_interface: None,
        mac_address: stalker(state.get_mac_address()),
        serial_number: stalker(state.get_serial_number()),
        device_id: stalker(state.get_device_id()),
    }
}

fn submit(window: &AppWindow) {
    let state = window.global::<SetupState>();
    let mut source = source_from_form(&state);
    if source.source_type == source_type::XTREAM {
        tidy_servers(&mut source);
    }
    if source.source_type == source_type::STALKER {
        match source
            .mac_address
            .as_deref()
            .and_then(stalker::normalize_mac)
        {
            Some(mac) => source.mac_address = Some(mac),
            None => {
                crate::dialog::inform(
                    window,
                    "That isn't a MAC address",
                    "A MAC address is 12 letters and numbers, usually in pairs like \
                     00:1A:79:12:34:AB. It's on your provider's account page or the back of \
                     the box.",
                );
                return;
            }
        }
    }
    if source.source_type == source_type::M3U_LINK
        && let Some(link) = source.url.as_deref().and_then(xtream::playlist_link)
    {
        suggest_xtream(window, source, link);
        return;
    }
    add_source(window, source);
}

const PLAYLIST_LINK_TITLE: &str = "This is an Xtream Codes playlist link";
const BASIC_PLAYLIST: &str = "It asks for the basic playlist, which has no categories, logos \
    or EPG IDs, and can't tell series from films. Use m3u_plus to get the full playlist.";
const XTREAM_IS_BETTER: &str = "Adding it as Xtream Codes is better still: series with their \
    seasons, film details, catch-up and the account's expiry date.";

/// For a panel's playlist link: offers to add the account as Xtream Codes
/// instead, or, for the basic playlist, to ask for the full one.
fn suggest_xtream(window: &AppWindow, source: Source, link: xtream::PlaylistLink) {
    const KEEP: usize = 0;
    let (message, choices, extended_choice, xtream_choice) = if link.extended {
        (
            XTREAM_IS_BETTER.to_string(),
            vec!["Keep as M3U", "Add as Xtream Codes"],
            None,
            1,
        )
    } else {
        (
            format!("{BASIC_PLAYLIST}\n\n{XTREAM_IS_BETTER}"),
            vec!["Keep as entered", "Use m3u_plus", "Add as Xtream Codes"],
            Some(1),
            2,
        )
    };
    crate::dialog::choose(
        window,
        PLAYLIST_LINK_TITLE,
        &message,
        &choices,
        move |window, choice| {
            let mut source = source.clone();
            if choice == xtream_choice {
                as_xtream(&mut source, &link);
            } else if Some(choice) == extended_choice {
                ask_for_extended_playlist(&mut source);
            } else if choice != KEEP {
                return;
            }
            add_source(window, source);
        },
    );
}

/// An M3U source made from a panel's playlist link, as an Xtream source of
/// the same account. Backup links keep just their servers.
fn as_xtream(source: &mut Source, link: &xtream::PlaylistLink) {
    source.source_type = source_type::XTREAM;
    source.url = Some(link.server.clone());
    source.username = Some(link.username.clone());
    source.password = Some(link.password.clone());
    source.use_tvg_id = None;
    tidy_servers(source);
}

/// Each of the source's panel playlist links, asking for the full playlist.
pub fn ask_for_extended_playlist(source: &mut Source) {
    for url in [&mut source.url, &mut source.url_2, &mut source.url_3]
        .into_iter()
        .flatten()
    {
        *url = xtream::extended_playlist(url);
    }
}

/// Whether the source is an M3U link to a panel's basic playlist.
pub fn has_basic_playlist(source: &Source) -> bool {
    source.source_type == source_type::M3U_LINK
        && source
            .url
            .as_deref()
            .and_then(xtream::playlist_link)
            .is_some_and(|link| !link.extended)
}

/// Offers to switch a source with a panel's basic playlist to the full one.
/// `then` gets the source, switched or not.
pub fn offer_extended_playlist(
    window: &AppWindow,
    source: Source,
    then: impl Fn(&AppWindow, Source, bool) + 'static,
) {
    crate::dialog::choose(
        window,
        PLAYLIST_LINK_TITLE,
        &format!(
            "{BASIC_PLAYLIST}\n\nFor series with their seasons, film details and catch-up, \
             add the account as an Xtream Codes playlist."
        ),
        &["Keep as entered", "Use m3u_plus"],
        move |window, choice| {
            let mut source = source.clone();
            let switched = choice == 1;
            if switched {
                ask_for_extended_playlist(&mut source);
            }
            then(window, source, switched);
        },
    );
}

/// Keeps just the server of each of an Xtream source's URLs
/// ("http://host:port"): people often paste the whole API URL, and the
/// API path is added when it's called. Text that isn't a URL is left for
/// the refresh to report.
pub fn tidy_servers(source: &mut Source) {
    for url in [&mut source.url, &mut source.url_2, &mut source.url_3] {
        if let Some(server) = url.as_deref().and_then(xtream::server_address) {
            *url = Some(server);
        }
    }
}

fn add_source(window: &AppWindow, mut source: Source) {
    let state = window.global::<SetupState>();
    let name_override = optional(&state.get_name());
    state.set_loading(true);
    if source.source_type == source_type::STALKER {
        show_progress(window);
    }
    let name = source.name.clone();
    crate::spawn(
        async move {
            match source.source_type {
                source_type::M3U => {
                    let Some(path) = rfd::AsyncFileDialog::new()
                        .set_title("Select an m3u file")
                        .add_filter("Playlist", &["m3u", "m3u8"])
                        .pick_file()
                        .await
                    else {
                        return Ok(false);
                    };
                    source.url = Some(path.path().to_string_lossy().into_owned());
                    crate::blocking(move || m3u::read_m3u8(source, false))
                        .await
                        .context("Could not parse selected file")?;
                }
                source_type::M3U_LINK => m3u::get_m3u8_from_link(source, false).await?,
                source_type::XTREAM => xtream::get_xtream(source, false).await?,
                source_type::STALKER => stalker::get_stalker(source, false).await?,
                source_type::CUSTOM => {
                    crate::blocking(move || api::add_custom_source(source.name)).await?
                }
                // Custom import: a custom source someone shared as .otvp.
                _ => {
                    let Some(path) = rfd::AsyncFileDialog::new()
                        .set_title("Select IPTelly export file (.otvp)")
                        .add_filter("IPTelly playlist", &["otvp"])
                        .pick_file()
                        .await
                    else {
                        return Ok(false);
                    };
                    let path = path.path().to_string_lossy().into_owned();
                    crate::blocking(move || share::import(path, None, name_override)).await?;
                }
            }
            Ok(true)
        },
        move |window, result: Result<bool>| {
            window.global::<SetupState>().set_loading(false);
            stop_progress(window);
            match result {
                Ok(false) => {}
                Ok(true) => {
                    let message = if name.is_empty() {
                        "Source successfully imported".to_string()
                    } else {
                        format!("\"{name}\" successfully added")
                    };
                    crate::show_toast(window, &message);
                    clear_form(window);
                    crate::start();
                }
                Err(e) => crate::show_error(window, &e),
            }
        },
    );
}

fn clear_form(window: &AppWindow) {
    let state = window.global::<SetupState>();
    for set in [
        SetupState::set_name,
        SetupState::set_url,
        SetupState::set_url_2,
        SetupState::set_url_3,
        SetupState::set_user_agent,
        SetupState::set_epg_url,
        SetupState::set_username,
        SetupState::set_password,
        SetupState::set_mac_address,
        SetupState::set_serial_number,
        SetupState::set_device_id,
    ] {
        set(&state, "".into());
    }
    state.set_use_tvg_id(false);
    state.set_name_taken(false);
}
