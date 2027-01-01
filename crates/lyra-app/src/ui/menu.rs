//! The "…" menus on songs, albums and playlists, as in Music: Play Next, Play Last,
//! Favourite, Go to Album/Artist, and Move Up/Down in playlists you can reorder. macOS and
//! Windows show the system menu; elsewhere a Liquid Glass menu anchored to the "…" button.

use std::rc::Rc;

use lyra_core::Track;
use rune::{Color, Cursor, Drag, El, Phase, PopupItem, PopupMenu, Tx, col, el};

use crate::app::downloads::downloadable_song;
use crate::app::{Load, Lyra, Page};
use crate::icons;
use crate::queue::{QueueEdit, Start};
use crate::share;
use crate::theme::Theme;
use crate::ui::kit::{self, ic};

/// What a menu acts on.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuTarget {
    Queue {
        k: usize,
        id: String,
    },
    /// A song; `playlist` is the playlist id and row when it sits in one.
    Track {
        track: Box<Track>,
        playlist: Option<(String, usize)>,
    },
    Album(String),
    Playlist(String),
    /// An artist page. Create Station and Copy Link. Add to Library does not accept artists.
    Artist(String),
    /// The playbar's "…" menu: MiniPlayer toggle and actions for the current song.
    Player,
}

/// The in-app menu while it is open: what it is for and the key of the button it hangs from.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenMenu {
    pub target: MenuTarget,
    pub anchor: String,
}

pub struct QueueDrag {
    pub dy: f32,
    pub from: usize,
    pub to: usize,
    pub id: String,
}

/// A playlist row being dragged by its grip, from row `from` towards row `to`.
#[derive(Clone, Debug, PartialEq)]
pub struct RowDrag {
    pub playlist: String,
    /// The playlist's track ids at the press, which give `from` and `to` their meaning.
    pub tracks: Rc<[String]>,
    pub from: usize,
    pub to: usize,
    pub dy: f32,
    pub start_scroll_y: f64,
    pub armed: bool,
    /// App clock of the last edge-scroll step, for frame-timed continuation while held.
    pub auto_scroll_at: f64,
}

#[derive(Debug, PartialEq)]
pub enum Line {
    Item {
        id: &'static str,
        title: String,
        enabled: bool,
    },
    Sep,
}

fn item(id: &'static str, title: impl Into<String>) -> Line {
    item_if(id, title, true)
}

fn item_if(id: &'static str, title: impl Into<String>, enabled: bool) -> Line {
    Line::Item {
        id,
        title: title.into(),
        enabled,
    }
}

fn fav_item(s: &Lyra, track: &Track) -> Option<Line> {
    if track.is_music_video || !s.favorite_action_available(track) {
        return None;
    }
    Some(item_if(
        "fav",
        if s.is_favorite(track) {
            tr!("action.unfavourite")
        } else {
            tr!("action.favourite")
        },
        !s.is_song_rating_pending(track),
    ))
}

fn suggest_less_item(s: &Lyra, track: &Track) -> Option<Line> {
    if track.is_music_video {
        return None;
    }
    Some(item_if(
        "suggest-less",
        tr!("action.suggest_less"),
        s.can_favorite(track) && !s.is_song_rating_pending(track),
    ))
}

fn push_nav_links(s: &Lyra, v: &mut Vec<Line>, track: &Track) {
    let can_album = s.can_open_track_album(track);
    let can_artist = s.can_open_track_artist(track);
    if can_album || can_artist {
        v.push(Line::Sep);
    }
    if can_album {
        v.push(item("album", tr!("action.go_to_album")));
    }
    if can_artist {
        v.push(item("artist", tr!("action.go_to_artist")));
    }
}

