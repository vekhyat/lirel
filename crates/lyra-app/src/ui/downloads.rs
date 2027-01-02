use std::rc::Rc;
use std::sync::Arc;

use lyra_core::{
    PlayerState, Track,
    downloads::{Collection, Kind, Pin},
};
use rune::{Color, El, GrowthSpec, VirtualFill, col, el, row, text};

use super::{
    kit::{self, ChildOpt, ic, secondary_btn},
    pages,
    settings::detail_reveal,
};
use crate::{
    app::{
        Load, Lyra,
        downloads::{CollectionOfflineStatus, TrackOfflineStatus},
    },
    icons,
    queue::Start,
    theme::{self, Theme, fmt_time},
};

const VIRTUAL_COLLECTION_H: f32 = 44.0;
const VIRTUAL_TRACK_H: f32 = 48.0;
const VIRTUAL_COLLECTION_TRACKS_GAP: f32 = 8.0;
const VIRTUAL_COLLECTION_GAP: f32 = 16.0;
const DOWNLOADS_VIRTUAL_COLLECTION_THRESHOLD: usize = 4;
const DOWNLOADS_VIRTUAL_ROW_THRESHOLD: usize = 16;

#[derive(Clone, Copy)]
enum DownloadListRow {
    Collection(usize),
    Track { collection: usize, track: usize },
}

fn pin_kind_tag(kind: &Kind) -> u8 {
    match kind {
        Kind::Song => 0,
        Kind::Album => 1,
        Kind::Playlist => 2,
    }
}

fn download_list_rows(items: &[Collection], selected: Option<&Pin>) -> Vec<DownloadListRow> {
    let mut rows = Vec::new();
    for (collection_idx, collection) in items.iter().enumerate() {
        rows.push(DownloadListRow::Collection(collection_idx));
        if selected == Some(&collection.pin) {
            rows.extend(
                (0..collection.tracks.len()).map(|track| DownloadListRow::Track {
                    collection: collection_idx,
                    track,
                }),
            );
        }
    }
    rows
}

fn download_row_height(rows: &[DownloadListRow], index: usize) -> f32 {
    match rows.get(index).copied() {
        Some(DownloadListRow::Collection(_)) => {
            let next_is_track = matches!(rows.get(index + 1), Some(DownloadListRow::Track { .. }));
            let has_more = index + 1 < rows.len();
            VIRTUAL_COLLECTION_H
                + if next_is_track {
                    VIRTUAL_COLLECTION_TRACKS_GAP
                } else if has_more {
                    VIRTUAL_COLLECTION_GAP
                } else {
                    0.0
                }
        }
        Some(DownloadListRow::Track { .. }) => {
            let last_track = !matches!(rows.get(index + 1), Some(DownloadListRow::Track { .. }));
            let has_more = index + 1 < rows.len();
            VIRTUAL_TRACK_H
                + if last_track && has_more {
                    VIRTUAL_COLLECTION_GAP
                } else {
                    0.0
                }
        }
        None => VIRTUAL_COLLECTION_H,
    }
}

pub fn page(s: &Lyra, _width: f32, t: Theme) -> El {
    let mut body = col()
        .key("downloaded-page")
        .w_full()
        .gap(16.0)
        .motion(theme::SNAP)
        .child(pages::page_header(tr!("downloads.title"), None, t).key("downloads-head"))
        .child(offline_mode_bar(s, t))
        .child_opt(s.downloads.active.as_ref().map(|job| {
            let p = job.progress;
            let fraction = if p.total == 0 {
                0.0
            } else {
                (p.bytes as f32 / p.total as f32).clamp(0.0, 1.0)
            };
            let overall = ((p.done as f32 + fraction) / p.songs.max(1) as f32).clamp(0.0, 1.0);
            let status = if job.stopping() {
                tr!("downloads.stopping").to_owned()
            } else {
                tr_count!(
                    "downloads.progress",
                    p.songs,
                    done = p.done,
                    percent = (overall * 100.0).floor() as u32
                )
            };
            detail_reveal(
                kit::surface_card("download-job", t)
                    .child(
                        row()
                            .w_full()
                            .center_y()
                            .gap(14.0)
                            .child(
                                col()
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(3.0)
                                    .child(kit::label_wrap(
                                        tr!("downloads.downloading", title = job.title),
                                        theme::BODY_STRONG,
                                        t.text,
                                    ))
                                    .child(kit::label(status, theme::SMALL, t.text2)),
                            )
                            .child_opt((!job.stopping()).then(|| {
                                secondary_btn("download-stop", None, tr!("action.stop"), t)
                                    .on_press(|s: &mut Lyra| s.stop_download())
                            })),
                    )
                    .child(
                        el().key("download-job-bar")
                            .w_full()
                            .h(4.0)
                            .radius(2.0)
                            .fill(t.surface_alt)
                            .child(
                                el().key("download-job-fill")
                                    .w_frac(overall)
                                    .h(4.0)
                                    .radius(2.0)
                                    .fill(t.accent)
                                    .motion(theme::SNAP),
                            ),
                    ),
            )
        }))
        .child_opt(s.downloads.problem.as_ref().map(|message| {
            kit::label_wrap(message.as_str(), theme::SMALL, t.red)
                .key("download-problem")
                .role("alert")
        }));

    let items = match &s.downloads.collections {
        Load::Ready(items) => items.as_slice(),
        Load::Failed(message) => return body.child(pages::failed("downloads-failed", message, t)),
        Load::Idle if s.be.mock => &[],
        _ => return body.child(pages::loading("downloads-loading", t)),
    };
    if items.is_empty() && s.downloads.active.is_none() {
        return body.child(kit::empty_state(
            "downloads-empty",
            &icons::DOWNLOAD,
            tr!("downloads.empty"),
            tr!("downloads.empty_note"),
            t,
        ));
    }
    let selected = s.downloads.selected.as_ref();
    let selected_collection =
        selected.and_then(|pin| items.iter().find(|collection| &collection.pin == pin));
    let selected_tracks = selected_collection.map_or(0, |collection| collection.tracks.len());
    let total_rows = items.len() + selected_tracks;
    if items.len() > DOWNLOADS_VIRTUAL_COLLECTION_THRESHOLD
        || total_rows > DOWNLOADS_VIRTUAL_ROW_THRESHOLD
    {
        return body.child(downloads_virtual_list(s, items, selected, t));
    }
    for (i, collection) in items.iter().enumerate() {
        let mut group = col()
            .key(format!(
                "download-item-{:?}-{}",
                collection.pin.kind, collection.pin.id
            ))
            .w_full()
            .gap(8.0)
            .motion(theme::SNAP)
            .child(collection_row(s, collection, i, t));
        if selected == Some(&collection.pin) {
            let pin = Rc::new(collection.pin.clone());
            let mut songs = col().key("downloaded-songs").w_full().gap(0.0);
            for (track_idx, track) in collection.tracks.iter().enumerate() {
                let pin = Rc::clone(&pin);
                songs = songs.child(downloaded_track_row(s, track, track_idx, t, move |s| {
                    s.play_download(&pin, Start::Track(track_idx))
                }));
            }
            group = group.child(detail_reveal(songs));
        }
        body = body.child(group);
    }
    body
}