/// The menu's lines for `target` in the current state.
pub fn lines(s: &Lyra, target: &MenuTarget) -> Vec<Line> {
    let mut lines = match target {
        MenuTarget::Queue { k, .. } => {
            if s.queue.is_track_station() {
                let user_queued = s.queue.station_user_queued();
                let editable = *k < user_queued;
                return vec![
                    item_if("move-up", tr!("action.move_up"), editable && *k > 0),
                    item_if(
                        "move-down",
                        tr!("action.move_down"),
                        editable && k + 1 < user_queued,
                    ),
                    item_if("move-next", tr!("action.move_to_next"), editable && *k > 0),
                    item_if(
                        "move-last",
                        tr!("action.move_to_end"),
                        editable && k + 1 < user_queued,
                    ),
                    Line::Sep,
                    item_if("remove", tr!("action.remove_from_queue"), editable),
                ];
            }
            let remaining = s.queue.remaining();
            let (start, end) = if *k < remaining {
                (0, remaining)
            } else {
                (remaining, remaining + s.queue.suggestion_count())
            };
            return vec![
                item_if("move-up", tr!("action.move_up"), *k > start),
                item_if("move-down", tr!("action.move_down"), k + 1 < end),
                item_if(
                    "move-next",
                    tr!("action.move_to_next"),
                    *k > 0 || s.queue.remaining() == 0,
                ),
                item_if("move-last", tr!("action.move_to_end"), k + 1 != remaining),
                Line::Sep,
                item("remove", tr!("action.remove_from_queue")),
            ];
        }
        MenuTarget::Track { track, playlist } => {
            let mut v = Vec::with_capacity(14);
            if track.is_music_video {
                let can_watch = share::music_video_link(
                    s.settings.creds.storefront.as_str(),
                    &track.id,
                    &track.title,
                )
                .is_some();
                v.push(item_if(
                    "watch-video",
                    tr!("action.watch_on_apple_music"),
                    can_watch,
                ));
                v.push(Line::Sep);
            } else if track.is_playable_song() {
                let queueable = !s.queue.is_live_station();
                v.extend([
                    item_if("next", tr!("action.play_next"), queueable),
                    item_if("last", tr!("action.play_last"), queueable),
                    Line::Sep,
                ]);
            }
            if let Some(line) = fav_item(s, track) {
                v.push(line);
            }
            if let Some(line) = suggest_less_item(s, track) {
                v.push(line);
            }
            if s.song_pin_available(track) {
                v.push(item_if(
                    "pin-song",
                    if s.is_song_pinned(track) {
                        tr!("action.unpin_song")
                    } else {
                        tr!("action.pin_song")
                    },
                    s.can_toggle_song_pin(track),
                ));
            }
            if track.is_playable_song() {
                v.push(item("station", tr!("action.create_station")));
            }
            push_nav_links(s, &mut v, track);
            v.extend([
                Line::Sep,
                item("add", tr!("action.add_to_playlist")),
                item("info", tr!("action.get_info")),
            ]);
            if let Some((pid, i)) = playlist
                && s.can_edit_playlist(pid)
            {
                let reorder = s.can_reorder(pid);
                let n = playlist_len(s, pid);
                v.push(Line::Sep);
                if reorder {
                    v.push(item_if("up", tr!("action.move_up"), *i > 0));
                    v.push(item_if("down", tr!("action.move_down"), i + 1 < n));
                }
                v.push(item_if(
                    "remove-from-playlist",
                    tr!("action.remove_from_playlist"),
                    s.can_remove_playlist_track(pid),
                ));
            }
            push_library_share(
                s,
                &mut v,
                target,
                s.track_in_library(track),
                !track.id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Album(id) => {
            let ready = s.albums.get(id).and_then(Load::ready);
            let queueable = !s.queue.is_live_station();
            let mut v = vec![
                item("play", tr!("action.play")),
                item("shuffle", tr!("action.shuffle")),
                item_if("next", tr!("action.play_next"), queueable),
                item_if("last", tr!("action.play_last"), queueable),
                Line::Sep,
                item("station", tr!("action.create_station")),
            ];
            if ready.is_some_and(|a| {
                a.artist_id
                    .as_deref()
                    .is_some_and(|cid| s.can_open_catalog_artist_id(cid))
            }) {
                v.extend([Line::Sep, item("artist", tr!("action.go_to_artist"))]);
            }
            v.extend([Line::Sep, item("add", tr!("action.add_to_playlist"))]);
            push_library_share(
                s,
                &mut v,
                target,
                s.album_id_in_library(id),
                !id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Playlist(id) => {
            let queueable = !s.queue.is_live_station();
            let mut v = vec![
                item("play", tr!("action.play")),
                item("shuffle", tr!("action.shuffle")),
                item_if("next", tr!("action.play_next"), queueable),
                item_if("last", tr!("action.play_last"), queueable),
                Line::Sep,
                item("find-duplicates", tr!("action.find_duplicates_menu")),
            ];
            if s.can_add_rest(id) {
                v.push(item("add-rest", tr!("action.add_the_rest")));
            }
            // One that was never opened is known from the list of the library's playlists.
            let library = id.starts_with("p.")
                || s.playlists
                    .get(id)
                    .and_then(Load::ready)
                    .is_some_and(|p| p.is_library);
            if library {
                v.extend([
                    Line::Sep,
                    item(
                        "pin",
                        if s.is_playlist_pinned(id) {
                            tr!("action.unpin_playlist")
                        } else {
                            tr!("action.pin_playlist")
                        },
                    ),
                ]);
            }
            if s.has_custom_order(id) {
                v.extend([Line::Sep, item("reset", tr!("action.restore_order"))]);
            }
            if s.can_edit_playlist(id) {
                v.extend([
                    Line::Sep,
                    item_if(
                        "delete-playlist",
                        tr!("action.delete_playlist"),
                        s.can_delete_playlist(id),
                    ),
                ]);
            }
            push_library_share(
                s,
                &mut v,
                target,
                s.playlist_id_in_library(id),
                !id.trim().is_empty(),
            );
            v
        }
        MenuTarget::Artist(id) => {
            let mut v = Vec::new();
            if s.artist_favorite_available(id) {
                let favorite = s.artist_favorite_state(id) == lyra_core::FavoriteState::Favorite;
                v.push(item_if(
                    "fav-artist",
                    if favorite {
                        tr!("action.unfavourite_artist")
                    } else {
                        tr!("action.favourite_artist")
                    },
                    !s.is_artist_favorite_pending(id),
                ));
                v.push(Line::Sep);
            }
            v.push(item("station", tr!("action.create_station")));
            push_library_share(s, &mut v, target, true, false);
            v
        }
        MenuTarget::Player => {
            let mut v = vec![item(
                "miniplayer",
                if s.mini.active {
                    tr!("player.exit_mini")
                } else {
                    tr!("player.switch_mini")
                },
            )];
            if let Some(track) = &s.now {
                v.extend([item("now-playing", tr!("player.full_screen")), Line::Sep]);
                if let Some(line) = fav_item(s, track) {
                    v.push(line);
                }
                if let Some(line) = suggest_less_item(s, track) {
                    v.push(line);
                }
                if s.song_pin_available(track) {
                    v.push(item_if(
                        "pin-song",
                        if s.is_song_pinned(track) {
                            tr!("action.unpin_song")
                        } else {
                            tr!("action.pin_song")
                        },
                        s.can_toggle_song_pin(track),
                    ));
                }
                push_nav_links(s, &mut v, track);
            }
            v
        }
    };
    if !s.be.mock
        && let Some(pin) = crate::app::downloads::pin_for(target)
    {
        let stored = s
            .downloads
            .collections
            .ready()
            .and_then(|items| items.iter().find(|collection| collection.pin == pin));
        let busy = s.downloads.busy();
        let downloading = s.downloads.active.as_ref().filter(|job| job.pin == pin);
        // Whether one that is not loaded yet has any is found out on the click.
        let ready = match target {
            MenuTarget::Track { track, .. } => downloadable_song(track),
            MenuTarget::Album(id) => s
                .albums
                .get(id)
                .and_then(Load::ready)
                .is_none_or(|album| album.tracks.iter().any(downloadable_song)),
            MenuTarget::Playlist(id) => s
                .playlists
                .get(id)
                .and_then(Load::ready)
                .is_none_or(|playlist| playlist.tracks.iter().any(downloadable_song)),
            _ => true,
        };
        if downloading.is_some() || ready || stored.is_some() {
            lines.push(Line::Sep);
            if let Some(job) = downloading {
                lines.push(item_if(
                    "stop-download",
                    tr!("action.stop_download"),
                    !job.stopping(),
                ));
            } else if stored.is_some_and(|c| c.complete()) {
                if ready {
                    // In the quality chosen now, and with the songs added since.
                    lines.push(item_if("download", tr!("action.download_again"), !busy));
                }
                lines.push(item_if(
                    "remove-download",
                    tr!("action.remove_download"),
                    !busy,
                ));
            } else {
                lines.push(item_if("download", tr!("action.download"), !busy && ready));
                if stored.is_some() {
                    lines.push(item_if(
                        "remove-download",
                        tr!("action.remove_download"),
                        !busy,
                    ));
                }
            }
        }
    }
    lines
}

/// "Add to Library" only when the resource is not already in the library, and "Copy Link" when
/// others can open it. Apple documents no remove-from-library call.
fn push_library_share(
    s: &Lyra,
    v: &mut Vec<Line>,
    target: &MenuTarget,
    in_library: bool,
    can_add: bool,
) {
    let mut add = Vec::new();
    if can_add && !in_library {
        add.push(item("add-lib", tr!("action.add_to_library")));
    }
    if share_url(s, target).is_some() {
        add.push(item("share", tr!("action.copy_link")));
    }
    if !v.is_empty() && !add.is_empty() {
        v.push(Line::Sep);
    }
    v.append(&mut add);
}

fn playlist_len(s: &Lyra, id: &str) -> usize {
    s.playlists
        .get(id)
        .and_then(Load::ready)
        .map_or(0, |p| p.tracks.len())
}

fn playlist_track_ids<'a>(s: &'a Lyra, id: &str) -> impl Iterator<Item = &'a String> {
    s.playlists
        .get(id)
        .and_then(Load::ready)
        .into_iter()
        .flat_map(|p| p.tracks.iter().map(|t| &t.id))
}

fn tracks_for(s: &Lyra, target: &MenuTarget) -> Vec<Track> {
    match target {
        MenuTarget::Track { track, .. } => vec![(**track).clone()],
        MenuTarget::Album(id) => s
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|a| a.tracks.clone())
            .unwrap_or_default(),
        MenuTarget::Playlist(id) => s
            .playlists
            .get(id)
            .and_then(Load::ready)
            .map(|p| p.tracks.clone())
            .unwrap_or_default(),
        MenuTarget::Artist(_) | MenuTarget::Queue { .. } => Vec::new(),
        MenuTarget::Player => s.now.clone().into_iter().collect(),
    }
}

/// Runs `then` with the target's songs, once they are loaded.
fn with_tracks(
    s: &mut Lyra,
    target: &MenuTarget,
    then: impl FnOnce(&mut Lyra, Vec<Track>) + Send + 'static,
) {
    let loaded = target.clone();
    s.once_loaded(target, move |s| {
        let tracks = tracks_for(s, &loaded);
        then(s, tracks);
    });
}

/// Queues the target's songs, unless the queue was replaced or cleared while they loaded.
fn enqueue(s: &mut Lyra, target: &MenuTarget, add: fn(&mut Lyra, Vec<Track>)) {
    let asked = s.queue_seq;
    with_tracks(s, target, move |s, tracks| {
        if s.queue_seq == asked {
            add(s, tracks);
        }
    });
}

/// Carries out the picked line.
pub fn run(s: &mut Lyra, tx: &mut Tx, target: &MenuTarget, id: &str) {
    match (id, target) {
        (action, MenuTarget::Queue { k, id }) => {
            let edit = match action {
                "move-up" => QueueEdit::Up,
                "move-down" => QueueEdit::Down,
                "move-next" => QueueEdit::Next,
                "move-last" => QueueEdit::Last,
                "remove" => QueueEdit::Remove,
                _ => return,
            };
            s.edit_queue(*k, id, edit);
        }
        ("download", target) => {
            let loaded = target.clone();
            s.once_loaded(target, move |s| s.pin_target(&loaded));
        }
        ("stop-download", _) => s.stop_download(),
        ("remove-download", target) => {
            if let Some(pin) = crate::app::downloads::pin_for(target) {
                s.remove_download(pin);
            }
        }
        ("miniplayer", MenuTarget::Player) => s.toggle_miniplayer(tx),
        ("now-playing", MenuTarget::Player) => {
            if s.mini.active {
                s.set_miniplayer(false, tx);
            }
            s.open_fullscreen();
        }
        ("fav", MenuTarget::Player) => {
            if let Some(track) = s.now.clone() {
                s.toggle_favorite(&track);
            }
        }
        ("suggest-less", MenuTarget::Player) => {
            if let Some(track) = s.now.clone() {
                s.suggest_less(&track);
            }
        }
        ("pin-song", MenuTarget::Track { track, .. }) => s.toggle_song_pin(track),
        ("pin-song", MenuTarget::Player) => {
            if let Some(track) = s.now.clone() {
                s.toggle_song_pin(&track);
            }
        }
        ("fav-artist", MenuTarget::Artist(id)) => s.toggle_artist_favorite(id),
        ("album", MenuTarget::Player) => {
            if let Some(tr) = s.now.clone() {
                s.open_track_album(&tr);
            }
        }
        ("artist", MenuTarget::Player) => {
            if let Some(tr) = s.now.clone() {
                s.open_track_artist(&tr);
            }
        }
        ("next", _) => enqueue(s, target, Lyra::play_next),
        ("last", _) => enqueue(s, target, Lyra::play_last),
        ("play", MenuTarget::Album(a)) => s.play_album(a, Start::Play),
        ("shuffle", MenuTarget::Album(a)) => s.play_album(a, Start::Shuffle),
        ("play", MenuTarget::Playlist(p)) => s.play_playlist(p, Start::Play),
        ("shuffle", MenuTarget::Playlist(p)) => s.play_playlist(p, Start::Shuffle),
        ("watch-video", MenuTarget::Track { track, .. }) => s.open_video(track),
        ("fav", MenuTarget::Track { track, .. }) => s.toggle_favorite(track),
        ("suggest-less", MenuTarget::Track { track, .. }) => s.suggest_less(track),
        ("add-lib", MenuTarget::Track { track, .. }) => s.add_track_to_library(track),
        ("add-lib", MenuTarget::Album(id)) => s.add_album_to_library(id),
        ("add-lib", MenuTarget::Playlist(id)) => s.add_playlist_to_library(id),
        ("share", _) => {
            if let Some(url) = share_url(s, target) {
                tx.copy(url);
                s.show_toast(tr!("toast.link_copied"));
            }
        }
        ("album", MenuTarget::Track { track, .. }) => {
            let track = (**track).clone();
            s.open_track_album(&track);
        }
        ("artist", MenuTarget::Track { track, .. }) => {
            let track = (**track).clone();
            s.open_track_artist(&track);
        }
        ("info", MenuTarget::Track { track, .. }) => {
            s.open_track_info((**track).clone());
        }
        ("artist", MenuTarget::Album(a)) => {
            if let Some(a) = s
                .albums
                .get(a)
                .and_then(Load::ready)
                .and_then(|a| a.artist_id.as_deref())
                .filter(|cid| s.can_open_catalog_artist_id(cid))
                .map(str::to_string)
            {
                s.go(Page::Artist(a));
            }
        }
        (
            "up" | "down",
            MenuTarget::Track {
                playlist: Some((pid, i)),
                ..
            },
        ) => {
            let to = if id == "up" { i.wrapping_sub(1) } else { i + 1 };
            s.row_drag_settle = None;
            s.move_playlist_track(pid, *i, to);
        }
        ("station", MenuTarget::Track { track, .. }) => s.create_station_from_song(&track.id),
        ("station", MenuTarget::Album(id)) => s.create_station_from_album(id),
        ("station", MenuTarget::Artist(id)) => s.create_station_from_artist(id),
        (
            "remove-from-playlist",
            MenuTarget::Track {
                playlist: Some((pid, i)),
                ..
            },
        ) => s.remove_playlist_track(pid, *i),
        ("pin", MenuTarget::Playlist(p)) => s.toggle_playlist_pin(p),
        ("delete-playlist", MenuTarget::Playlist(p)) => s.open_delete_playlist(p),
        ("reset", MenuTarget::Playlist(p)) => s.reset_track_order(p),
        ("find-duplicates", MenuTarget::Playlist(p)) => s.open_playlist_duplicates(p),
        ("add-rest", MenuTarget::Playlist(p)) => s.add_rest_of_playlist(p),
        ("add", target) => {
            let anchor = s
                .menu
                .as_ref()
                .map(|menu| menu.anchor.clone())
                .unwrap_or_default();
            with_tracks(s, target, |s, tracks| s.open_add_playlist(anchor, tracks));
        }
        ("add-new", target) => with_tracks(s, target, Lyra::open_new_playlist),
        (id, target) if id.starts_with("add:") => {
            let pid = id["add:".len()..].to_string();
            s.menu = None;
            s.add_playlist = None;
            with_tracks(s, target, move |s, tracks| {
                s.add_tracks_to_playlist(&pid, tracks);
            });
        }
        _ => {}
    }
}

/// Opens the menu for `target` under the element keyed `anchor`.
pub fn open(s: &mut Lyra, tx: &mut Tx, target: MenuTarget, anchor: String) {
    // The system draws the menu on macOS and Windows. Tests look at Lyra's own.
    if cfg!(test) || !rune::popup_menu_supported() {
        s.menu = Some(OpenMenu { target, anchor });
        return;
    }
    let mut menu = PopupMenu::new();
    for line in lines(s, &target) {
        menu = match line {
            Line::Sep => menu.separator(),
            Line::Item { id: "add", .. } => {
                menu.submenu(tr!("action.add_to_playlist"), add_submenu(s, &target))
            }
            Line::Item { id, title, enabled } => {
                menu.item(PopupItem::new(id, title).enabled(enabled))
            }
        };
    }
    tx.popup_menu(menu, anchor, move |s: &mut Lyra, picked, tx| {
        if let Some(id) = picked {
            run(s, tx, &target, id);
        }
    });
}

pub fn song_share_url(storefront: &str, track: &Track) -> Option<String> {
    let url = share::song_link(
        storefront,
        &track.id,
        &track.title,
        track.album_id.as_deref(),
        &track.album,
        track.is_music_video,
    )?;
    if track.is_music_video {
        share::validate_music_video_url(&url).ok()?;
    }
    Some(url)
}

fn share_url(s: &Lyra, target: &MenuTarget) -> Option<String> {
    let storefront = s.settings.creds.storefront.as_str();
    match target {
        MenuTarget::Queue { .. } => None,
        MenuTarget::Track { track, .. } => song_share_url(storefront, track),
        MenuTarget::Player => song_share_url(storefront, s.now.as_ref()?),
        MenuTarget::Album(id) => {
            let title = s
                .albums
                .get(id)
                .and_then(Load::ready)
                .map_or("", |a| a.title.as_str());
            share::album_link(storefront, id, title)
        }
        MenuTarget::Playlist(id) => {
            let title = s
                .playlists
                .get(id)
                .and_then(Load::ready)
                .map_or("", |p| p.title.as_str());
            share::playlist_link(storefront, id, title)
        }
        MenuTarget::Artist(id) => {
            let name = s
                .artists
                .get(id)
                .and_then(Load::ready)
                .map_or("", |a| a.name.as_str());
            share::artist_link(storefront, id, name)
        }
    }
}

/// The round "…" button. `key` must be unique in the window: the menu hangs from it.
pub fn more_button(
    key: String,
    label: &str,
    size: f32,
    target: MenuTarget,
    ink: Color,
    t: Theme,
) -> El {
    more_button_rc(Rc::from(key), label, size, Rc::new(target), ink, t)
}

/// Same as [`more_button`], sharing a pre-allocated key & target to avoid cloning `Track`s per row.
pub fn more_button_rc(
    key: Rc<str>,
    label: &str,
    size: f32,
    target: Rc<MenuTarget>,
    ink: Color,
    t: Theme,
) -> El {
    let anchor = Rc::clone(&key);
    el().key(&*key)
        .size(size, size)
        .radius(size / 2.0)
        .center()
        .hover(t.hover)
        .press(t.press)
        .role("button")
        .label(label)
        .focusable(true)
        .on_press(move |s: &mut Lyra, tx: &mut Tx| {
            open(s, tx, (*target).clone(), anchor.to_string());
        })
        .child(ic(&icons::MORE, size * 0.55, ink))
}

/// The in-app menu, mounted at the window root so no page clips it.
pub fn popover(s: &Lyra, m: &OpenMenu, t: Theme) -> El {
    let target = Rc::new(m.target.clone());
    let mut list = col().key("menu-items").w(236.0).px(5.0).py(5.0);
    for line in lines(s, &m.target) {
        list = list.child(match line {
            Line::Sep => kit::padded_divider(10.0, 4.0, t.sep, t),
            Line::Item { id, title, enabled } => {
                let target = Rc::clone(&target);
                kit::menu_row(
                    &format!("menu-{id}"),
                    &title,
                    enabled,
                    26.0,
                    (id == "add").then_some("›"),
                    t,
                    move |s: &mut Lyra, tx: &mut Tx| {
                        // "Add to Playlist" reads the anchor off the open menu.
                        if id != "add" {
                            s.menu = None;
                        }
                        run(s, tx, &target, id);
                    },
                )
            }
        });
    }
    kit::menu_popover(list, "menu", None, m.anchor.clone(), t, |s| s.menu = None)
}

/// Edge-scroll speed for a dragged playlist row, in points per second (negative near the
/// top edge, positive near the bottom edge, 0 inside the viewport away from either edge). Uses
/// the same edge zone, ramp curve and minimum speed as the playlist viewport's drag auto-scroll.
/// A captured pointer can travel outside the window in either axis; only its finite vertical
/// position matters, clamped to the nearest edge so the drag keeps scrolling at full edge speed
/// instead of stopping when the pointer drifts sideways.
fn row_drag_scroll_speed(pointer: [f32; 2], viewport: (f32, f32)) -> f32 {
    let viewport_ok = [viewport.0, viewport.1]
        .into_iter()
        .all(|extent| extent.is_finite() && extent > 0.0);
    if !viewport_ok || !pointer[0].is_finite() || !pointer[1].is_finite() {
        return 0.0;
    }
    let y = pointer[1].clamp(0.0, viewport.1);
    rune::DragAutoScroll::new(crate::ui::BOTTOM_CLEAR, 720.0)
        .min_speed(90.0)
        .speed(y, 0.0, viewport.1)
}

/// The grip that drags playlist row `i` into a new place (`row_h` tall rows).
pub fn grip(pid: String, track: String, i: usize, row_h: f32, t: Theme) -> El {
    use crate::ui::playlists::REORDER_SLOP;
    el().key(format!("grip-{pid}-{i}"))
        .size(22.0, 26.0)
        .center()
        .group_opacity(0.0, 1.0)
        .cursor(Cursor::Grab)
        .touch_drags_at_once()
        .click_slop(REORDER_SLOP)
        .role("button")
        .label(tr!("action.drag_to_reorder"))
        .child(ic(&icons::GRIP, 14.0, t.text3))
        .on_drag(
            move |s: &mut Lyra, d: &mut Drag, tx: &mut Tx| match d.phase {
                Phase::Down => {
                    tx.instant();
                    s.row_drag_settle = None;
                    let tracks: Rc<[String]> = playlist_track_ids(s, &pid).cloned().collect();
                    // The list can change before this row is drawn again.
                    if tracks.get(i) != Some(&track) {
                        return;
                    }
                    s.row_drag = Some(RowDrag {
                        playlist: pid.clone(),
                        tracks,
                        from: i,
                        to: i,
                        dy: 0.0,
                        start_scroll_y: s.current_scroll_y(),
                        armed: false,
                        auto_scroll_at: tx.clock(),
                    });
                }
                Phase::Move => {
                    let last = playlist_len(s, &pid).saturating_sub(1) as f32;
                    let now = tx.clock();
                    let live = s.live_scroll.get();
                    let window = s.window_size.get();
                    let viewport = (window.0, live.viewport_h.max(window.1));
                    let can_scroll =
                        s.can_reorder(&pid) && matches!(&s.page, Page::Playlist(id) if id == &pid);
                    let cur_scroll = s.current_scroll_y();
                    let mut target_changed = false;
                    let mut scroll = 0.0;
                    let mut keep_scrolling = false;
                    if let Some(r) = &mut s.row_drag {
                        if r.playlist != pid {
                            return;
                        }
                        let origin = r.from as f32;
                        let raw_dy = d.dy + (cur_scroll - r.start_scroll_y) as f32;
                        if !r.armed && raw_dy.abs() >= REORDER_SLOP {
                            r.armed = true;
                            r.auto_scroll_at = now;
                        }
                        if r.armed && can_scroll {
                            let dt = (now - r.auto_scroll_at).clamp(0.0, 0.05);
                            r.auto_scroll_at = now;
                            let speed = row_drag_scroll_speed(d.window, viewport);
                            let room = if speed > 0.0 {
                                (live.max_y - cur_scroll).max(0.0)
                            } else if speed < 0.0 {
                                cur_scroll.max(0.0)
                            } else {
                                0.0
                            };
                            if room > 0.0 {
                                let next = (cur_scroll + f64::from(speed) * dt)
                                    .clamp(0.0, live.max_y.max(0.0));
                                scroll = next - cur_scroll;
                                keep_scrolling = true;
                            }
                        } else {
                            r.auto_scroll_at = now;
                        }
                        if r.armed {
                            let raw_dy = d.dy + (cur_scroll + scroll - r.start_scroll_y) as f32;
                            let prev_to = r.to;
                            r.dy = raw_dy.clamp(-origin * row_h, (last - origin) * row_h);
                            r.to = (origin + r.dy / row_h).round().clamp(0.0, last) as usize;
                            target_changed = r.to != prev_to;
                        } else {
                            r.dy = 0.0;
                            r.to = r.from;
                        }
                    }
                    if scroll != 0.0 {
                        tx.scroll_by_f64("scroll", None, Some(scroll));
                    }
                    if keep_scrolling {
                        tx.drag_repeat_next_frame();
                    }
                    if target_changed {
                        tx.animated();
                    }
                }
                Phase::Up => {
                    if let Some(r) = s.row_drag.take() {
                        if !playlist_track_ids(s, &r.playlist).eq(r.tracks.iter()) {
                            tx.instant();
                            return;
                        }
                        if !d.cancelled() && r.from != r.to {
                            if r.armed {
                                tx.animated();
                            } else {
                                tx.instant();
                            }
                            s.move_playlist_track(&r.playlist, r.from, r.to);
                            s.row_drag_settle = r.armed.then_some((r.playlist, r.to, false));
                        } else {
                            if r.armed {
                                tx.motion(crate::theme::SNAP);
                            } else {
                                tx.instant();
                            }
                            s.row_drag_settle = r.armed.then_some((r.playlist, r.from, true));
                        }
                    }
                }
            },
        )
}

fn add_submenu(s: &Lyra, target: &MenuTarget) -> PopupMenu {
    let count = tracks_for(s, target).len();
    let mut menu = PopupMenu::new().item(PopupItem::new(
        "add-new",
        crate::ui::add_playlist::new_playlist_label(count),
    ));
    let playlist_rows = crate::ui::add_playlist::rows(s);
    if !playlist_rows.is_empty() {
        menu = menu.separator();
    }
    for row in playlist_rows {
        menu = menu.item(PopupItem::new(format!("add:{}", row.id), row.title).enabled(row.enabled));
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(lines: &[Line]) -> Vec<&'static str> {
        lines
            .iter()
            .filter_map(|l| match l {
                Line::Item { id, .. } => Some(*id),
                Line::Sep => None,
            })
            .collect()
    }

    #[test]
    fn row_drag_edge_scroll_speed_uses_both_edges_and_clamps_captured_pointer() {
        let viewport = (1280.0, 640.0);
        assert_eq!(row_drag_scroll_speed([400.0, 320.0], viewport), 0.0);
        assert_eq!(row_drag_scroll_speed([-1.0, 320.0], viewport), 0.0);
        assert_eq!(row_drag_scroll_speed([1281.0, 320.0], viewport), 0.0);
        assert_eq!(row_drag_scroll_speed([400.0, 320.0], (0.0, 640.0)), 0.0);
        assert_eq!(
            row_drag_scroll_speed([400.0, 320.0], (f32::NAN, 640.0)),
            0.0
        );
        assert_eq!(
            row_drag_scroll_speed([400.0, 320.0], (1280.0, f32::INFINITY)),
            0.0
        );
        assert_eq!(row_drag_scroll_speed([f32::NAN, 632.0], viewport), 0.0);
        assert_eq!(row_drag_scroll_speed([400.0, f32::NAN], viewport), 0.0);
        assert_eq!(row_drag_scroll_speed([400.0, f32::INFINITY], viewport), 0.0);
        let top_max = row_drag_scroll_speed([400.0, 0.0], viewport);
        let bottom_max = row_drag_scroll_speed([400.0, 640.0], viewport);
        assert_eq!(
            row_drag_scroll_speed([400.0, -1.0], viewport),
            top_max,
            "captured pointer above the window keeps full top-edge speed"
        );
        assert_eq!(
            row_drag_scroll_speed([400.0, 641.0], viewport),
            bottom_max,
            "captured pointer below the window keeps full bottom-edge speed"
        );
        assert_eq!(
            row_drag_scroll_speed([400.0, 700.0], viewport),
            bottom_max,
            "far below the window clamps to the same bottom-edge speed"
        );
        assert_eq!(
            row_drag_scroll_speed([-40.0, 632.0], viewport),
            row_drag_scroll_speed([400.0, 632.0], viewport),
            "horizontal travel left of the viewport keeps bottom-edge speed"
        );
        assert_eq!(
            row_drag_scroll_speed([1600.0, -30.0], viewport),
            top_max,
            "horizontal travel right of the viewport keeps top-edge speed"
        );
        let top = row_drag_scroll_speed([400.0, 8.0], viewport);
        let bottom = row_drag_scroll_speed([400.0, 632.0], viewport);
        assert!(
            top <= -90.0,
            "top edge scrolls up at >= min speed, got {top}"
        );
        assert!(
            bottom >= 90.0,
            "bottom edge scrolls down at >= min speed, got {bottom}"
        );
        assert!(
            row_drag_scroll_speed([400.0, 530.0], viewport) > 0.0,
            "bottom edge zone begins before the very edge"
        );
    }

    #[test]
    fn unavailable_song_keeps_info_but_omits_playback_and_download_actions() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.be.mock = false;
        let target = MenuTarget::Track {
            track: Box::new(Track {
                id: "1".into(),
                availability: lyra_core::Availability::Unavailable,
                ..Default::default()
            }),
            playlist: None,
        };
        let actions = ids(&lines(&s, &target));
        assert!(actions.contains(&"info"));
        assert!(
            !actions
                .iter()
                .any(|id| matches!(*id, "play" | "next" | "last" | "station" | "download"))
        );
        assert!(!actions.contains(&"remove-download"));
        s.downloads.collections = Load::Ready(vec![lyra_core::downloads::Collection {
            pin: crate::app::downloads::pin_for(&target).unwrap(),
            title: "Pinned".into(),
            artwork: None,
            tracks: vec![Track {
                id: "1".into(),
                ..Default::default()
            }],
            expected: 1,
        }]);
        let actions = ids(&lines(&s, &target));
        assert!(actions.contains(&"remove-download"));
        assert!(!actions.contains(&"download"));

        // A finished download can be replaced in another quality.
        let playable = MenuTarget::Track {
            track: Box::new(Track {
                id: "1".into(),
                ..Default::default()
            }),
            playlist: None,
        };
        let actions = lines(&s, &playable);
        assert!(titles(&actions).contains(&"Download again".to_string()));
        assert!(ids(&actions).contains(&"remove-download"));
    }

    #[test]
    fn song_menu_offers_queue_and_navigation() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let track = Track {
            id: "1".into(),
            album_id: Some("a".into()),
            ..Default::default()
        };
        s.hydrate_song_favorites(std::iter::once(&track));
        let l = lines(
            &s,
            &MenuTarget::Track {
                track: Box::new(track),
                playlist: None,
            },
        );
        assert_eq!(
            ids(&l),
            [
                "next",
                "last",
                "fav",
                "suggest-less",
                "station",
                "album",
                "add",
                "info",
                "add-lib",
                "share",
            ]
        );
        assert!(titles(&l).contains(&"Add to Library".to_string()));
        assert!(titles(&l).contains(&"Copy Link".to_string()));
        assert!(!titles(&l).iter().any(|title| title.contains("Remove")));
    }

    #[test]
    fn library_membership_hides_add_and_only_public_things_are_shared() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let saved = Track {
            id: "1".into(),
            album_id: Some("a".into()),
            in_library: true,
            ..Default::default()
        };
        s.hydrate_song_favorites(std::iter::once(&saved));
        let saved_lines = lines(
            &s,
            &MenuTarget::Track {
                track: Box::new(saved),
                playlist: None,
            },
        );
        assert_eq!(
            ids(&saved_lines),
            [
                "next",
                "last",
                "fav",
                "suggest-less",
                "station",
                "album",
                "add",
                "info",
                "share",
            ]
        );

        s.albums.insert(
            "a".into(),
            Load::Ready(lyra_core::Album {
                id: "a".into(),
                title: "Midnight Arcade".into(),
                in_library: true,
                artist_id: Some("artist-1".into()),
                ..Default::default()
            }),
        );
        let album = lines(&s, &MenuTarget::Album("a".into()));
        assert!(!ids(&album).contains(&"add-lib"));
        assert!(ids(&album).contains(&"share"));
        assert!(ids(&album).contains(&"artist"));
        assert!(ids(&album).contains(&"station"));

        s.playlists.insert(
            "pl-1".into(),
            Load::Ready(lyra_core::Playlist {
                id: "pl-1".into(),
                is_library: false,
                ..Default::default()
            }),
        );
        assert!(ids(&lines(&s, &MenuTarget::Playlist("pl-1".into()))).contains(&"add-lib"));
        s.playlists.insert(
            "p.mine".into(),
            Load::Ready(lyra_core::Playlist {
                id: "p.mine".into(),
                is_library: true,
                ..Default::default()
            }),
        );
        let owned = lines(&s, &MenuTarget::Playlist("p.mine".into()));
        assert!(!ids(&owned).contains(&"add-lib"));
        assert!(!ids(&owned).contains(&"share"), "nobody else can open it");
        assert!(ids(&owned).contains(&"find-duplicates"));
        assert!(titles(&owned).contains(&"Find Duplicates…".to_string()));

        let artist = lines(&s, &MenuTarget::Artist("artist-2".into()));
        assert_eq!(ids(&artist), ["station", "share"]);
        assert!(
            !titles(&artist)
                .iter()
                .any(|title| title.contains("Library"))
        );
    }

    #[test]
    fn share_links_follow_the_open_resource() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.settings.creds.storefront = "gb".into();
        s.albums.insert(
            "144".into(),
            Load::Ready(lyra_core::Album {
                id: "144".into(),
                title: "Midnight Arcade".into(),
                ..Default::default()
            }),
        );
        assert_eq!(
            share_url(&s, &MenuTarget::Album("144".into())).as_deref(),
            Some("https://music.apple.com/gb/album/midnight-arcade/144")
        );
        let track = Track {
            id: "9".into(),
            title: "Signal".into(),
            album: "Midnight Arcade".into(),
            album_id: Some("144".into()),
            ..Default::default()
        };
        assert_eq!(
            share_url(
                &s,
                &MenuTarget::Track {
                    track: Box::new(track),
                    playlist: None,
                }
            )
            .as_deref(),
            Some("https://music.apple.com/gb/album/midnight-arcade/144?i=9")
        );
        s.artists.insert(
            "159".into(),
            Load::Ready(lyra_core::Artist {
                id: "159".into(),
                name: "Taylor Swift".into(),
                ..Default::default()
            }),
        );
        assert_eq!(
            share_url(&s, &MenuTarget::Artist("159".into())).as_deref(),
            Some("https://music.apple.com/gb/artist/taylor-swift/159")
        );
    }

    fn titles(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|line| match line {
                Line::Item { title, .. } => Some(title.clone()),
                Line::Sep => None,
            })
            .collect()
    }

    #[test]
    fn player_menu_offers_miniplayer_entry() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        assert_eq!(ids(&lines(&s, &MenuTarget::Player)), ["miniplayer"]);
        let now = Track {
            id: "1".into(),
            album_id: Some("a".into()),
            artist_id: Some("ar".into()),
            ..Default::default()
        };
        s.now = Some(now.clone());
        s.hydrate_song_favorites(std::iter::once(&now));
        assert_eq!(
            ids(&lines(&s, &MenuTarget::Player)),
            [
                "miniplayer",
                "now-playing",
                "fav",
                "suggest-less",
                "album",
                "artist"
            ]
        );
    }

    #[test]
    fn album_menu_offers_add_to_playlist() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.load_album("album-0");
        let l = lines(&s, &MenuTarget::Album("album-0".into()));
        assert!(ids(&l).contains(&"add"));
        assert_eq!(
            crate::ui::add_playlist::new_playlist_label(
                tracks_for(&s, &MenuTarget::Album("album-0".into())).len()
            ),
            "Add to New Playlist…"
        );
    }

    fn enabled(lines: &[Line], target_id: &str) -> bool {
        lines
            .iter()
            .find_map(|line| match line {
                Line::Item { id, enabled, .. } if *id == target_id => Some(*enabled),
                _ => None,
            })
            .expect("menu item should exist")
    }

    #[test]
    fn play_next_loads_an_album_or_playlist_that_was_never_opened() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.play_album("album-0", Start::Play);
        let playlist = s.be.catalog.library_playlists().unwrap()[0].id.clone();
        for target in [
            MenuTarget::Album("album-1".into()),
            MenuTarget::Playlist(playlist),
        ] {
            assert!(tracks_for(&s, &target).is_empty());
            let before = s.queue.upcoming(1000).len();
            enqueue(&mut s, &target, Lyra::play_next);
            assert!(
                s.queue.upcoming(1000).len() > before,
                "{target:?} was not queued"
            );
        }
    }

    /// Puts an album back to loading and returns it.
    fn loading_album(s: &mut Lyra, id: &str) -> lyra_core::Album {
        s.load_album(id);
        match s.albums.insert(id.into(), Load::Loading) {
            Some(Load::Ready(album)) => album,
            _ => panic!("{id} did not load"),
        }
    }

    fn finish_loading(s: &mut Lyra, album: lyra_core::Album) {
        s.albums.insert(album.id.clone(), Load::Ready(album));
        s.resume_pending_play();
    }

    #[test]
    fn songs_queued_while_loading_stay_out_of_a_cleared_or_replaced_queue() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let target = MenuTarget::Album("album-1".into());

        // Shuffle after Play Next on the same album: the album plays once, shuffled.
        let album = loading_album(&mut s, "album-1");
        let songs = album.tracks.iter().filter(|t| t.playable()).count();
        enqueue(&mut s, &target, Lyra::play_next);
        s.play_album("album-1", Start::Shuffle);
        finish_loading(&mut s, album);
        assert!(s.queue.shuffle());
        assert_eq!(s.queue.remaining(), songs - 1);

        // Clear Queue after Play Next.
        let album = loading_album(&mut s, "album-1");
        enqueue(&mut s, &target, Lyra::play_next);
        s.clear_queue();
        finish_loading(&mut s, album);
        assert_eq!(s.queue.remaining(), 0);
    }

    #[test]
    fn songs_queued_behind_a_loading_album_play_after_it_starts() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let first = loading_album(&mut s, "album-0");
        let next = loading_album(&mut s, "album-1");
        let (first_song, next_song) = (first.tracks[0].id.clone(), next.tracks[0].id.clone());
        s.play_album("album-0", Start::Track(0));
        enqueue(
            &mut s,
            &MenuTarget::Album("album-1".into()),
            Lyra::play_next,
        );
        finish_loading(&mut s, next);
        finish_loading(&mut s, first);
        assert_eq!(s.queue.current().unwrap().id, first_song);
        assert_eq!(s.queue.upcoming(1)[0].id, next_song);
    }

    #[test]
    fn play_next_and_play_last_enabled_on_track_station_and_disabled_on_live_station() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.load_album("album-0");
        let track_target = MenuTarget::Track {
            track: Box::new(Track {
                id: "1".into(),
                ..Default::default()
            }),
            playlist: None,
        };
        let album_target = MenuTarget::Album("album-0".into());
        let playlist_target = MenuTarget::Playlist("pl-0".into());

        // Track station: Play Next and Play Last are enabled for tracks, albums, and playlists.
        s.play_station("ra.pop");
        assert!(s.queue.is_track_station());
        for target in [&track_target, &album_target, &playlist_target] {
            let menu_lines = lines(&s, target);
            assert!(enabled(&menu_lines, "next"));
            assert!(enabled(&menu_lines, "last"));
        }

        // Live stream station: Play Next and Play Last are disabled for tracks, albums, and playlists.
        s.queue.set_station(
            crate::station::StationSession {
                station: lyra_core::Station {
                    id: "ra.am1".into(),
                    name: "Apple Music 1".into(),
                    is_live: true,
                    format: lyra_core::StationFormat::Stream,
                    ..Default::default()
                },
                generation: 99,
                next_offset: 0,
                has_more: false,
                loading: false,
            },
            Vec::new(),
        );
        assert!(s.queue.is_live_station());
        for target in [&track_target, &album_target, &playlist_target] {
            let menu_lines = lines(&s, target);
            assert!(!enabled(&menu_lines, "next"));
            assert!(!enabled(&menu_lines, "last"));
        }
    }

    #[test]
    fn song_menu_offers_suggest_less_and_unfavourite_after_favoriting() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let track = Track {
            id: "t1".into(),
            title: "Song".into(),
            ..Track::default()
        };
        s.hydrate_song_favorites(std::iter::once(&track));
        let target = MenuTarget::Track {
            track: Box::new(track.clone()),
            playlist: None,
        };
        let menu = lines(&s, &target);
        assert_eq!(
            menu.iter().find_map(|line| match line {
                Line::Item { id, title, enabled } if *id == "fav" =>
                    Some((title.as_str(), *enabled)),
                _ => None,
            }),
            Some(("Favourite", true))
        );
        assert!(titles(&menu).contains(&"Suggest Less".to_string()));

        s.toggle_favorite(&track);
        let active = titles(&lines(&s, &target));
        assert!(active.contains(&"Remove from Favourites".to_string()));
        assert!(active.contains(&"Suggest Less".to_string()));
    }

    #[test]
    fn playlist_edit_menu_actions_require_editable_library_playlists() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let tracks = vec![
            Track {
                id: "a".into(),
                title: "A".into(),
                ..Track::default()
            },
            Track {
                id: "b".into(),
                title: "B".into(),
                ..Track::default()
            },
        ];
        let made =
            s.be.catalog
                .create_library_playlist("Mine", None, &tracks)
                .unwrap();
        let id = made.id.clone();
        s.playlists.insert(id.clone(), Load::Ready(made.clone()));
        let track_target = MenuTarget::Track {
            track: Box::new(tracks[0].clone()),
            playlist: Some((id.clone(), 0)),
        };
        let track_menu = lines(&s, &track_target);
        assert!(ids(&track_menu).contains(&"up"));
        assert!(ids(&track_menu).contains(&"down"));
        assert!(enabled(&track_menu, "remove-from-playlist"));

        s.playlist_filter = rune::TextEdit::new("a");
        let filtered = lines(&s, &track_target);
        assert!(!ids(&filtered).contains(&"up"));
        assert!(!enabled(&filtered, "remove-from-playlist"));

        let playlist_target = MenuTarget::Playlist(id.clone());
        assert!(enabled(&lines(&s, &playlist_target), "delete-playlist"));
        s.offline_mode = true;
        assert!(!enabled(&lines(&s, &playlist_target), "delete-playlist"));
        assert!(!enabled(&lines(&s, &track_target), "remove-from-playlist"));
        s.offline_mode = false;

        let mut tx = Tx::default();
        run(&mut s, &mut tx, &playlist_target, "delete-playlist");
        assert_eq!(
            s.delete_playlist_prompt.as_ref().map(|p| p.id.as_str()),
            Some(id.as_str())
        );
        s.cancel_delete_playlist();
        s.clear_playlist_filter();

        run(&mut s, &mut tx, &track_target, "remove-from-playlist");
        assert_eq!(s.playlists[&id].ready().unwrap().tracks.len(), 1);
    }

    #[test]
    fn song_pin_menu_uses_resolved_library_id_and_toggles_on_account() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        s.settings.account = crate::app::AccountUi::SignedIn {
            storefront: "us".into(),
        };
        s.settings.creds = lyra_core::Credentials {
            developer_token: "developer".into(),
            media_user_token: "media".into(),
            storefront: "us".into(),
        };
        let catalog_song = Track {
            id: "101".into(),
            cloud_id: Some("i.lib101".into()),
            title: "Pinned Song".into(),
            ..Track::default()
        };
        let target = MenuTarget::Track {
            track: Box::new(catalog_song.clone()),
            playlist: None,
        };
        let menu = lines(&s, &target);
        assert!(ids(&menu).contains(&"pin-song"));
        assert!(enabled(&menu, "pin-song"));
        assert!(titles(&menu).contains(&"Pin Song".to_string()));

        let mut tx = Tx::default();
        run(&mut s, &mut tx, &target, "pin-song");
        assert!(s.is_song_pinned(&catalog_song));
        assert_eq!(
            s.be.catalog.library_pins().unwrap()[0].id.as_str(),
            "i.lib101",
            "the resolved library ID, not the catalog ID, is sent"
        );
        let pinned = lines(&s, &target);
        assert!(titles(&pinned).contains(&"Unpin Song".to_string()));
        assert!(enabled(&pinned, "pin-song"));

        s.offline_mode = true;
        assert!(
            !ids(&lines(&s, &target)).contains(&"pin-song"),
            "offline hides the song pin action instead of offering a dead item"
        );
        s.offline_mode = false;
        run(&mut s, &mut tx, &target, "pin-song");
        assert!(!s.is_song_pinned(&catalog_song));

        // Catalog-only songs don't offer a pin action.
        let catalog_only = Track {
            id: "202".into(),
            title: "Catalog only".into(),
            ..Track::default()
        };
        let other = MenuTarget::Track {
            track: Box::new(catalog_only),
            playlist: None,
        };
        assert!(!ids(&lines(&s, &other)).contains(&"pin-song"));
    }

    #[test]
    fn music_video_menu_has_no_song_feedback_actions() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let video = Track {
            id: "9002".into(),
            title: "Clip".into(),
            is_music_video: true,
            ..Track::default()
        };
        s.hydrate_song_favorites(std::iter::once(&video));
        let target = MenuTarget::Track {
            track: Box::new(video.clone()),
            playlist: None,
        };
        let menu = lines(&s, &target);
        let menu_ids = ids(&menu);
        assert!(menu_ids.contains(&"watch-video"));
        assert!(!menu_ids.contains(&"fav"));
        assert!(!menu_ids.contains(&"suggest-less"));

        s.now = Some(video);
        let player = lines(&s, &MenuTarget::Player);
        let player_ids = ids(&player);
        assert!(!player_ids.contains(&"fav"));
        assert!(!player_ids.contains(&"suggest-less"));
    }

    #[test]
    fn song_favorite_menu_is_absent_until_account_state_is_known() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        s.sync = true;
        let track = Track {
            id: "42".into(),
            title: "Song".into(),
            ..Default::default()
        };
        let target = MenuTarget::Track {
            track: Box::new(track.clone()),
            playlist: None,
        };
        assert!(!ids(&lines(&s, &target)).contains(&"fav"));
        s.hydrate_song_favorites(std::iter::once(&track));
        assert!(ids(&lines(&s, &target)).contains(&"fav"));

        s.be.mock = false;
        s.settings.creds = lyra_core::Credentials::default();
        assert!(!ids(&lines(&s, &target)).contains(&"fav"));
    }

    #[test]
    fn artist_menu_offers_favourite_only_when_the_state_is_known() {
        let mut s = Lyra::new(crate::backend::Backend::mock(), Default::default());
        let id = "7";
        s.artists.insert(
            id.into(),
            Load::Ready(lyra_core::Artist {
                id: id.into(),
                name: "Artist".into(),
                favorite: lyra_core::FavoriteState::NotFavorite,
                ..Default::default()
            }),
        );
        let target = MenuTarget::Artist(id.into());
        assert_eq!(ids(&lines(&s, &target)), ["fav-artist", "station", "share"]);
        assert!(titles(&lines(&s, &target)).contains(&"Favourite Artist".to_string()));

        if let Load::Ready(artist) = s.artists.get_mut(id).unwrap() {
            artist.favorite = lyra_core::FavoriteState::Favorite;
        }
        assert!(titles(&lines(&s, &target)).contains(&"Unfavourite Artist".to_string()));

        if let Load::Ready(artist) = s.artists.get_mut(id).unwrap() {
            artist.favorite = lyra_core::FavoriteState::Unknown;
        }
        assert_eq!(ids(&lines(&s, &target)), ["station", "share"]);
    }
}