fn downloads_virtual_list(s: &Lyra, items: &[Collection], selected: Option<&Pin>, t: Theme) -> El {
    let rows: Arc<[DownloadListRow]> = download_list_rows(items, selected).into();
    let count = rows.len();
    let key_rows = Arc::clone(&rows);
    let build_rows = Arc::clone(&rows);
    let height_rows = Arc::clone(&rows);
    let selected_collection =
        selected.and_then(|pin| items.iter().find(|collection| &collection.pin == pin));
    let heights_version = (
        crate::i18n::revision(),
        items.len(),
        selected.map(|pin| (pin_kind_tag(&pin.kind), pin.id.as_str())),
        selected_collection.map(|collection| collection.tracks.len()),
    );
    let version = (
        heights_version,
        s.downloads.status_generation,
        s.now.as_ref().map(|track| track.id.as_str()),
        s.is_playing(),
        s.downloads.busy(),
    );
    col()
        .key("downloads-virtual-list")
        .w_full()
        .gap(0.0)
        .growth(GrowthSpec::default())
        .motion(theme::SNAP)
        .virtual_rows_key_with(
            count,
            VIRTUAL_COLLECTION_H + VIRTUAL_COLLECTION_GAP,
            move |s: &Lyra, i, emit| {
                let Some(row) = key_rows.get(i).copied() else {
                    emit(&format!("download-row-missing-{i}"));
                    return;
                };
                match row {
                    DownloadListRow::Collection(collection_idx) => {
                        let pin = s
                            .downloads
                            .collections
                            .ready()
                            .and_then(|items| items.get(collection_idx))
                            .map(|collection| &collection.pin);
                        match pin {
                            Some(pin) => {
                                let prefix = format!("download-row-c-{}-", pin_kind_tag(&pin.kind));
                                kit::emit_indexed_key(&prefix, &pin.id, i, emit);
                            }
                            None => emit(&format!("download-row-missing-{i}")),
                        }
                    }
                    DownloadListRow::Track { collection, track } => {
                        let id = s
                            .downloads
                            .collections
                            .ready()
                            .and_then(|items| items.get(collection))
                            .and_then(|collection| collection.tracks.get(track))
                            .map_or("", |track| track.id.as_str());
                        let prefix = format!("download-row-t-{collection}-{track}-");
                        kit::emit_indexed_key(&prefix, id, i, emit);
                    }
                }
            },
            move |s: &Lyra, i| {
                let Some(row) = build_rows.get(i).copied() else {
                    return el();
                };
                let Some(items) = s.downloads.collections.ready() else {
                    return el();
                };
                match row {
                    DownloadListRow::Collection(collection_idx) => {
                        let Some(collection) = items.get(collection_idx) else {
                            return el();
                        };
                        let next_is_track =
                            matches!(build_rows.get(i + 1), Some(DownloadListRow::Track { .. }));
                        let padding = if next_is_track {
                            VIRTUAL_COLLECTION_TRACKS_GAP
                        } else if i + 1 < build_rows.len() {
                            VIRTUAL_COLLECTION_GAP
                        } else {
                            0.0
                        };
                        col().w_full().pb(padding).motion(theme::SNAP).child(
                            col()
                                .key(format!(
                                    "download-item-{:?}-{}",
                                    collection.pin.kind, collection.pin.id
                                ))
                                .w_full()
                                .child(collection_row(s, collection, collection_idx, t)),
                        )
                    }
                    DownloadListRow::Track { collection, track } => {
                        let Some(collection) = items.get(collection) else {
                            return el();
                        };
                        let Some(song) = collection.tracks.get(track) else {
                            return el();
                        };
                        let last_track =
                            !matches!(build_rows.get(i + 1), Some(DownloadListRow::Track { .. }));
                        let padding = if last_track && i + 1 < build_rows.len() {
                            VIRTUAL_COLLECTION_GAP
                        } else {
                            0.0
                        };
                        let pin = Rc::new(collection.pin.clone());
                        let row = downloaded_track_row(s, song, track, t, move |s| {
                            s.play_download(&pin, Start::Track(track))
                        });
                        let revealed = if track == 0 {
                            detail_reveal(col().key("downloaded-songs").w_full().child(row))
                        } else {
                            detail_reveal(col().w_full().child(row))
                        };
                        col()
                            .w_full()
                            .pb(padding)
                            .motion(theme::SNAP)
                            .child(revealed)
                    }
                }
            },
        )
        .virtual_row_heights(move |_: &Lyra, i| download_row_height(&height_rows, i))
        .virtual_row_heights_version(heights_version)
        .virtual_rows_version(version)
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy)
}

fn offline_mode_bar(s: &Lyra, t: Theme) -> El {
    let on = s.offline_mode;
    let subtitle = if on {
        tr!("downloads.offline_on_note")
    } else {
        tr!("downloads.offline_off_note")
    };
    let toggle_label = if on {
        tr!("label.on")
    } else {
        tr!("label.off")
    };
    let toggle = row()
        .key("offline-mode-toggle")
        .h(30.0)
        .px(12.0)
        .gap(6.0)
        .center_y()
        .radius(15.0)
        .fill(if on { t.accent } else { t.control })
        .border(t.hair, if on { t.accent } else { t.sep })
        .role("switch")
        .label(tr!("downloads.offline_mode"))
        .checked(on)
        .focusable(true)
        .hover(if on {
            Color::WHITE.alpha(0.10)
        } else {
            t.hover
        })
        .press(if on {
            Color::BLACK.alpha(0.12)
        } else {
            t.press
        })
        .press_scale(0.97)
        .motion(theme::SNAP)
        .on_press(|s: &mut Lyra| s.toggle_offline_mode())
        .child_opt(on.then(|| ic(&icons::CHECK, 12.0, Color::WHITE).key("check")))
        .child(
            kit::label(
                toggle_label,
                theme::SMALL_STRONG,
                if on { Color::WHITE } else { t.text },
            )
            .key("label"),
        );
    kit::surface_card("offline-mode-bar", t).child(
        row()
            .w_full()
            .center_y()
            .gap(14.0)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(3.0)
                    .child(
                        row()
                            .gap(6.0)
                            .center_y()
                            .flex_wrap()
                            .child(kit::label(
                                tr!("downloads.offline_mode"),
                                theme::BODY_STRONG,
                                t.text,
                            ))
                            .child(kit::beta_badge("offline-beta", t)),
                    )
                    .child(kit::label_wrap(subtitle, theme::SMALL, t.text2)),
            )
            .child(toggle),
    )
}

fn readiness_badge(key: &str, label: &str, ready: bool, t: Theme) -> El {
    let fill = if ready {
        t.accent.alpha(0.14)
    } else {
        t.surface_alt
    };
    let border = if ready {
        t.accent.alpha(0.32)
    } else {
        t.badge_border
    };
    let ink = if ready { t.accent_text } else { t.text2 };
    row()
        .key(key)
        .h(20.0)
        .px(7.0)
        .gap(4.0)
        .center_y()
        .radius(10.0)
        .fill(fill)
        .border(t.hair, border)
        .role("status")
        .label(label)
        .child_opt(ready.then(|| ic(&icons::CHECK, 10.0, ink)))
        .child(text(label).font(theme::TINY).color(ink))
}

fn collection_row(s: &Lyra, collection: &Collection, index: usize, t: Theme) -> El {
    let pin = Rc::new(collection.pin.clone());
    let play = Rc::clone(&pin);
    let remove = Rc::clone(&pin);
    let selected = s.downloads.selected.as_ref() == Some(&collection.pin);
    let detail = if collection.complete() {
        let songs = tr_count!("count.songs", collection.tracks.len());
        match collection.pin.kind {
            Kind::Song => collection
                .tracks
                .first()
                .map(|track| track.artist.clone())
                .unwrap_or_default(),
            Kind::Album => tr!("downloads.kind_album", songs = songs),
            Kind::Playlist => tr!("downloads.kind_playlist", songs = songs),
        }
    } else {
        tr_count!(
            "downloads.partial",
            collection.expected,
            done = collection.tracks.len()
        )
    };
    let offline_status = s.collection_offline_status(collection);
    let badge_text = offline_status.badge_label();
    let badge_ready = matches!(
        offline_status,
        CollectionOfflineStatus::AllReady | CollectionOfflineStatus::Partial { .. }
    );
    let actions = row()
        .center_y()
        .gap(8.0)
        .child(
            secondary_btn(
                &format!("download-play-{index}"),
                None,
                tr!("action.play"),
                t,
            )
            .on_press(move |s: &mut Lyra| s.play_download(&play, Start::Play)),
        )
        .child_opt((!s.downloads.busy()).then(|| {
            secondary_btn(
                &format!("download-remove-{index}"),
                None,
                tr!("action.remove_download"),
                t,
            )
            .on_press(move |s: &mut Lyra| s.remove_download((*remove).clone()))
        }));
    row()
        .key(format!("download-group-{index}"))
        .w_full()
        .center_y()
        .gap(12.0)
        .child(kit::artwork(
            s,
            collection.artwork.as_ref(),
            44.0,
            44.0,
            6.0,
            t,
        ))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .key(format!("download-select-{index}"))
                .focusable(true)
                .role("button")
                .label(tr!("downloads.show_songs", title = collection.title))
                .checked(selected)
                .on_press(move |s: &mut Lyra| s.select_download_collection((*pin).clone()))
                .child(
                    text(collection.title.as_str())
                        .font(theme::BODY_STRONG)
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(8.0)
                        .child(text(detail).font(theme::SMALL).color(t.text2).truncate())
                        .child(readiness_badge(
                            &format!("download-collection-status-{index}"),
                            &badge_text,
                            badge_ready,
                            t,
                        )),
                ),
        )
        .child(actions)
}

fn downloaded_track_row(
    s: &Lyra,
    tr: &Track,
    i: usize,
    t: Theme,
    on_play: impl Fn(&mut Lyra) + 'static,
) -> El {
    let current = s.now.as_ref().is_some_and(|n| n.id == tr.id);
    let playing = current && s.status.state == PlayerState::Playing;
    let status = s.track_offline_status(tr);
    let badge_text = match status {
        TrackOfflineStatus::Ready => status.badge_label().to_owned(),
        TrackOfflineStatus::LeaseCached { .. } => status.detail_label(),
        TrackOfflineStatus::NeedsOnlineKey => status.badge_label().to_owned(),
    };
    let mut thumb = el()
        .size(34.0, 34.0)
        .radius(4.0)
        .clip_rounded(4.0)
        .child(kit::thumb(s, tr, 34.0, t));
    thumb = thumb.child(
        kit::pin_fill(el())
            .center()
            .fill(Color::BLACK.alpha(0.45))
            .group_opacity(if current { 1.0 } else { 0.0 }, 1.0)
            .child(if current {
                kit::equalizer("eq", playing, Color::WHITE)
            } else {
                ic(&icons::PLAY, 12.0, Color::WHITE)
            }),
    );

    let title_row = kit::title_with_explicit(
        &tr.title,
        theme::BODY,
        if current { t.accent_text } else { t.text },
        5.0,
        tr.explicit,
        false,
        t,
    );
    let mut r = row()
        .key(format!("download-track-{}-{i}", tr.id))
        .w_full()
        .h(48.0)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .radius(6.0)
        .hover_group()
        .hover(t.hover)
        .press(t.press)
        .role("button")
        .label(tr!(
            "collection.length",
            songs = tr.title,
            length = status.badge_label()
        ))
        .focusable(true)
        .on_press(on_play);
    if current {
        r = r.fill(t.accent.alpha(0.10));
    } else if !i.is_multiple_of(2) {
        r = r.fill(t.row_alt);
    }
    r.child(thumb)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(title_row)
                .child(
                    text(tr.artist.as_str())
                        .font(theme::SMALL)
                        .color(t.text2)
                        .w_full()
                        .truncate(),
                ),
        )
        .child(readiness_badge(
            &format!("download-track-status-{i}"),
            &badge_text,
            status.available_offline(),
            t,
        ))
        .child(
            row().w(44.0).justify_end().child(
                text(fmt_time(tr.duration_ms))
                    .font(theme::NUM)
                    .color(t.text3),
            ),
        )
}

pub fn cache_settings(s: &Lyra, t: Theme) -> El {
    let usage = match &s.downloads.cache_size {
        Load::Ready(n) if *n >= 1 << 30 => {
            tr!(
                "downloads.used_gib",
                size = format!("{:.2}", *n as f64 / (1u64 << 30) as f64)
            )
        }
        Load::Ready(n) if *n > 0 => tr!(
            "downloads.used_mib",
            size = format!("{:.1}", *n as f64 / (1u64 << 20) as f64)
        ),
        Load::Ready(_) => tr!("downloads.used_none").into(),
        Load::Failed(message) => message.clone(),
        _ => tr!("downloads.calculating").into(),
    };
    let mut options = row()
        .w_full()
        .gap(6.0)
        .role("radiogroup")
        .label(tr!("downloads.cache_limit"));
    for (cap, label) in [
        (0, tr!("label.off")),
        (1, "1 GiB"),
        (2, "2 GiB"),
        (5, "5 GiB"),
        (10, "10 GiB"),
    ] {
        let selected = s.media_cache_gib == cap;
        options = options.child(
            secondary_btn(&format!("cache-limit-{cap}"), None, label, t)
                .role("radio")
                .checked(selected)
                .fill(if selected {
                    t.accent.alpha(0.14)
                } else {
                    t.surface_alt
                })
                .on_press(move |s: &mut Lyra| s.set_media_cache_limit(cap)),
        );
    }
    col()
        .key("playback-media-cache")
        .w_full()
        .gap(8.0)
        .child(text(tr!("downloads.cache")).font(theme::BODY).color(t.text))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(usage)
                        .font(theme::SMALL)
                        .color(t.text2)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    secondary_btn("clear-media-cache", None, tr!("downloads.clear_cache"), t)
                        .on_press(|s: &mut Lyra| s.clear_media_cache()),
                ),
        )
        .child(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{LibTab, Page};
    use lyra_core::downloads::Pin;
    use rune::{Env, Runtime};

    #[test]
    fn downloaded_page_renders_offline_toggle_and_per_track_readiness_badges() {
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Downloaded);

        let upload = Track {
            id: "i.LocalDemo1".into(),
            title: "Garage Demo".into(),
            artist: "Home Studio".into(),
            duration_ms: 145_000,
            ..Default::default()
        };
        let cached_drm = Track {
            id: "1001".into(),
            title: "Warmed Catalog".into(),
            artist: "Neon Tides".into(),
            duration_ms: 210_000,
            ..Default::default()
        };
        let expired_drm = Track {
            id: "1002".into(),
            title: "Expired Catalog".into(),
            artist: "Neon Tides".into(),
            duration_ms: 198_000,
            ..Default::default()
        };

        let pin = Pin {
            kind: Kind::Playlist,
            id: "p.offline-mix".into(),
        };
        app.downloads.collections = Load::Ready(vec![Collection {
            pin: pin.clone(),
            title: "Flight Mix".into(),
            artwork: None,
            tracks: vec![upload, cached_drm, expired_drm],
            expected: 3,
        }]);
        app.downloads.selected = Some(pin);
        app.downloads
            .statuses
            .insert("i.LocalDemo1".into(), TrackOfflineStatus::Ready);
        app.downloads.statuses.insert(
            "1001".into(),
            TrackOfflineStatus::LeaseCached {
                expires_in_secs: 3 * 3600,
            },
        );
        app.downloads
            .statuses
            .insert("1002".into(), TrackOfflineStatus::NeedsOnlineKey);

        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 820.0), Env::default());
        rt.frame(0.0);

        let elements = rt.elements();
        let by_key = |k: &str| elements.iter().find(|e| e.key.as_deref() == Some(k));

        // Offline Mode toggle starts off and exposes switch semantics.
        let toggle = by_key("offline-mode-toggle").expect("offline mode toggle rendered");
        assert_eq!(toggle.role, "switch");
        assert_eq!(toggle.label.as_deref(), Some("Offline Mode"));
        assert!(toggle.focusable);
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("Off")));

        // Collection readiness badge accurately reflects 2 of 3 tracks ready offline.
        let col_badge = by_key("download-collection-status-0").expect("collection badge rendered");
        assert_eq!(col_badge.label.as_deref(), Some("2/3 available offline"));

        // Per-track badges distinguish Ready, LeaseCached, and NeedsOnlineKey.
        assert_eq!(
            by_key("download-track-status-0").and_then(|e| e.label.as_deref()),
            Some("Available offline")
        );
        assert_eq!(
            by_key("download-track-status-1").and_then(|e| e.label.as_deref()),
            Some("Available offline · Key ~3h")
        );
        assert_eq!(
            by_key("download-track-status-2").and_then(|e| e.label.as_deref()),
            Some("Needs network to refresh key")
        );

        // Clicking Offline Mode toggle turns Offline Mode on and updates switch label/copy.
        rt.click("offline-mode-toggle");
        rt.frame(0.1);
        assert!(rt.state.offline_mode);
        let elements = rt.elements();
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("On")));
        assert!(elements.iter().any(|e| {
            e.text
                .as_deref()
                .is_some_and(|t| t.contains("Offline Mode is on."))
        }));

        // Playing a downloaded track works directly from Downloaded while in Offline Mode
        // and signed out of catalog web API.
        assert!(!rt.state.settings.creds.signed_in());
        rt.click("download-track-i.LocalDemo1-0");
        rt.frame(0.2);
        assert_eq!(
            rt.state.now.as_ref().map(|t| t.id.as_str()),
            Some("i.LocalDemo1")
        );
        assert!(rt.find("offline-beta").is_some());
    }

    #[test]
    fn download_progress_bar_fills_full_width_at_100_percent() {
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Downloaded);
        app.downloads.active = Some(crate::app::downloads::Job::preview(
            Pin {
                kind: Kind::Album,
                id: "alb-1".into(),
            },
            "Midnight Arcade",
            lyra_core::downloads::Progress {
                done: 1,
                songs: 1,
                bytes: 100,
                total: 100,
            },
        ));
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 820.0), Env::default());
        rt.frame(0.0);
        let track = rt.presented("download-job-bar").expect("bar").0;
        let fill = rt.presented("download-job-fill").expect("fill").0;
        assert!(
            track[2] > 600.0,
            "wide page progress track should exceed old 400px cap: {track:?}"
        );
        assert!(
            (fill[2] - track[2]).abs() < 1.0,
            "100% fill ({:.1}) must fill entire track ({:.1})",
            fill[2],
            track[2]
        );
        rt.click("download-stop");
        rt.frame(0.1);
        assert!(rt.state.downloads.active.as_ref().unwrap().stopping());
        assert!(rt.find("download-stop").is_none());
    }

    #[test]
    fn downloads_progress_bar_glides_and_collection_tracks_reveal_smoothly() {
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Downloaded);
        let pin0 = Pin {
            kind: Kind::Album,
            id: "alb-0".into(),
        };
        let pin1 = Pin {
            kind: Kind::Album,
            id: "alb-1".into(),
        };
        let mk_track = |id: &str, title: &str| Track {
            id: id.into(),
            title: title.into(),
            artist: "Neon Tides".into(),
            duration_ms: 190_000,
            ..Default::default()
        };
        app.downloads.collections = Load::Ready(vec![
            Collection {
                pin: pin0.clone(),
                title: "Midnight Arcade".into(),
                artwork: None,
                tracks: vec![
                    mk_track("t-0", "Opening Signal"),
                    mk_track("t-1", "Glass Horizon"),
                    mk_track("t-2", "Afterglow"),
                ],
                expected: 3,
            },
            Collection {
                pin: pin1,
                title: "Harbour Lights".into(),
                artwork: None,
                tracks: vec![mk_track("t-3", "Drift")],
                expected: 1,
            },
        ]);
        app.downloads.active = Some(crate::app::downloads::Job::preview(
            pin0,
            "Midnight Arcade",
            lyra_core::downloads::Progress {
                done: 2,
                songs: 10,
                bytes: 0,
                total: 100,
            },
        ));

        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..40 {
            rt.frame(0.02);
        }
        assert!(!rt.frame(0.02), "downloads page must settle idle");

        // 1. Progress bar width glides smoothly between steps.
        let fill_start = rt.presented("download-job-fill").expect("fill start").0[2];
        rt.update(|s, tx| {
            tx.animated();
            s.downloads.active.as_mut().unwrap().progress.done = 8;
        });
        rt.frame(0.05);
        let fill_mid = rt.presented("download-job-fill").expect("fill mid").0[2];
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let fill_end = rt.presented("download-job-fill").expect("fill end").0[2];
        assert!(
            fill_start < fill_mid && fill_mid < fill_end,
            "download progress fill must glide: start={fill_start}, mid={fill_mid}, end={fill_end}"
        );
        assert!(!rt.frame(0.02));

        // 2. Expanding a collection reveals downloaded-songs smoothly and glides the next row down.
        let row1_before = rt.presented("download-group-1").expect("group 1").0;
        rt.click("download-group-0");
        rt.frame(0.10);
        let (_, songs_mid_op) = rt.presented("downloaded-songs").expect("downloaded-songs");
        let row1_mid = rt.presented("download-group-1").expect("group 1 mid").0;
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let row1_after = rt.presented("download-group-1").expect("group 1 after").0;
        assert!(
            songs_mid_op > 0.05 && songs_mid_op < 0.95,
            "downloaded-songs should fade in smoothly: mid_op={songs_mid_op}"
        );
        assert!(
            row1_before[1] < row1_mid[1] && row1_mid[1] < row1_after[1],
            "collection below expanded tracks must glide down: before={row1_before:?}, mid={row1_mid:?}, after={row1_after:?}"
        );
        assert!(!rt.frame(0.02));

        // 3. Reduce Motion lands progress and expansion immediately.
        rt.update(|s, _| s.reduce_motion = true);
        rt.frame(0.02);
        rt.update(|s, tx| {
            tx.animated();
            s.downloads.active.as_mut().unwrap().progress.done = 10;
        });
        rt.frame(0.016);
        let rm_fill = rt.presented("download-job-fill").expect("rm fill").0[2];
        let track_w = rt.presented("download-job-bar").expect("bar").0[2];
        assert!(
            (rm_fill - track_w).abs() < 1.0,
            "Reduce Motion must land progress bar immediately: fill={rm_fill}, track={track_w}"
        );
    }

    #[test]
    fn large_downloads_page_virtualizes_rows_and_preserves_selection_scroll_and_focus_on_refresh() {
        use crate::app::{LibTab, Page};
        use lyra_core::downloads::Pin;

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.page = Page::Library(LibTab::Downloaded);
        let mut collections = Vec::new();
        for ci in 0..80u32 {
            let count = if ci == 0 { 80 } else { 3 };
            let tracks: Vec<Track> = (0..count)
                .map(|ti| Track {
                    id: format!("dl-{ci}-{ti}"),
                    title: format!("Song {ti}"),
                    artist: "Bench Artist".into(),
                    duration_ms: 180_000,
                    ..Default::default()
                })
                .collect();
            for track in &tracks {
                app.downloads
                    .statuses
                    .insert(track.id.clone(), TrackOfflineStatus::Ready);
            }
            collections.push(Collection {
                pin: Pin {
                    kind: Kind::Album,
                    id: format!("alb-{ci}"),
                },
                title: format!("Album {ci}"),
                artwork: None,
                expected: count,
                tracks,
            });
        }
        let pin0 = collections[0].pin.clone();
        app.downloads.collections = Load::Ready(collections);
        app.downloads.selected = Some(pin0.clone());

        let mut rt = Runtime::new(app, crate::ui::view, (1100.0, 700.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.2);
        assert!(rt.find("downloads-virtual-list").is_some());
        let elements = rt.elements();
        let collection_rows = elements
            .iter()
            .filter(|e| {
                !e.exiting
                    && e.key
                        .as_deref()
                        .is_some_and(|key| key.starts_with("download-group-"))
            })
            .count();
        let track_rows = elements
            .iter()
            .filter(|e| {
                !e.exiting
                    && e.key.as_deref().is_some_and(|key| {
                        key.starts_with("download-track-")
                            && !key.starts_with("download-track-status-")
                    })
            })
            .count();
        assert!(collection_rows > 0 && collection_rows < 80);
        assert!(track_rows > 0 && track_rows < 80);
        assert!(rt.find("download-group-79").is_none());
        assert!(rt.find("download-track-dl-0-79").is_none());

        // Focus a collection row, then refresh statuses with a same-length replacement.
        rt.update(|_, tx| tx.focus("download-select-0", true));
        rt.frame(0.02);
        assert!(
            rt.elements()
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("download-select-0") && e.focused)
        );
        assert_eq!(
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("download-collection-status-0"))
                .and_then(|e| e.label.clone())
                .as_deref(),
            Some("Available offline")
        );
        rt.update(|s, _| {
            s.downloads
                .statuses
                .insert("dl-0-0".into(), TrackOfflineStatus::NeedsOnlineKey);
            s.downloads.invalidate_collection_status_cache();
        });
        rt.frame(0.05);
        assert_eq!(rt.state.downloads.selected.as_ref(), Some(&pin0));
        assert!(rt.find("downloaded-page").is_some());
        assert!(rt.find("downloads-virtual-list").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("download-select-0") && e.focused),
            "focused collection row keeps focus across status-cache invalidation"
        );
        assert_eq!(
            rt.elements()
                .iter()
                .find(|e| e.key.as_deref() == Some("download-collection-status-0"))
                .and_then(|e| e.label.clone())
                .as_deref(),
            Some("79/80 available offline")
        );

        // Scrolling through the expanded virtualized tracks stays anchored after another refresh.
        rt.wheel_event(
            rune::WheelEvent::new(0.0, -500.0)
                .at(600.0, 400.0)
                .precise(true),
        );
        rt.frame(0.02);
        let y_before = rt.scroll_offset_f64("scroll").expect("scroll").1;
        assert!(
            y_before > 100.0,
            "expected scrollable expanded track rows: {y_before}"
        );
        rt.update(|s, _| {
            s.downloads
                .statuses
                .insert("dl-0-40".into(), TrackOfflineStatus::NeedsOnlineKey);
            s.downloads.invalidate_collection_status_cache();
        });
        rt.frame(0.05);
        let y_after = rt.scroll_offset_f64("scroll").expect("scroll").1;
        assert!(
            (y_after - y_before).abs() < 2.0,
            "scroll position must stay anchored across refresh: before={y_before} after={y_after}"
        );
        assert_eq!(rt.state.downloads.selected.as_ref(), Some(&pin0));
        assert!(rt.find("downloaded-page").is_some());
        let track_rows_after = rt
            .elements()
            .iter()
            .filter(|e| {
                !e.exiting
                    && e.key.as_deref().is_some_and(|key| {
                        key.starts_with("download-track-")
                            && !key.starts_with("download-track-status-")
                    })
            })
            .count();
        assert!(track_rows_after > 0 && track_rows_after < 80);
    }
}
