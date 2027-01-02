//! Library destinations: Artists (two panes), Albums, Songs, Made for You.
//! Sort and filter run on the loaded lists. Apple's library calls have no sort parameter.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use lyra_core::{PlaylistFolder, Track};
use rune::{
    Align, Color, Cursor, El, GrowthSpec, Side, TextEdit, Transition, VirtualFill, col, el, row,
    text,
};

use crate::app::{LibTab, Load, Lyra, Page};
use crate::icons;
use crate::queue::Start;
use crate::sort::{self, AlbumSort, ArtistSort, PlaylistsSort, PlaylistsViewMode, SongSort};
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt, ItemRef, button_box, ic};
use crate::ui::menu::{self, MenuTarget};
use crate::ui::pages;

pub(super) fn page(s: &Lyra, tab: LibTab, w: f32, t: Theme) -> El {
    match tab {
        LibTab::Artists => artists(s, w, t),
        LibTab::MadeForYou => made_for_you(s, w, t),
        LibTab::Albums => albums(s, w, t),
        LibTab::Songs => songs(s, w, t),
        LibTab::Downloaded => super::downloads::page(s, w, t),
        LibTab::Recent => collection(
            s,
            tr!("label.recently_added_title"),
            |n| tr_count!("count.items", n),
            &s.recent,
            "lib-recent",
            w,
            t,
            |s, i| s.recent.ready()?.get(i).map(ItemRef::from),
        ),
        LibTab::Playlists => playlists(s, w, t),
    }
}

struct Choice {
    key: &'static str,
    label: &'static str,
    active: bool,
    pick: fn(&mut Lyra),
}

const fn choice(
    key: &'static str,
    label: &'static str,
    active: bool,
    pick: fn(&mut Lyra),
) -> Choice {
    Choice {
        key,
        label,
        active,
        pick,
    }
}

#[allow(clippy::too_many_arguments)]
fn filtered_page<T>(
    tab: LibTab,
    title: &str,
    count_label: fn(usize) -> String,
    load: &Load<Vec<T>>,
    indices: Option<Arc<[usize]>>,
    filter: El,
    sort_label: &str,
    sort_desc: bool,
    keys: (&str, &str),
    empty: impl FnOnce() -> El,
    ready: impl FnOnce(&[T], Arc<[usize]>) -> El,
    t: Theme,
) -> El {
    let subtitle = indices.as_ref().map(|shown| count_label(shown.len()));
    let body = match (load, indices) {
        (Load::Failed(err), _) => pages::failed(keys.0, err, t),
        (Load::Ready(all), _) if all.is_empty() => empty(),
        (_, Some(shown)) if shown.is_empty() => empty_filter(t),
        (Load::Ready(all), Some(shown)) => ready(all, shown),
        _ => pages::loading(keys.1, t),
    };
    let tools = row()
        .key(format!("lib-tools-{tab:?}"))
        .w_full()
        .flex_wrap()
        .gap(kit::TOOLBAR_GAP)
        .items_start()
        .child(filter)
        .child(sort_menu(tab, sort_label, sort_desc, t));
    shell(title, subtitle.as_deref(), Some(tools), body, t)
}

fn albums(s: &Lyra, w: f32, t: Theme) -> El {
    let c = s.library_sort.albums;
    let indices = s.lib_albums.ready().map(|all| {
        s.lib_view_cache.borrow_mut().albums(
            all,
            c,
            s.library_sort.albums_desc,
            &s.album_filter.text,
        )
    });
    let filter = filter_field(
        "filter-albums",
        &s.album_filter,
        |s| &mut s.album_filter,
        |s| s.album_filter = TextEdit::new(""),
        t,
    );
    filtered_page(
        LibTab::Albums,
        tr!("label.albums"),
        |n| tr_count!("count.albums", n),
        &s.lib_albums,
        indices,
        filter,
        c.label(),
        s.library_sort.albums_desc,
        ("lib-failed", "lib-loading"),
        || empty_library(&icons::ALBUM, t),
        |all, shown| {
            let count = shown.len();
            let ver = (
                c as u8,
                s.library_sort.albums_desc,
                s.album_filter.text.as_str(),
                s.lib_view_cache.borrow().generation(),
                all.as_ptr() as usize,
                all.len(),
                all.first().map(|a| a.id.as_str()),
                all.last().map(|a| a.id.as_str()),
                shown.as_ptr() as usize,
                count,
            );
            pages::virtual_card_grid(
                "lib-albums",
                count,
                w,
                s.library_sort.grid_zoom,
                ver,
                t,
                move |s, i| {
                    s.lib_albums
                        .ready()?
                        .get(*shown.get(i)?)
                        .map(ItemRef::Album)
                },
            )
        },
        t,
    )
}

fn songs(s: &Lyra, w: f32, t: Theme) -> El {
    let indices = s.lib_songs.ready().map(|all| s.shown_library_songs(all));
    let filter = filter_field(
        "filter-songs",
        &s.song_filter,
        |s| &mut s.song_filter,
        |s| s.song_filter = TextEdit::new(""),
        t,
    );
    let subtitle = indices
        .as_ref()
        .map(|shown| tr_count!("count.songs", shown.len()));
    let body = match (&s.lib_songs, indices) {
        (Load::Failed(err), _) => pages::failed("songs-failed", err, t),
        (Load::Ready(all), _) if all.is_empty() => kit::empty_state(
            "no-songs",
            &icons::NOTE,
            tr!("library.songs_empty"),
            tr!("library.songs_empty_note"),
            t,
        ),
        (_, Some(shown)) if shown.is_empty() => empty_filter(t),
        (Load::Ready(all), Some(shown)) => song_table(s, all, shown, w, t),
        _ => pages::loading("songs-loading", t),
    };
    let find_dups = kit::toolbar_btn(
        "btn-find-library-duplicates",
        Some(&kit::DUPLICATES_ICON),
        tr!("action.find_duplicates"),
        t,
    )
    .on_press(|s: &mut Lyra| s.open_library_duplicates());
    let tools = row()
        .key("lib-tools-Songs")
        .w_full()
        .flex_wrap()
        .gap(kit::TOOLBAR_GAP)
        .items_start()
        .child(filter)
        .child(sort_menu(
            LibTab::Songs,
            s.library_sort.songs.label(),
            s.library_sort.songs_desc,
            t,
        ))
        .child(find_dups);
    shell(
        tr!("label.songs"),
        subtitle.as_deref(),
        Some(tools),
        body,
        t,
    )
}

fn song_table(s: &Lyra, all: &[Track], indices: Arc<[usize]>, w: f32, t: Theme) -> El {
    let album_w = pages::album_col_width(w);
    let count = indices.len();
    let ver = (
        s.library_sort.songs as u8,
        s.library_sort.songs_desc,
        s.song_filter.text.as_str(),
        s.lib_view_cache.borrow().generation(),
        album_w.map(f32::to_bits),
        all.as_ptr() as usize,
        all.len(),
        all.first().map(|t| t.id.as_str()),
        all.last().map(|t| t.id.as_str()),
        indices.as_ptr() as usize,
        count,
    );
    let key_order = Arc::clone(&indices);
    let rows = col()
        .key("lib-songs-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            count,
            48.0,
            move |s: &Lyra, i, emit| {
                let tr = s
                    .lib_songs
                    .ready()
                    .and_then(|all| all.get(*key_order.get(i)?));
                match tr {
                    Some(tr) => kit::emit_indexed_key("row-", &tr.id, i, emit),
                    None => kit::emit_indexed_key("row-missing-", "", i, emit),
                }
            },
            move |s: &Lyra, i| {
                let Some(tr) = s
                    .lib_songs
                    .ready()
                    .and_then(|all| all.get(*indices.get(i)?))
                else {
                    return el();
                };
                let order = Arc::clone(&indices);
                pages::song_row(
                    s,
                    tr,
                    i,
                    true,
                    album_w,
                    true,
                    None,
                    t,
                    move |s: &mut Lyra| {
                        if let Some(lib) = s.lib_songs.ready() {
                            let queue: Vec<Track> =
                                order.iter().filter_map(|&k| lib.get(k).cloned()).collect();
                            s.play_tracks(queue, Start::Track(i));
                        }
                    },
                )
            },
        )
        .virtual_rows_version((crate::i18n::revision(), ver))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy);
    col()
        .key("lib-songs")
        .w_full()
        .gap(0.0)
        .child(songs_head(s, album_w, t))
        .child(rows)
}

fn songs_head(s: &Lyra, album_w: Option<f32>, t: Theme) -> El {
    let (sort, desc) = (s.library_sort.songs, s.library_sort.songs_desc);
    let col_hdr = |key: &'static str, lbl: &'static str, target: SongSort| {
        let on = sort == target;
        let color = if on { t.accent_text } else { t.text3 };
        row()
            .key(key)
            .h(30.0)
            .gap(4.0)
            .center_y()
            .role("button")
            .label(tr!("sort.by", column = lbl))
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover_group()
            .on_press(move |s: &mut Lyra| s.set_song_sort(target))
            .child(
                kit::label(
                    lbl,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    color,
                )
                .group_color(if on { t.accent_text } else { t.text }),
            )
            .child_opt(on.then(|| {
                kit::label(
                    if desc { "↓" } else { "↑" },
                    theme::SMALL_STRONG,
                    t.accent_text,
                )
            }))
    };
    // Song title and artist are stacked inside the same flex column, so group their sort
    // triggers tightly at the left edge instead of stranding an orphaned Artist header.
    let title_cell = row()
        .key("tl-title")
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .child(col_hdr(
            "sort-col-title",
            tr!("label.song"),
            SongSort::Title,
        ))
        .child(kit::label("/", theme::SMALL, t.text3.alpha(0.5)).a11y_hidden())
        .child(col_hdr(
            "sort-col-artist",
            tr!("label.artist"),
            SongSort::Artist,
        ));
    // Trailing alignment: `spacer(52) + gap(12) + time(56) = 120`, matching `song_row`'s
    // `row_mark(26) + gap(12) + more(26) + gap(12) + time(44) = 120` to the pixel while
    // leaving room for `"Time ↑"` inside the right-aligned Time header.
    row()
        .key("tl-head")
        .w_full()
        .h(30.0)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .motion(rune::Spring::NONE)
        .border_sides([0.0, 0.0, t.hair, 0.0], t.sep)
        .child(
            el().w(28.0)
                .center()
                .child(kit::label("#", theme::SMALL, t.text3)),
        )
        .child(title_cell)
        .child_opt(
            album_w.map(|aw| col_hdr("sort-col-album", tr!("label.album"), SongSort::Album).w(aw)),
        )
        .child(el().w(52.0))
        .child(
            col_hdr("sort-col-time", tr!("label.time"), SongSort::Duration)
                .w(56.0)
                .justify_end(),
        )
}

fn artists(s: &Lyra, w: f32, t: Theme) -> El {
    let indices = s.lib_artists.ready().map(|all| {
        s.lib_view_cache.borrow_mut().artists(
            all,
            s.library_sort.artists,
            s.library_sort.artists_desc,
            &s.artist_filter.text,
        )
    });
    let filter = filter_field(
        "filter-artists",
        &s.artist_filter,
        |s| &mut s.artist_filter,
        |s| s.artist_filter = TextEdit::new(""),
        t,
    );
    filtered_page(
        LibTab::Artists,
        tr!("label.artists"),
        |n| tr_count!("count.artists", n),
        &s.lib_artists,
        indices,
        filter,
        s.library_sort.artists.label(),
        s.library_sort.artists_desc,
        ("artists-failed", "artists-loading"),
        || {
            kit::empty_state(
                "no-artists",
                &icons::ARTIST,
                tr!("library.artists_empty"),
                tr!("library.artists_empty_note"),
                t,
            )
        },
        |all, shown| artist_panes(s, all, &shown, w, t),
        t,
    )
}

const ARTIST_LETTER_H: f32 = 28.0;
const ARTIST_ROW_H: f32 = 36.0;

#[derive(Clone, Copy)]
enum ArtistEntry {
    Letter(&'static str),
    /// Index into the library's artists.
    Artist(usize),
}

struct CachedArtistEntries {
    indices: Weak<[usize]>,
    selection: Option<(String, Option<usize>)>,
    generation: u64,
    entries: Arc<[ArtistEntry]>,
}

thread_local! {
    static ARTIST_ENTRIES_CACHE: RefCell<Option<CachedArtistEntries>> = const { RefCell::new(None) };
}

fn build_artist_entries(all: &[lyra_core::Artist], shown: &[usize]) -> Arc<[ArtistEntry]> {
    let mut entries = Vec::with_capacity(shown.len() + 27);
    let mut letter = "";
    for &idx in shown {
        let next = sort::section_letter_str(&all[idx].name);
        if next != letter {
            letter = next;
            entries.push(ArtistEntry::Letter(next));
        }
        entries.push(ArtistEntry::Artist(idx));
    }
    entries.into()
}

/// Computes the artist section list once per cached `lib_view_cache` view, reusing it in O(1)
/// across subsequent frames.
fn cached_artist_entries(
    all: &[lyra_core::Artist],
    shown: &Arc<[usize]>,
    generation: u64,
) -> Arc<[ArtistEntry]> {
    ARTIST_ENTRIES_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(cached) = slot.as_ref()
            && cached
                .indices
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, shown))
            && cached.generation == generation
        {
            return Arc::clone(&cached.entries);
        }
        let entries = build_artist_entries(all, shown);
        *slot = Some(CachedArtistEntries {
            indices: Arc::downgrade(shown),
            selection: None,
            generation,
            entries: Arc::clone(&entries),
        });
        entries
    })
}

/// Cache just the selected row. Building an ID map would allocate a string per artist.
fn cached_artist_selection(
    all: &[lyra_core::Artist],
    shown: &Arc<[usize]>,
    generation: u64,
    selected: &str,
) -> Option<usize> {
    let entries = cached_artist_entries(all, shown, generation);
    ARTIST_ENTRIES_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let cached = slot.as_mut()?;
        if let Some((id, position)) = &cached.selection
            && id == selected
        {
            return *position;
        }
        let position = entries.iter().position(
            |entry| matches!(*entry, ArtistEntry::Artist(idx) if all[idx].id == selected),
        );
        cached.selection = Some((selected.to_owned(), position));
        position
    })
}

/// The artists under their first letters. Only the rows on screen are built.
fn artist_rows(
    s: &Lyra,
    all: &[lyra_core::Artist],
    shown: &Arc<[usize]>,
    selected: Option<&str>,
    t: Theme,
) -> El {
    let generation = s.lib_view_cache.borrow().generation();
    let entries = cached_artist_entries(all, shown, generation);
    let selected_entry =
        selected.and_then(|sel| cached_artist_selection(all, shown, generation, sel));
    let ver = (
        generation,
        shown.as_ptr() as usize,
        shown.len(),
        shown.first().map(|&i| all[i].id.as_str()),
        shown.last().map(|&i| all[i].id.as_str()),
        s.artist_filter.text.as_str(),
        s.library_sort.artists_desc,
    );
    let (keys, heights) = (Arc::clone(&entries), Arc::clone(&entries));
    col()
        .key("artist-list-rows")
        .w_full()
        .gap(1.0)
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            entries.len(),
            ARTIST_ROW_H,
            move |s: &Lyra, i, emit| match keys.get(i) {
                Some(ArtistEntry::Letter(letter)) => {
                    kit::emit_indexed_key("letter-", letter, i, emit);
                }
                Some(&ArtistEntry::Artist(idx)) => {
                    let id = library_artist(s, idx).map_or("", |a| a.id.as_str());
                    kit::emit_indexed_key("lib-artist-", id, i, emit);
                }
                None => {}
            },
            move |s: &Lyra, i| match entries.get(i) {
                Some(ArtistEntry::Letter(letter)) => row()
                    .key(format!("letter-{letter}-{i}"))
                    .w_full()
                    .h(ARTIST_LETTER_H)
                    .pb(2.0)
                    .px(8.0)
                    .items_end()
                    .child(kit::label(*letter, theme::SIDEBAR_SECTION, t.text3)),
                Some(&ArtistEntry::Artist(idx)) => match library_artist(s, idx) {
                    Some(a) => artist_row(s, a, i, selected_entry == Some(i), t),
                    None => el(),
                },
                None => el(),
            },
        )
        .virtual_row_heights(move |_: &Lyra, i| match heights.get(i) {
            Some(ArtistEntry::Letter(_)) => ARTIST_LETTER_H,
            _ => ARTIST_ROW_H,
        })
        .virtual_row_heights_version(ver)
        .virtual_rows_version((crate::i18n::revision(), ver))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy)
}

fn library_artist(s: &Lyra, idx: usize) -> Option<&lyra_core::Artist> {
    s.lib_artists.ready()?.get(idx)
}

fn artist_row(s: &Lyra, a: &lyra_core::Artist, i: usize, on: bool, t: Theme) -> El {
    let id = a.id.clone();
    row()
        .key(format!("lib-artist-{}-{i}", a.id))
        .w_full()
        .h(ARTIST_ROW_H)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .role("button")
        .label(a.name.as_str())
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(if on { Color::TRANSPARENT } else { t.hover })
        .on_press(move |s: &mut Lyra| s.open_library_artist(&id))
        .child_opt(on.then(|| kit::sliding_pill("lib-artist-sel", 8.0).fill(t.glass.sel)))
        .child(kit::artwork(s, a.artwork.as_ref(), 28.0, 28.0, 14.0, t))
        .child(
            text(a.name.as_str())
                .font(if on { theme::BODY_STRONG } else { theme::BODY })
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
}

fn artist_panes(s: &Lyra, all: &[lyra_core::Artist], shown: &Arc<[usize]>, w: f32, t: Theme) -> El {
    let stacked = w < 720.0;
    let list_w = if stacked { w } else { 248.0_f32.min(w * 0.36) };
    let detail_w = if stacked {
        w
    } else {
        (w - list_w - 21.0).max(180.0)
    };
    let generation = s.lib_view_cache.borrow().generation();
    let selected = s
        .library_artist_id
        .as_deref()
        .filter(|id| cached_artist_selection(all, shown, generation, id).is_some());
    if stacked {
        let (fade_in, fade_out) = theme::page_fade();
        let reduced = t.reduced_motion || s.reduce_motion;
        let show_detail = s.lib_artist_detail_open && selected.is_some();
        let (enter, exit) = if reduced {
            (Transition::opacity(), Transition::opacity())
        } else if show_detail {
            (
                Transition::offset(16.0, 0.0).combined(Transition::opacity()),
                Transition::offset(-12.0, 0.0).combined(Transition::opacity()),
            )
        } else {
            (
                Transition::offset(-16.0, 0.0).combined(Transition::opacity()),
                Transition::offset(12.0, 0.0).combined(Transition::opacity()),
            )
        };
        let pane = if let Some(id) = selected.filter(|_| s.lib_artist_detail_open) {
            let back = row()
                .key("lib-artist-back")
                .h(30.0)
                .px(8.0)
                .gap(5.0)
                .center_y()
                .radius(7.0)
                .role("button")
                .label(tr!("library.all_artists"))
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover(t.hover)
                .press(t.press)
                .motion(theme::SNAP)
                .on_press(|s: &mut Lyra| s.lib_artist_detail_open = false)
                .child(ic(&icons::BACK, 13.0, t.accent_text))
                .child(kit::label(
                    tr!("library.all_artists"),
                    theme::BODY_STRONG,
                    t.accent_text,
                ));
            col()
                .key("artist-narrow-detail")
                .w_full()
                .gap(12.0)
                .items_start()
                .child(back)
                .child(artist_detail(s, id, detail_w, t))
        } else {
            col()
                .key("artist-list")
                .w_full()
                .child(artist_rows(s, all, shown, selected, t))
        };
        el().key("artist-panes")
            .w_full()
            .child_exit(exit)
            .child_exit_motion(theme::GLIDE_EXIT)
            .child_exit_opacity_motion(fade_out)
            .child(
                pane.motion(theme::GLIDE)
                    .transition(enter)
                    .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
                    .transition_opacity_motion(fade_in, fade_out),
            )
    } else {
        let list = col()
            .key("artist-list")
            .w(list_w)
            .shrink()
            .pr(12.0)
            .child(artist_rows(s, all, shown, selected, t));
        // A filter that hides the open artist leaves it open: no other one is loaded.
        let detail = match s.library_artist_id.as_deref() {
            _ if shown.is_empty() => empty_filter(t),
            Some(id) => artist_detail(s, id, detail_w, t),
            None => pages::loading("artist-lib-loading", t),
        };
        let detail_pane = el()
            .key("artist-detail-pane")
            .grow(1.0)
            .min_w(0.0)
            .pl(20.0)
            .border_sides([0.0, 0.0, 0.0, 1.0], t.sep_subtle)
            .child(detail);
        row()
            .key("artist-panes")
            .w_full()
            .gap(0.0)
            .child(list)
            .child(detail_pane)
    }
}

fn artist_detail(s: &Lyra, id: &str, w: f32, t: Theme) -> El {
    let artist = match s.lib_artist_detail.get(id) {
        Some(Load::Ready(artist)) => artist,
        Some(Load::Failed(err)) => return pages::failed("artist-lib-failed", err, t),
        _ => return pages::loading("artist-lib-loading", t),
    };
    let has_songs = !artist.top_songs.is_empty();
    let can_open_artist_page = s.can_open_library_artist_page(id, artist);
    let actions = (has_songs || can_open_artist_page).then(|| {
        let mut r = row()
            .key("lib-artist-actions")
            .w_full()
            .flex_wrap()
            .gap(10.0)
            .center_y();
        if has_songs {
            let play_id: Arc<str> = Arc::from(id);
            let shuffle_id = Arc::clone(&play_id);
            r = r
                .child(
                    kit::accent_btn("lib-artist-play", Some(&icons::PLAY), tr!("action.play"), t)
                        .on_press(move |s: &mut Lyra| {
                            s.play_artist_top_songs(&play_id, true, Start::Play)
                        }),
                )
                .child(
                    kit::accent_btn(
                        "lib-artist-shuffle",
                        Some(&icons::SHUFFLE),
                        tr!("action.shuffle"),
                        t,
                    )
                    .on_press(move |s: &mut Lyra| {
                        s.play_artist_top_songs(&shuffle_id, true, Start::Shuffle)
                    }),
                );
        }
        if s.artist_favorite_available(id) {
            let favorite = s.artist_favorite_state(id) == lyra_core::FavoriteState::Favorite;
            let pending = s.is_artist_favorite_pending(id);
            let page_id = id.to_string();
            r = r.child(
                kit::icon_btn(
                    "lib-artist-favorite",
                    if favorite {
                        &icons::STAR
                    } else {
                        &icons::STAR_OUTLINE
                    },
                    17.0,
                    if favorite { t.accent } else { t.text2 },
                    if favorite {
                        tr!("action.unfavourite_artist")
                    } else {
                        tr!("action.favourite_artist")
                    },
                    t,
                )
                .size(34.0, 34.0)
                .radius(17.0)
                .hover(t.hover)
                .press(t.press)
                .checked(favorite)
                .opacity(if pending { 0.6 } else { 1.0 })
                .on_press(move |s: &mut Lyra| s.toggle_artist_favorite(&page_id)),
            );
        }
        if can_open_artist_page {
            let lib_id = id.to_string();
            let artist_name = artist.name.clone();
            r = r.child(
                row()
                    .key("lib-artist-view-page")
                    .h(34.0)
                    .px(10.0)
                    .gap(4.0)
                    .center_y()
                    .radius(7.0)
                    .role("link")
                    .label(tr!("library.view_artist"))
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover(t.hover)
                    .press(t.press)
                    .motion(theme::SNAP)
                    .on_press(move |s: &mut Lyra| {
                        s.open_library_artist_page(&lib_id, &artist_name);
                    })
                    .child(kit::label(
                        tr!("library.view_artist"),
                        theme::BODY_STRONG,
                        t.accent_text,
                    ))
                    .child(ic(&icons::CHEVRON_RIGHT, 13.0, t.accent_text)),
            );
        }
        r
    });
    let header = col()
        .w_full()
        .gap(4.0)
        .child(kit::label_trunc(
            artist.name.as_str(),
            theme::PAGE_TITLE,
            t.text,
        ))
        .child(kit::label(
            artist.genre.as_deref().unwrap_or(tr!("label.artist")),
            theme::BODY,
            t.text2,
        ));
    let mut column = col()
        .key("artist-detail")
        .w_full()
        .gap(16.0)
        .child(header)
        .child_opt(actions);
    if (1..=32).contains(&artist.albums.len()) {
        let albums_key = format!("artist-detail-albums-{id}");
        column = column
            .child(kit::section_title(tr!("label.albums"), t))
            .child(pages::grid_iter(
                s,
                &albums_key,
                artist.albums.iter().map(ItemRef::Album),
                w,
                t,
            ));
    } else if !artist.albums.is_empty() {
        let album_artist_id: Arc<str> = Arc::from(id);
        let count = artist.albums.len();
        let zoom = if matches!(s.page, Page::Library(_)) {
            s.library_sort.grid_zoom
        } else {
            0
        };
        let ver = (
            id,
            count,
            artist.albums.first().map(|a| a.id.as_str()),
            artist.albums.last().map(|a| a.id.as_str()),
            s.lib_view_cache.borrow().generation(),
        );
        column = column
            .child(kit::section_title(tr!("label.albums"), t))
            .child(pages::virtual_card_grid(
                "lib-artist-albums",
                count,
                w,
                zoom,
                ver,
                t,
                move |s, i| {
                    s.lib_artist_detail
                        .get(&*album_artist_id)?
                        .ready()?
                        .albums
                        .get(i)
                        .map(ItemRef::Album)
                },
            ));
    }
    if !artist.top_songs.is_empty() {
        let limit = artist.top_songs.len().min(60);
        let artist_id: Arc<str> = Arc::from(id);
        let mut songs = col().key("lib-artist-songs").w_full().gap(0.0);
        let album_w = pages::album_col_width(w);
        for (i, track) in artist.top_songs.iter().take(limit).enumerate() {
            let aid = Arc::clone(&artist_id);
            songs = songs.child(pages::song_row(
                s,
                track,
                i,
                true,
                album_w,
                true,
                None,
                t,
                move |s| {
                    s.play_artist_top_songs(&aid, true, Start::Track(i));
                },
            ));
        }
        column = column
            .child(kit::section_title(tr!("label.songs"), t))
            .child(songs)
            .child_opt(
                (artist.top_songs.len() > limit)
                    .then(|| kit::label(tr!("library.open_album_hint"), theme::SMALL, t.text3)),
            );
    }
    column
}

fn made_for_you(s: &Lyra, w: f32, t: Theme) -> El {
    let subtitle = s
        .made_for_you
        .ready()
        .map(|m| tr_count!("count.mixes", m.len()));
    let heavy = (!s.heavy_rotation.is_empty()).then(|| {
        pages::shelf(
            s,
            "lib-heavy-rotation",
            tr!("library.heavy_rotation"),
            &s.heavy_rotation,
            176.0,
            w,
            false,
            0,
            t,
        )
    });
    let body = match &s.made_for_you {
        Load::Ready(mixes) if mixes.is_empty() && heavy.is_none() => kit::empty_state(
            "no-mixes",
            &icons::MADE,
            tr!("library.made_empty"),
            tr!("library.made_empty_note"),
            t,
        ),
        Load::Ready(mixes) => col()
            .w_full()
            .gap(28.0)
            .child_opt((!mixes.is_empty()).then(|| {
                let count = mixes.len();
                if count <= 32 {
                    return pages::grid_iter(
                        s,
                        "lib-made",
                        mixes.iter().map(ItemRef::Playlist),
                        w,
                        t,
                    );
                }
                let zoom = if matches!(s.page, Page::Library(_)) {
                    s.library_sort.grid_zoom
                } else {
                    0
                };
                let ver = (
                    count,
                    mixes.first().map(|p| p.id.as_str()),
                    mixes.last().map(|p| p.id.as_str()),
                    s.lib_view_cache.borrow().generation(),
                );
                pages::virtual_card_grid("lib-made", count, w, zoom, ver, t, move |s, i| {
                    s.made_for_you.ready()?.get(i).map(ItemRef::Playlist)
                })
            }))
            .child_opt(heavy),
        Load::Failed(err) => pages::failed("made-failed", err, t),
        _ => pages::loading("made-loading", t),
    };
    shell(
        tr!("library.made_for_you"),
        subtitle.as_deref(),
        None,
        body,
        t,
    )
}

const PLAYLIST_ROW_H: f32 = 60.0;
const PLAYLIST_THUMB: f32 = 44.0;
const PLAYLISTS_ART_SCOPE: &str = "lib-playlists";

fn playlists(s: &Lyra, w: f32, t: Theme) -> El {
    let c = s.library_sort.playlists;
    let desc = s.library_sort.playlists_desc;
    let view_mode = s.library_sort.playlists_view;
    let indices = s.lib_playlists.ready().map(|all| {
        s.lib_view_cache
            .borrow_mut()
            .playlists(all, c, desc, &s.playlists_filter.text)
    });
    let subtitle = indices
        .as_ref()
        .map(|shown| tr_count!("count.playlists", shown.len()));
    let filter = filter_field(
        "filter-playlists",
        &s.playlists_filter,
        |s| &mut s.playlists_filter,
        |s| s.playlists_filter = TextEdit::new(""),
        t,
    );
    let tools = row()
        .key("lib-tools-Playlists")
        .w_full()
        .flex_wrap()
        .gap(kit::TOOLBAR_GAP)
        .items_start()
        .child(filter)
        .child(sort_menu(LibTab::Playlists, c.label(), desc, t))
        .child(playlists_view_toggle(view_mode, indices.clone(), w, t));

    let body = match (&s.lib_playlists, indices) {
        (Load::Failed(err), _) => pages::failed("lib-failed", err, t),
        (Load::Ready(all), _) if all.is_empty() => empty_library(&icons::PLAYLIST, t),
        (_, Some(shown)) if shown.is_empty() => empty_filter(t),
        (Load::Ready(all), Some(shown)) => match view_mode {
            PlaylistsViewMode::Grid => {
                let count = shown.len();
                let ver = (
                    c as u8,
                    desc,
                    s.playlists_filter.text.as_str(),
                    s.lib_view_cache.borrow().generation(),
                    all.as_ptr() as usize,
                    all.len(),
                    all.first().map(|p| p.id.as_str()),
                    all.last().map(|p| p.id.as_str()),
                    shown.as_ptr() as usize,
                    count,
                );
                pages::virtual_card_grid(
                    PLAYLISTS_ART_SCOPE,
                    count,
                    w,
                    s.library_sort.grid_zoom,
                    ver,
                    t,
                    move |s, i| {
                        s.lib_playlists
                            .ready()?
                            .get(*shown.get(i)?)
                            .map(ItemRef::Playlist)
                    },
                )
            }
            PlaylistsViewMode::List => playlists_list(s, all, shown, t),
        },
        _ => pages::loading("lib-loading", t),
    };
    let body = if s.playlists_filter.text.trim().is_empty() {
        match playlist_folder_browser(s, t) {
            Some(browser) => col()
                .w_full()
                .gap(18.0)
                .child(browser)
                .child(kit::divider(t))
                .child(body),
            None => body,
        }
    } else {
        body
    };
    shell(
        tr!("label.playlists"),
        subtitle.as_deref(),
        Some(tools),
        body.on_mount(|s: &mut Lyra, tx: &mut rune::Tx| {
            s.artwork_flights = None;
            tx.live_only();
        }),
        t,
    )
}

fn folder_display_name(folder: &PlaylistFolder) -> String {
    let name = folder.name.trim();
    if name.is_empty() {
        tr!("folder.untitled").to_string()
    } else {
        name.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderBrowserRow {
    Folder {
        folder_idx: usize,
        depth: usize,
        open: bool,
    },
    Playlist {
        folder_idx: usize,
        playlist_idx: usize,
        depth: usize,
    },
    Empty {
        folder_idx: usize,
        depth: usize,
    },
}

struct FolderBrowserModel {
    rows: Arc<[FolderBrowserRow]>,
    has_folders: bool,
    generation: u64,
}

pub(crate) struct FolderBrowserCache {
    order_revision: u64,
    count: Option<usize>,
    lib_gen: u64,
    folder_revision: u64,
    pin_revision: u64,
    pinned: Vec<String>,
    model: Arc<FolderBrowserModel>,
}

impl FolderBrowserCache {
    fn matches(&self, s: &Lyra, lib_gen: u64, folder_revision: u64, pin_revision: u64) -> bool {
        self.order_revision == s.playlist_order_cache.borrow().revision
            && self.count == s.lib_playlists.ready().map(Vec::len)
            && self.lib_gen == lib_gen
            && self.folder_revision == folder_revision
            && self.pin_revision == pin_revision
            && self.pinned.as_slice() == s.pinned_playlists.as_slice()
    }
}

fn collect_library_folders<'a>(
    folders: &'a [PlaylistFolder],
    by_parent: &HashMap<Option<&'a str>, Vec<usize>>,
    parent: Option<&'a str>,
    depth: usize,
    seen: &mut HashSet<&'a str>,
    out: &mut Vec<usize>,
) {
    if depth >= 64 {
        return;
    }
    let Some(children) = by_parent.get(&parent) else {
        return;
    };
    for &idx in children {
        let id = folders[idx].id.as_str();
        if !seen.insert(id) {
            continue;
        }
        out.push(idx);
        collect_library_folders(folders, by_parent, Some(id), depth + 1, seen, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn flatten_library_folder_rows<'a>(
    s: &Lyra,
    folders: &'a [PlaylistFolder],
    by_parent: &HashMap<Option<&'a str>, Vec<usize>>,
    by_id: &HashMap<&'a str, usize>,
    parent: Option<&'a str>,
    depth: usize,
    seen: &mut HashSet<&'a str>,
    out: &mut Vec<FolderBrowserRow>,
) {
    if depth >= 64 {
        return;
    }
    let Some(children) = by_parent.get(&parent) else {
        return;
    };
    for &folder_idx in children {
        let folder = &folders[folder_idx];
        let id = folder.id.as_str();
        if !seen.insert(id) {
            continue;
        }
        let open = s.is_playlist_folder_open(id);
        out.push(FolderBrowserRow::Folder {
            folder_idx,
            depth,
            open,
        });
        if !open {
            continue;
        }
        let before = out.len();
        flatten_library_folder_rows(s, folders, by_parent, by_id, Some(id), depth + 1, seen, out);
        for playlist_id in &folder.playlists {
            if let Some(&playlist_idx) = by_id.get(playlist_id.as_str()) {
                out.push(FolderBrowserRow::Playlist {
                    folder_idx,
                    playlist_idx,
                    depth: depth + 1,
                });
            }
        }
        if out.len() == before {
            out.push(FolderBrowserRow::Empty { folder_idx, depth });
        }
    }
}

fn library_folder_empty_row(folder: &PlaylistFolder, depth: usize, t: Theme) -> El {
    text(tr!("folder.empty"))
        .key(format!("lib-folder-empty-{}", folder.id))
        .pl(54.0 + depth as f32 * 20.0)
        .h(28.0)
        .font(theme::SMALL)
        .color(t.text3)
}

fn build_folder_browser_model(s: &Lyra, generation: u64) -> FolderBrowserModel {
    let mut rows: Vec<FolderBrowserRow> = Vec::new();
    let mut has_folders = false;
    if let Some(folders) = s.playlist_folders.ready() {
        let playlists = s.lib_playlists.ready().map_or(&[][..], Vec::as_slice);
        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(playlists.len());
        for (i, playlist) in playlists.iter().enumerate() {
            by_id.insert(playlist.id.as_str(), i);
        }
        let mut by_parent: HashMap<Option<&str>, Vec<usize>> = HashMap::new();
        for (i, folder) in folders.iter().enumerate() {
            if folder.id.trim().is_empty() {
                continue;
            }
            by_parent
                .entry(folder.parent.as_deref())
                .or_default()
                .push(i);
        }
        let mut reachable = Vec::new();
        let mut seen = HashSet::new();
        collect_library_folders(folders, &by_parent, None, 0, &mut seen, &mut reachable);
        has_folders = !reachable.is_empty();
        if has_folders {
            let mut visible_seen = HashSet::new();
            flatten_library_folder_rows(
                s,
                folders,
                &by_parent,
                &by_id,
                None,
                0,
                &mut visible_seen,
                &mut rows,
            );
        }
    }
    FolderBrowserModel {
        rows: rows.into(),
        has_folders,
        generation,
    }
}

fn folder_browser_model(s: &Lyra) -> Arc<FolderBrowserModel> {
    let lib_gen = s.lib_view_cache.borrow().generation();
    let folder_revision = s.playlist_folder_revision();
    let pin_revision = s.pin_revision;
    let mut slot = s.folder_browser_cache.borrow_mut();
    if let Some(cache) = slot.as_ref()
        && cache.matches(s, lib_gen, folder_revision, pin_revision)
    {
        return Arc::clone(&cache.model);
    }
    let generation = slot
        .as_ref()
        .map_or(0, |cache| cache.model.generation)
        .wrapping_add(1);
    let model = Arc::new(build_folder_browser_model(s, generation));
    *slot = Some(FolderBrowserCache {
        order_revision: s.playlist_order_cache.borrow().revision,
        count: s.lib_playlists.ready().map(Vec::len),
        lib_gen,
        folder_revision,
        pin_revision,
        pinned: s.pinned_playlists.clone(),
        model: Arc::clone(&model),
    });
    model
}

fn emit_folder_browser_key(
    s: &Lyra,
    row: FolderBrowserRow,
    index: usize,
    emit: &mut dyn FnMut(&str),
) {
    match row {
        FolderBrowserRow::Folder { folder_idx, .. } => {
            match s.playlist_folders.ready().and_then(|f| f.get(folder_idx)) {
                Some(folder) => super::emit_key(&["lib-folder-", folder.id.as_str()], emit),
                None => emit(&format!("lib-folder-missing-{index}")),
            }
        }
        FolderBrowserRow::Playlist {
            folder_idx,
            playlist_idx,
            ..
        } => {
            let folder = s.playlist_folders.ready().and_then(|f| f.get(folder_idx));
            let playlist = s
                .lib_playlists
                .ready()
                .and_then(|list| list.get(playlist_idx));
            match (folder, playlist) {
                (Some(folder), Some(playlist)) => super::emit_key(
                    &[
                        "lib-folder-",
                        folder.id.as_str(),
                        "-pl-",
                        playlist.id.as_str(),
                    ],
                    emit,
                ),
                _ => emit(&format!("lib-folder-missing-{index}")),
            }
        }
        FolderBrowserRow::Empty { folder_idx, .. } => {
            match s.playlist_folders.ready().and_then(|f| f.get(folder_idx)) {
                Some(folder) => super::emit_key(&["lib-folder-empty-", folder.id.as_str()], emit),
                None => emit(&format!("lib-folder-empty-missing-{index}")),
            }
        }
    }
}

fn build_folder_browser_row(s: &Lyra, row: FolderBrowserRow, t: Theme) -> El {
    match row {
        FolderBrowserRow::Folder {
            folder_idx,
            depth,
            open,
        } => match s.playlist_folders.ready().and_then(|f| f.get(folder_idx)) {
            Some(folder) => library_folder_row(folder, depth, open, t),
            None => el(),
        },
        FolderBrowserRow::Playlist {
            folder_idx,
            playlist_idx,
            depth,
        } => {
            let folder = s.playlist_folders.ready().and_then(|f| f.get(folder_idx));
            let playlist = s
                .lib_playlists
                .ready()
                .and_then(|list| list.get(playlist_idx));
            match (folder, playlist) {
                (Some(folder), Some(playlist)) => {
                    library_folder_playlist_row(s, folder.id.as_str(), playlist, depth, t)
                }
                _ => el(),
            }
        }
        FolderBrowserRow::Empty { folder_idx, depth } => {
            match s.playlist_folders.ready().and_then(|f| f.get(folder_idx)) {
                Some(folder) => library_folder_empty_row(folder, depth, t),
                None => el(),
            }
        }
    }
}

fn playlist_folder_browser(s: &Lyra, t: Theme) -> Option<El> {
    let model = folder_browser_model(s);
    if !model.has_folders {
        return None;
    }
    let count = model.rows.len();
    let generation = model.generation;
    let key_rows = Arc::clone(&model.rows);
    let build_rows = Arc::clone(&model.rows);
    let height_rows = Arc::clone(&model.rows);
    let rows = col()
        .key("playlist-folder-rows")
        .w_full()
        .gap(2.0)
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            count,
            36.0,
            move |s: &Lyra, i, emit| {
                if let Some(row) = key_rows.get(i) {
                    emit_folder_browser_key(s, *row, i, emit);
                } else {
                    emit(&format!("lib-folder-missing-{i}"));
                }
            },
            move |s: &Lyra, i| {
                let Some(row) = build_rows.get(i) else {
                    return el();
                };
                build_folder_browser_row(s, *row, t)
            },
        )
        .virtual_row_heights(move |_: &Lyra, i| match height_rows.get(i) {
            Some(FolderBrowserRow::Folder { .. }) => 36.0,
            Some(FolderBrowserRow::Playlist { .. }) => 42.0,
            Some(FolderBrowserRow::Empty { .. }) => 28.0,
            None => 36.0,
        })
        .virtual_row_heights_version((count, generation))
        .virtual_rows_version((crate::i18n::revision(), generation))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy);
    Some(
        col()
            .key("playlist-folders-browser")
            .w_full()
            .gap(2.0)
            .child(
                kit::label(tr!("folder.title"), theme::SMALL_STRONG, t.text2)
                    .key("playlist-folders-title")
                    .pb(4.0),
            )
            .child(rows),
    )
}

fn library_folder_row(folder: &PlaylistFolder, depth: usize, open: bool, t: Theme) -> El {
    let name = folder_display_name(folder);
    let label = if open {
        tr!("folder.collapse", folder = name.clone())
    } else {
        tr!("folder.expand", folder = name.clone())
    };
    let id = folder.id.clone();
    row()
        .key(format!("lib-folder-{}", folder.id))
        .w_full()
        .h(36.0)
        .pl(8.0 + depth as f32 * 20.0)
        .pr(8.0)
        .gap(7.0)
        .center_y()
        .radius(7.0)
        .role("button")
        .label(&label)
        .checked(open)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| s.toggle_playlist_folder(&id))
        .child(ic(
            if open {
                &icons::CHEVRON_DOWN
            } else {
                &icons::CHEVRON_RIGHT
            },
            12.0,
            t.text3,
        ))
        .child(ic(&icons::FOLDER, 15.0, t.accent_text))
        .child(
            text(name)
                .key("label")
                .font(theme::BODY_STRONG)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
}

fn library_folder_playlist_row(
    s: &Lyra,
    folder_id: &str,
    playlist: &lyra_core::Playlist,
    depth: usize,
    t: Theme,
) -> El {
    let id = playlist.id.clone();
    let pinned = s.is_playlist_pinned(&playlist.id);
    let mut row = row()
        .key(format!("lib-folder-{folder_id}-pl-{}", playlist.id))
        .w_full()
        .min_h(42.0)
        .pl(48.0 + depth as f32 * 20.0)
        .pr(8.0)
        .py(3.0)
        .gap(9.0)
        .center_y()
        .radius(7.0)
        .role("button")
        .label(&playlist.title)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .hover(t.hover)
        .press(t.press)
        .on_press(move |s: &mut Lyra| {
            s.playlist_menu = None;
            s.go(Page::Playlist(id.clone()));
        })
        .child(kit::artwork(
            s,
            playlist.artwork.as_ref(),
            28.0,
            28.0,
            5.0,
            t,
        ))
        .child(
            kit::label_trunc(playlist.title.as_str(), theme::BODY, t.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        );
    if pinned {
        row = row.child(
            kit::label(tr!("action.pin"), theme::TINY, t.accent_text)
                .role("status")
                .label(tr!("folder.pinned_playlist")),
        );
    }
    row
}

fn playlists_view_toggle(
    mode: PlaylistsViewMode,
    indices: Option<Arc<[usize]>>,
    w: f32,
    t: Theme,
) -> El {
    let seg_h = kit::TOOLBAR_H - kit::TOOLBAR_SEG_INSET * 2.0;
    let active_fill = if t.dark {
        Color::WHITE.alpha(0.12)
    } else {
        t.bg
    };
    let seg = |key: &'static str,
               icon: &'static rune::Icon,
               label: &'static str,
               target: PlaylistsViewMode| {
        let active = mode == target;
        let indices = indices.clone();
        row()
            .key(key)
            .paint_order(-i16::from(active))
            .w(32.0)
            .h(seg_h)
            .center()
            .radius(kit::TOOLBAR_SEG_R)
            .continuous_corners()
            .role("button")
            .label(label)
            .checked(active)
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(if active { Color::TRANSPARENT } else { t.hover })
            .press(t.press)
            .motion(theme::SNAP)
            .on_press(move |s: &mut Lyra, tx: &mut rune::Tx| {
                if active {
                    return;
                }
                let indices = indices.clone();
                let body = match mode {
                    PlaylistsViewMode::Grid => PLAYLISTS_ART_SCOPE,
                    PlaylistsViewMode::List => "lib-playlists-list",
                };
                tx.read_layout(body, move |s: &mut Lyra, rect, _| {
                    if let Some([_, top, _, _]) = rect {
                        playlist_view_flights(s, indices.as_deref().unwrap_or_default(), w, top);
                    }
                });
                s.set_playlists_view(target);
            })
            .child_opt(active.then(|| {
                kit::sliding_pill("playlists-view-pill", kit::TOOLBAR_SEG_R)
                    .fill(active_fill)
                    .shadow(0.5, 2.0, t.shadow_soft)
            }))
            .child(ic(icon, 13.5, if active { t.accent_text } else { t.text2 }))
    };
    row()
        .key("playlists-view-toggle")
        .h(kit::TOOLBAR_H)
        .padding(kit::TOOLBAR_SEG_INSET)
        .gap(2.0)
        .center_y()
        .radius(kit::TOOLBAR_R)
        .continuous_corners()
        .fill(t.surface_alt)
        .border(t.hair, t.sep)
        .child(seg(
            "playlists-view-grid",
            &icons::VIEW_GRID,
            tr!("library.grid_view"),
            PlaylistsViewMode::Grid,
        ))
        .child(seg(
            "playlists-view-list",
            &icons::VIEW_LIST,
            tr!("library.list_view"),
            PlaylistsViewMode::List,
        ))
}

// Both layouts start at the same toolbar. Virtual overscan mounts extra rows
// below it, so check each end of the flight against the unobstructed page.
fn playlist_view_flights(s: &mut Lyra, shown: &[usize], w: f32, top: f32) {
    let Some(all) = s.lib_playlists.ready() else {
        return;
    };
    let (cols, card, _) = pages::library_grid(w, s.library_sort.grid_zoom);
    let row_h = card + pages::GRID_CAPTION_H + pages::GRID_ROW_GAP;
    let bottom = s.live_scroll.get().viewport_h - super::player::bar_clear_bottom(s.playbar_style);
    let visible = shown.iter().enumerate().take_while(|(i, _)| {
        let grid = top + (i / cols) as f32 * row_h;
        let list = top + *i as f32 * PLAYLIST_ROW_H + (PLAYLIST_ROW_H - PLAYLIST_THUMB) / 2.0;
        grid >= super::TOP && grid + card <= bottom && list + PLAYLIST_THUMB <= bottom
    });
    let ids = visible
        .filter_map(|(_, &i)| all.get(i))
        .map(|p| kit::matched_id(PLAYLISTS_ART_SCOPE, &p.id));
    s.artwork_flights = Some(ids.collect());
}

struct CachedPlaylistFirst {
    indices: Weak<[usize]>,
    generation: u64,
    flags: Arc<[bool]>,
}

thread_local! {
    static PLAYLIST_FIRST_CACHE: RefCell<Option<CachedPlaylistFirst>> = const { RefCell::new(None) };
}

/// Per view version: marks the first occurrence of each non-blank playlist ID in `indices`.
fn cached_playlist_first(
    all: &[lyra_core::Playlist],
    indices: &Arc<[usize]>,
    generation: u64,
) -> Arc<[bool]> {
    PLAYLIST_FIRST_CACHE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(cached) = slot.as_ref()
            && cached.generation == generation
            && cached
                .indices
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, indices))
        {
            return Arc::clone(&cached.flags);
        }
        let mut seen = HashSet::with_capacity(indices.len());
        let flags: Vec<bool> = indices
            .iter()
            .map(|&idx| match all.get(idx) {
                Some(playlist) if !playlist.id.is_empty() => seen.insert(playlist.id.as_str()),
                _ => false,
            })
            .collect();
        let flags: Arc<[bool]> = flags.into();
        *slot = Some(CachedPlaylistFirst {
            indices: Arc::downgrade(indices),
            generation,
            flags: Arc::clone(&flags),
        });
        flags
    })
}

fn playlists_list(s: &Lyra, all: &[lyra_core::Playlist], indices: Arc<[usize]>, t: Theme) -> El {
    let count = indices.len();
    let generation = s.lib_view_cache.borrow().generation();
    let ver = (
        s.library_sort.playlists as u8,
        s.library_sort.playlists_desc,
        s.playlists_filter.text.as_str(),
        generation,
        all.as_ptr() as usize,
        all.len(),
        all.first().map(|p| p.id.as_str()),
        all.last().map(|p| p.id.as_str()),
        indices.as_ptr() as usize,
        count,
        s.playlists.len(),
    );
    let first_flags = cached_playlist_first(all, &indices, generation);
    let key_order = Arc::clone(&indices);
    col()
        .key("lib-playlists-list")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            count,
            PLAYLIST_ROW_H,
            move |s: &Lyra, i, emit| {
                let pl = s
                    .lib_playlists
                    .ready()
                    .and_then(|all| all.get(*key_order.get(i)?));
                match pl {
                    Some(pl) => kit::emit_indexed_key("playlists-list-row-", &pl.id, i, emit),
                    None => kit::emit_indexed_key("playlists-list-row-missing-", "", i, emit),
                }
            },
            move |s: &Lyra, i| {
                let Some(all) = s.lib_playlists.ready() else {
                    return el();
                };
                let Some(pl) = indices.get(i).and_then(|&idx| all.get(idx)) else {
                    return el();
                };
                let allow_match = first_flags.get(i).copied().unwrap_or(false);
                let mut row_el = playlist_list_row(s, pl, i, allow_match, t);
                if s.flight_stage_fallback_mount() {
                    let seq = s.page_seq();
                    row_el = row_el.on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
                        if let Some(target_y) = s.finish_flight_stage(seq) {
                            tx.animated();
                            tx.scroll_to_instant_f64(Lyra::scroll_anchor_key(seq), 0.0, target_y);
                        } else {
                            tx.live_only();
                        }
                    });
                }
                row_el
            },
        )
        .virtual_rows_version((crate::i18n::revision(), ver))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy)
}

fn playlist_list_row(
    s: &Lyra,
    p: &lyra_core::Playlist,
    i: usize,
    allow_match: bool,
    t: Theme,
) -> El {
    let mid = allow_match.then(|| kit::matched_id(PLAYLISTS_ART_SCOPE, &p.id));
    let subtitle = if !p.curator.trim().is_empty() {
        p.curator.as_str()
    } else if p.is_library {
        tr!("library.playlist")
    } else {
        tr!("label.playlist")
    };
    let track_count = if !p.tracks.is_empty() {
        Some(p.tracks.len())
    } else {
        s.playlists
            .get(&p.id)
            .and_then(Load::ready)
            .map(|loaded| loaded.tracks.len())
            .filter(|&n| n > 0)
    };
    let count_label = track_count.map(|n| tr_count!("count.songs", n));
    let more_key = format!("more-lib-pl-{}-{i}", p.id);
    let sec_anchor = more_key.clone();
    let sec_id = p.id.clone();
    let nav_id = p.id.clone();
    let nav_mid = mid.clone();

    let art = if let Some(mid) = mid {
        if s.is_return_match_staged(&mid) {
            let seq = s.page_seq();
            el().key("art-staged")
                .size(PLAYLIST_THUMB, PLAYLIST_THUMB)
                .radius(6.0)
                .on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    if let Some(target_y) = s.finish_flight_stage(seq) {
                        tx.animated();
                        tx.scroll_to_instant_f64(Lyra::scroll_anchor_key(seq), 0.0, target_y);
                    } else {
                        tx.live_only();
                    }
                })
        } else {
            kit::apply_flight_match(
                kit::playlist_artwork(s, p, PLAYLIST_THUMB, PLAYLIST_THUMB, 6.0, t).key("art"),
                s,
                mid,
            )
        }
    } else {
        kit::playlist_artwork(s, p, PLAYLIST_THUMB, PLAYLIST_THUMB, 6.0, t).key("art")
    };

    let mut r = row()
        .key(format!("playlists-list-row-{}-{i}", p.id))
        .w_full()
        .h(PLAYLIST_ROW_H)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .hover_group()
        .hover(t.hover)
        .press(t.press)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(p.title.as_str())
        .focusable(true)
        .on_press(move |s: &mut Lyra| match &nav_mid {
            Some(mid) => s.go_from(Page::Playlist(nav_id.clone()), mid.clone()),
            None => s.go(Page::Playlist(nav_id.clone())),
        })
        .on_secondary_press(move |s: &mut Lyra, _, tx: &mut rune::Tx| {
            menu::open(
                s,
                tx,
                MenuTarget::Playlist(sec_id.clone()),
                sec_anchor.clone(),
            );
        })
        .child(
            el().pin(Some(10.0), None, Some(10.0), Some(0.0))
                .h(t.hair)
                .fill(t.sep_subtle)
                .a11y_hidden(),
        )
        .child(art)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(kit::label_trunc(
                    p.title.as_str(),
                    theme::BODY_STRONG,
                    t.text,
                ))
                .child(kit::label_trunc(subtitle, theme::SMALL, t.text2)),
        )
        .child_opt(count_label.map(|lbl| kit::label(lbl, theme::SMALL, t.text3)))
        .child(
            menu::more_button(
                more_key,
                tr!("label.playlist_options"),
                28.0,
                MenuTarget::Playlist(p.id.clone()),
                t.text2,
                t,
            )
            .radius(6.0)
            .group_opacity(0.0, 1.0),
        )
        .child(ic(&icons::CHEVRON_RIGHT, 13.0, t.text3));
    if !i.is_multiple_of(2) {
        r = r.fill(t.row_alt);
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn collection<T>(
    s: &Lyra,
    title: &str,
    count_label: fn(usize) -> String,
    load: &Load<Vec<T>>,
    key: &'static str,
    w: f32,
    t: Theme,
    item_at: impl for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>> + Clone + 'static,
) -> El {
    let subtitle = load.ready().map(|v| count_label(v.len()));
    let body = match load {
        Load::Ready(list) if list.is_empty() => empty_library(&icons::ALBUM, t),
        Load::Ready(list) => {
            let count = list.len();
            let ver = (
                list.as_ptr() as usize,
                count,
                item_at(s, 0).map(ItemRef::id),
                item_at(s, count.saturating_sub(1)).map(ItemRef::id),
            );
            pages::virtual_card_grid(key, count, w, s.library_sort.grid_zoom, ver, t, item_at)
        }
        Load::Failed(err) => pages::failed("lib-failed", err, t),
        _ => pages::loading("lib-loading", t),
    };
    shell(title, subtitle.as_deref(), None, body, t)
}

fn shell(title: &str, subtitle: Option<&str>, tools: Option<El>, body: El, t: Theme) -> El {
    col()
        .key("library")
        .w_full()
        .gap(16.0)
        .child(pages::page_header(title, subtitle, t))
        .child_opt(tools)
        .child(body)
}

fn filter_field(
    key: &'static str,
    edit: &TextEdit,
    on_edit: impl Fn(&mut Lyra) -> &mut TextEdit + 'static,
    on_clear: impl Fn(&mut Lyra) + 'static,
    t: Theme,
) -> El {
    let input_key = format!("{key}-input");
    let clear_key = format!("{key}-clear");
    kit::toolbar_filter(
        key,
        &input_key,
        &clear_key,
        tr!("library.filter"),
        tr!("library.filter"),
        edit,
        on_edit,
        on_clear,
        t,
    )
    .w(220.0)
    .max_w(260.0)
}

fn sort_menu(tab: LibTab, label: &str, desc: bool, t: Theme) -> El {
    kit::toolbar_sort_btn(&format!("sort-btn-{tab:?}"), label, desc, t)
        .on_press(move |s: &mut Lyra| s.toggle_sort_menu(tab))
}

fn sort_choices(s: &Lyra, tab: LibTab) -> Vec<Choice> {
    match tab {
        LibTab::Albums => {
            let c = s.library_sort.albums;
            vec![
                choice(
                    "sort-album-title",
                    tr!("label.title"),
                    c == AlbumSort::Title,
                    |s| s.set_album_sort(AlbumSort::Title),
                ),
                choice(
                    "sort-album-artist",
                    tr!("label.artist"),
                    c == AlbumSort::Artist,
                    |s| s.set_album_sort(AlbumSort::Artist),
                ),
                choice(
                    "sort-album-added",
                    tr!("label.recently_added"),
                    c == AlbumSort::RecentlyAdded,
                    |s| s.set_album_sort(AlbumSort::RecentlyAdded),
                ),
                choice(
                    "sort-album-released",
                    tr!("label.release_date"),
                    c == AlbumSort::ReleaseDate,
                    |s| s.set_album_sort(AlbumSort::ReleaseDate),
                ),
            ]
        }
        LibTab::Songs => {
            let c = s.library_sort.songs;
            vec![
                choice(
                    "sort-song-title",
                    tr!("label.title"),
                    c == SongSort::Title,
                    |s| s.set_song_sort(SongSort::Title),
                ),
                choice(
                    "sort-song-artist",
                    tr!("label.artist"),
                    c == SongSort::Artist,
                    |s| s.set_song_sort(SongSort::Artist),
                ),
                choice(
                    "sort-song-album",
                    tr!("label.album"),
                    c == SongSort::Album,
                    |s| s.set_song_sort(SongSort::Album),
                ),
                choice(
                    "sort-song-duration",
                    tr!("label.duration"),
                    c == SongSort::Duration,
                    |s| s.set_song_sort(SongSort::Duration),
                ),
                choice(
                    "sort-song-added",
                    tr!("label.date_added"),
                    c == SongSort::DateAdded,
                    |s| s.set_song_sort(SongSort::DateAdded),
                ),
            ]
        }
        LibTab::Playlists => {
            let c = s.library_sort.playlists;
            vec![
                choice(
                    "sort-playlists-default",
                    tr!("label.default"),
                    c == PlaylistsSort::Default,
                    |s| s.set_playlists_sort(PlaylistsSort::Default),
                ),
                choice(
                    "sort-playlists-title",
                    tr!("label.title"),
                    c == PlaylistsSort::Title,
                    |s| s.set_playlists_sort(PlaylistsSort::Title),
                ),
                choice(
                    "sort-playlists-curator",
                    tr!("label.curator"),
                    c == PlaylistsSort::Curator,
                    |s| s.set_playlists_sort(PlaylistsSort::Curator),
                ),
            ]
        }
        LibTab::Artists => vec![choice("sort-artist-name", tr!("label.name"), true, |s| {
            s.set_artist_sort(ArtistSort::Name)
        })],
        _ => Vec::new(),
    }
}

/// Floating Sort By popover anchored below the active library tab's sort button.
pub fn sort_popover(s: &Lyra, t: Theme) -> Option<El> {
    let tab = s.sort_menu?;
    if s.page != Page::Library(tab) || s.fullscreen || s.mini.active {
        return None;
    }
    let choices = sort_choices(s, tab);
    if choices.is_empty() {
        return None;
    }
    let mut menu = col().min_w(188.0).padding(4.0);
    for c in choices {
        menu = menu.child(
            row()
                .key(c.key)
                .w_full()
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .role("menuitemradio")
                .label(c.label)
                .checked(c.active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover(t.glass.hover)
                .press(t.press)
                .on_press(c.pick)
                .child(
                    kit::label(
                        c.label,
                        if c.active {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        },
                        if c.active { t.accent_text } else { t.text },
                    )
                    .grow(1.0),
                )
                .child_opt(c.active.then(|| ic(&icons::CHECK, 12.0, t.accent_text))),
        );
    }
    Some(kit::anchored_popover(
        menu,
        &format!("sort-menu-{tab:?}"),
        Some(tr!("sort.options")),
        10.0,
        format!("sort-btn-{tab:?}"),
        Side::Bottom,
        Align::Start,
        6.0,
        Some((0.06, 0.95)),
        t,
        |s: &mut Lyra| s.sort_menu = None,
    ))
}

fn empty_library(icon: &'static rune::Icon, t: Theme) -> El {
    kit::empty_state(
        "lib-empty",
        icon,
        tr!("library.empty"),
        tr!("library.empty_note"),
        t,
    )
}

fn empty_filter(t: Theme) -> El {
    kit::empty_state(
        "lib-filter-empty",
        &icons::SEARCH,
        tr!("library.filter_empty"),
        tr!("library.filter_empty_note"),
        t,
    )
}

pub fn hero_library(in_library: bool, t: Theme, on_add: impl Fn(&mut Lyra) + 'static) -> El {
    if in_library {
        kit::secondary_btn(
            "hero-library",
            Some(&icons::CHECK),
            tr!("label.in_library"),
            t,
        )
        .role("status")
        .label(tr!("label.in_library"))
    } else {
        kit::secondary_btn("hero-add", Some(&icons::PLUS), tr!("action.add"), t)
            .label(tr!("action.add_to_library"))
            .on_press(on_add)
    }
}

pub fn row_mark(s: &Lyra, track: &Track, t: Theme) -> El {
    let id = track.id.trim();
    if id.is_empty() {
        return el().size(26.0, 26.0);
    }
    if s.track_in_library(track) {
        return el()
            .key(format!("in-lib-{id}"))
            .size(26.0, 26.0)
            .center()
            .role("status")
            .label(tr!("label.in_library"))
            .child(ic(&icons::CHECK, 13.0, t.text3));
    }
    let track = track.clone();
    button_box(
        &format!("add-lib-{id}"),
        26.0,
        26.0,
        5.0,
        tr!("action.add_to_library"),
    )
    .group_opacity(0.0, 1.0)
    .hover(t.hover)
    .press(t.press)
    .on_press(move |s: &mut Lyra| s.add_track_to_library(&track))
    .child(ic(&icons::PLUS, 14.0, t.text2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;
    use lyra_core::Album;
    use rune::{Env, Runtime};

    #[test]
    fn virtualized_library_songs_and_albums_mount_bounded_window() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.lib_songs = Load::Ready(
            (0..300)
                .map(|i| Track {
                    id: format!("s{i:03}"),
                    title: format!("Track {i:03}"),
                    artist: "Artist".into(),
                    album: "Album".into(),
                    duration_ms: 180_000,
                    ..Default::default()
                })
                .collect(),
        );
        app.lib_albums = Load::Ready(
            (0..120)
                .map(|i| Album {
                    id: format!("a{i:03}"),
                    title: format!("Album {i:03}"),
                    artist: "Artist".into(),
                    ..Default::default()
                })
                .collect(),
        );
        app.go(Page::Library(LibTab::Songs));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        let mounted_songs = rt
            .elements()
            .iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.starts_with("row-s")))
            .count();
        assert!(
            mounted_songs > 0 && mounted_songs < 80,
            "expected bounded song window, got {mounted_songs}"
        );
        rt.click("row-s000-0");
        assert_eq!(rt.state.now.as_ref().map(|t| t.id.as_str()), Some("s000"));

        rt.click("nav-albums");
        rt.frame(0.05);
        rt.frame(0.05);
        let mounted_albums = rt
            .elements()
            .iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("card-lib-albums-"))
            })
            .count();
        assert!(
            mounted_albums > 0 && mounted_albums < 60,
            "expected bounded album grid window, got {mounted_albums}"
        );
    }

    #[test]
    fn playlists_page_toggles_grid_and_list_views_filters_sorts_and_navigates() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.lib_playlists = Load::Ready(vec![
            lyra_core::Playlist {
                id: "pl-z".into(),
                title: "Zenith Mix".into(),
                curator: "Apple Music".into(),
                is_library: true,
                tracks: vec![Track {
                    id: "t1".into(),
                    title: "One".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            lyra_core::Playlist {
                id: "pl-a".into(),
                title: "After Hours".into(),
                curator: String::new(),
                is_library: true,
                ..Default::default()
            },
        ]);
        app.go(Page::Library(LibTab::Playlists));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);

        // Default is Grid view with cards mounted
        assert_eq!(
            rt.state.library_sort.playlists_view,
            PlaylistsViewMode::Grid
        );
        assert!(rt.find("playlists-view-grid").is_some());
        assert!(rt.find("playlists-view-list").is_some());
        assert!(
            rt.elements().iter().any(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("card-lib-playlists-pl-z"))
            }),
            "expected playlist card in grid view"
        );

        // Switch to List view
        rt.click("playlists-view-list");
        rt.frame(0.05);
        assert_eq!(
            rt.state.library_sort.playlists_view,
            PlaylistsViewMode::List
        );
        assert!(rt.find("playlists-list-row-pl-z-0").is_some());
        assert!(rt.find("playlists-list-row-pl-a-1").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Library Playlist")),
            "expected Library Playlist fallback subtitle for empty curator"
        );
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("1 song")),
            "expected track count label when known"
        );

        // Sort by Title puts After Hours first
        rt.click("sort-btn-Playlists");
        rt.frame(0.05);
        rt.click("sort-playlists-title");
        rt.frame(0.05);
        assert!(rt.find("playlists-list-row-pl-a-0").is_some());
        assert!(rt.find("playlists-list-row-pl-z-1").is_some());

        // Filter to Zenith shows only Zenith Mix
        rt.update(|s, _| s.playlists_filter = TextEdit::new("zenith"));
        rt.frame(0.05);
        assert!(rt.find("playlists-list-row-pl-z-0").is_some());
        assert!(rt.find("playlists-list-row-pl-a-0").is_none());
        assert!(rt.find("filter-playlists-clear").is_some());

        // Switch back to Grid view cleanly
        rt.click("playlists-view-grid");
        rt.frame(0.05);
        assert_eq!(
            rt.state.library_sort.playlists_view,
            PlaylistsViewMode::Grid
        );
        assert!(rt.find("playlists-list-row-pl-z-0").is_none());

        // Switch to List view and click row to navigate to Playlist page
        rt.click("playlists-view-list");
        rt.frame(0.05);
        rt.click("playlists-list-row-pl-z-0");
        rt.frame(0.05);
        assert_eq!(rt.state.page, Page::Playlist("pl-z".into()));
    }

    #[test]
    fn songs_tab_sorting_by_date_added_changes_rendered_row_order_and_toggles_direction() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        // Deliberately order titles inversely to date_added so Title asc != DateAdded desc.
        app.lib_songs = Load::Ready(vec![
            Track {
                id: "s-newest".into(),
                title: "Zebra".into(),
                artist: "Artist C".into(),
                album: "Album New".into(),
                duration_ms: 200_000,
                date_added: Some("2026-04-01T12:00:00Z".into()),
                ..Default::default()
            },
            Track {
                id: "s-middle".into(),
                title: "Middle".into(),
                artist: "Artist B".into(),
                album: "Album Mid".into(),
                duration_ms: 190_000,
                date_added: Some("2024-06-15T12:00:00Z".into()),
                ..Default::default()
            },
            Track {
                id: "s-oldest".into(),
                title: "Alpha".into(),
                artist: "Artist A".into(),
                album: "Album Old".into(),
                duration_ms: 180_000,
                date_added: Some("2022-01-10T12:00:00Z".into()),
                ..Default::default()
            },
        ]);
        app.go(Page::Library(LibTab::Songs));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);

        // Default sort is Title ascending: Alpha (0), Middle (1), Zebra (2).
        assert_eq!(rt.state.library_sort.songs, SongSort::Title);
        assert!(!rt.state.library_sort.songs_desc);
        assert!(rt.find("row-s-oldest-0").is_some());
        assert!(rt.find("row-s-middle-1").is_some());
        assert!(rt.find("row-s-newest-2").is_some());

        // Click Sort By -> Date Added: starts descending (newest first).
        rt.click("sort-btn-Songs");
        rt.frame(0.05);
        assert!(rt.find("sort-menu-Songs").is_some());
        rt.click("sort-song-added");
        rt.frame(0.05);
        assert_eq!(rt.state.library_sort.songs, SongSort::DateAdded);
        assert!(rt.state.library_sort.songs_desc);
        assert!(rt.find("row-s-newest-0").is_some());
        assert!(rt.find("row-s-middle-1").is_some());
        assert!(rt.find("row-s-oldest-2").is_some());

        // Click Date Added again: toggles to ascending (oldest first).
        rt.click("sort-btn-Songs");
        rt.frame(0.05);
        rt.click("sort-song-added");
        rt.frame(0.05);
        assert_eq!(rt.state.library_sort.songs, SongSort::DateAdded);
        assert!(!rt.state.library_sort.songs_desc);
        assert!(rt.find("row-s-oldest-0").is_some());
        assert!(rt.find("row-s-middle-1").is_some());
        assert!(rt.find("row-s-newest-2").is_some());

        // Even when Apple omits `dateAdded` on every track (arrival order is newest-first from
        // `sort=-dateAdded`), choosing Date Added still changes rendered order away from Title
        // ascending and toggling flips it.
        rt.update(|s, _| {
            s.library_sort.songs = SongSort::Title;
            s.library_sort.songs_desc = false;
            s.lib_songs = Load::Ready(vec![
                Track {
                    id: "u-newest".into(),
                    title: "Zebra".into(),
                    artist: "Artist".into(),
                    album: "Alb".into(),
                    duration_ms: 180_000,
                    date_added: None,
                    ..Default::default()
                },
                Track {
                    id: "u-oldest".into(),
                    title: "Alpha".into(),
                    artist: "Artist".into(),
                    album: "Alb".into(),
                    duration_ms: 180_000,
                    date_added: None,
                    ..Default::default()
                },
            ]);
            s.lib_view_cache.get_mut().clear();
        });
        rt.frame(0.05);
        assert!(rt.find("row-u-oldest-0").is_some());
        assert!(rt.find("row-u-newest-1").is_some());

        rt.click("sort-btn-Songs");
        rt.frame(0.05);
        rt.click("sort-song-added");
        rt.frame(0.05);
        assert!(rt.find("row-u-newest-0").is_some());
        assert!(rt.find("row-u-oldest-1").is_some());

        rt.click("sort-btn-Songs");
        rt.frame(0.05);
        rt.click("sort-song-added");
        rt.frame(0.05);
        assert!(rt.find("row-u-oldest-0").is_some());
        assert!(rt.find("row-u-newest-1").is_some());
    }

    #[test]
    fn songs_header_columns_align_with_rows_and_toolbar_controls_are_32pt() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.lib_songs = Load::Ready(vec![Track {
            id: "s-align".into(),
            title: "Cascade".into(),
            artist: "Aurelie Vance".into(),
            album: "Glass Gardens".into(),
            duration_ms: 154_000,
            in_library: true,
            ..Default::default()
        }]);
        app.go(Page::Library(LibTab::Songs));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let elements = rt.elements();
        let rect_of = |key: &str| {
            elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing {key}"))
                .rect
        };

        // Unified 32 pt toolbar control heights
        for key in [
            "filter-songs",
            "sort-btn-Songs",
            "btn-find-library-duplicates",
        ] {
            let rect = rect_of(key);
            assert!(
                (rect[3] - kit::TOOLBAR_H).abs() < 0.5,
                "{key} height should be 32pt, got {:.1}",
                rect[3]
            );
        }

        // Artist sort trigger sits beside Song, not stranded near Album
        let song_hdr = rect_of("sort-col-title");
        let artist_hdr = rect_of("sort-col-artist");
        let album_hdr = rect_of("sort-col-album");
        let time_hdr = rect_of("sort-col-time");
        assert!(
            artist_hdr[0] - (song_hdr[0] + song_hdr[2]) < 32.0,
            "Artist header should sit next to Song header, not orphaned far right: song={song_hdr:?} artist={artist_hdr:?}"
        );
        assert!(
            album_hdr[0] - (artist_hdr[0] + artist_hdr[2]) > 200.0,
            "Artist header must not crowd Album header"
        );

        // Album header left edge aligns with row album text left edge; Time header right edge
        // aligns with row duration right edge.
        let row_album = elements
            .iter()
            .find(|e| e.text.as_deref() == Some("Glass Gardens"))
            .expect("row album text")
            .rect;
        let row_time = elements
            .iter()
            .find(|e| e.text.as_deref() == Some("2:34"))
            .expect("row duration text")
            .rect;
        assert!(
            (album_hdr[0] - row_album[0]).abs() < 1.0,
            "Album header x ({:.1}) must match row album x ({:.1})",
            album_hdr[0],
            row_album[0]
        );
        assert!(
            ((time_hdr[0] + time_hdr[2]) - (row_time[0] + row_time[2])).abs() < 1.5,
            "Time header right ({:.1}) must match row time right ({:.1})",
            time_hdr[0] + time_hdr[2],
            row_time[0] + row_time[2]
        );
    }

    #[test]
    fn playlists_toolbar_controls_are_32pt_and_favorite_songs_uses_signature_cover() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Playlists));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let elements = rt.elements();
        for key in [
            "filter-playlists",
            "sort-btn-Playlists",
            "playlists-view-toggle",
        ] {
            let rect = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing {key}"))
                .rect;
            assert!(
                (rect[3] - kit::TOOLBAR_H).abs() < 0.5,
                "{key} height should be 32pt, got {:.1}",
                rect[3]
            );
        }

        assert!(
            elements.iter().any(|e| {
                e.key.as_deref() == Some("art")
                    && e.path.contains("pl-fav")
                    && e.label.as_deref() == Some("Favorite Songs")
            }),
            "Favorite Songs card should render signature Favorite Songs artwork"
        );
    }

    #[test]
    fn sort_by_popover_floats_without_shifting_songs_list() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Songs));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        let y_before = rt.presented("lib-songs").expect("songs list").0[1];
        rt.click("sort-btn-Songs");
        rt.frame(0.05);
        assert!(rt.find("sort-menu-Songs").is_some());

        let y_after = rt.presented("lib-songs").expect("songs list after open").0[1];
        assert!(
            (y_before - y_after).abs() < 0.5,
            "opening Sort By popover must not shift songs list vertically: before={y_before}, after={y_after}"
        );
    }

    #[test]
    fn library_artists_detail_pane_has_actions_and_artist_page_link() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Artists));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("artist-detail-pane").is_some());
        assert!(rt.find("lib-artist-play").is_some());
        assert!(rt.find("lib-artist-shuffle").is_some());
        assert!(rt.find("lib-artist-view-page").is_some());

        rt.click("lib-artist-play");
        rt.frame(0.05);
        assert!(rt.state.now.is_some());

        rt.click("lib-artist-view-page");
        rt.frame(0.05);
        assert!(matches!(rt.state.page, Page::Artist(_)));
    }

    #[test]
    fn library_artist_with_r_scoped_id_shows_view_artist_page_via_catalog_id_and_fallback() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let lib_artist = lyra_core::Artist {
            id: "r.de27G5s".into(),
            catalog_id: Some("artist-0".into()),
            name: "Neon Tides".into(),
            ..Default::default()
        };
        app.lib_artists = Load::Ready(vec![lib_artist.clone()]);
        app.lib_artist_detail
            .insert("r.de27G5s".into(), Load::Ready(lib_artist));
        app.library_artist_id = Some("r.de27G5s".into());
        app.go(Page::Library(LibTab::Artists));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("lib-artist-view-page").is_some());
        rt.click("lib-artist-view-page");
        rt.frame(0.1);
        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));

        // Even when catalog_id is absent (e.g. cached pre-fix snapshot), View Artist Page
        // still renders and resolves via catalog search fallback.
        let mut app2 = Lyra::new(Backend::mock(), Saved::default());
        app2.sync = true;
        app2.boot();
        let bare_artist = lyra_core::Artist {
            id: "r.BiDYkLr".into(),
            catalog_id: None,
            name: "Neon Tides".into(),
            ..Default::default()
        };
        app2.lib_artists = Load::Ready(vec![bare_artist.clone()]);
        app2.lib_artist_detail
            .insert("r.BiDYkLr".into(), Load::Ready(bare_artist));
        app2.library_artist_id = Some("r.BiDYkLr".into());
        app2.go(Page::Library(LibTab::Artists));

        let mut rt2 = Runtime::new(app2, crate::ui::view, (1440.0, 900.0), Env::default());
        rt2.frame(0.0);
        rt2.frame(0.1);
        assert!(rt2.find("lib-artist-view-page").is_some());
        rt2.click("lib-artist-view-page");
        rt2.frame(0.2);
        assert_eq!(rt2.state.page, Page::Artist("artist-0".into()));

        // Ambiguous / non-matching artist name must NOT navigate to or cache an unrelated artist.
        let mut app3 = Lyra::new(Backend::mock(), Saved::default());
        app3.sync = true;
        app3.boot();
        let unmatched = lyra_core::Artist {
            id: "r.unmatched".into(),
            catalog_id: None,
            name: "Nonexistent Artist Name".into(),
            ..Default::default()
        };
        app3.lib_artists = Load::Ready(vec![unmatched.clone()]);
        app3.lib_artist_detail
            .insert("r.unmatched".into(), Load::Ready(unmatched));
        app3.library_artist_id = Some("r.unmatched".into());
        app3.go(Page::Library(LibTab::Artists));
        app3.open_library_artist_page("r.unmatched", "Nonexistent Artist Name");
        assert_eq!(app3.page, Page::Library(LibTab::Artists));
        assert!(app3.library_artist_catalog_id("r.unmatched").is_none());

        // Offline mode hides unresolved network-dependent View Artist Page actions and rejects r.* track IDs.
        let mut offline = Lyra::new(Backend::mock(), Saved::default());
        offline.sync = true;
        offline.boot();
        offline.offline_mode = true;
        let off_artist = lyra_core::Artist {
            id: "r.off".into(),
            catalog_id: None,
            name: "Neon Tides".into(),
            top_songs: vec![Track {
                id: "1700000100".into(),
                artist: "Neon Tides".into(),
                artist_id: Some("r.off".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!offline.can_open_track_artist(&off_artist.top_songs[0]));
        assert!(!offline.can_open_library_artist_page("r.off", &off_artist));
    }

    #[test]
    fn songs_header_stays_aligned_on_every_frame_when_queue_and_lyrics_drawers_open() {
        let check_alignment = |rt: &mut Runtime<Lyra>, label: &str, expect_inspector: bool| {
            for step in 0..8 {
                rt.frame(0.04);
                let elems = rt.elements();
                let hdr = elems
                    .iter()
                    .find(|e| e.key.as_deref() == Some("tl-head") && !e.exiting)
                    .expect("tl-head")
                    .rect;
                let alb_h = elems
                    .iter()
                    .find(|e| e.key.as_deref() == Some("sort-col-album") && !e.exiting)
                    .map(|e| e.rect);
                let alb_r = elems
                    .iter()
                    .find(|e| {
                        e.key
                            .as_deref()
                            .is_some_and(|k| k.starts_with("row-album-"))
                            && !e.exiting
                    })
                    .map(|e| e.rect);
                assert_eq!(
                    alb_h.is_some(),
                    alb_r.is_some(),
                    "{label} frame {step}: Album header presence ({:?}) disagreed with row ({:?})",
                    alb_h.is_some(),
                    alb_r.is_some()
                );
                if let (Some(h), Some(r)) = (alb_h, alb_r) {
                    assert!(
                        (h[0] - r[0]).abs() < 1.0,
                        "{label} frame {step}: Album header x ({:.1}) diverged from row x ({:.1})",
                        h[0],
                        r[0]
                    );
                }
                if expect_inspector {
                    let inspector = elems
                        .iter()
                        .find(|e| e.key.as_deref() == Some("inspector") && !e.exiting)
                        .expect("inspector")
                        .rect;
                    assert!(
                        hdr[0] + hdr[2] <= inspector[0] + 1.0,
                        "{label} frame {step}: tl-head right ({:.1}) overlapped inspector x ({:.1})",
                        hdr[0] + hdr[2],
                        inspector[0]
                    );
                }
            }
        };

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Songs));
        let mut rt = Runtime::new(app, crate::ui::view, (1365.0, 853.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        // Closed -> Queue -> Closed
        rt.click("queue-toggle");
        check_alignment(&mut rt, "closed->queue", true);
        rt.click("queue-toggle");
        check_alignment(&mut rt, "queue->closed", false);

        // Closed -> Lyrics -> Closed
        rt.click("lyrics-toggle");
        check_alignment(&mut rt, "closed->lyrics", true);
        rt.click("lyrics-toggle");
        check_alignment(&mut rt, "lyrics->closed", false);

        // Sidebar collapse -> expand
        rt.click("toggle-sidebar");
        check_alignment(&mut rt, "sidebar-collapse", false);
        rt.click("toggle-sidebar");
        check_alignment(&mut rt, "sidebar-expand", false);

        // Crossing the 660pt album-column breakpoint: Queue hides Album in BOTH header and rows.
        let mut narrow = Lyra::new(Backend::mock(), Saved::default());
        narrow.sync = true;
        narrow.boot();
        narrow.go(Page::Library(LibTab::Songs));
        let mut rt_bp = Runtime::new(narrow, crate::ui::view, (1180.0, 800.0), Env::default());
        rt_bp.frame(0.0);
        rt_bp.frame(0.1);
        check_alignment(&mut rt_bp, "breakpoint-before", false);
        rt_bp.click("queue-toggle");
        check_alignment(&mut rt_bp, "breakpoint-queue-open", true);
        rt_bp.click("queue-toggle");
        check_alignment(&mut rt_bp, "breakpoint-queue-close", false);
    }

    #[test]
    fn a_long_artist_list_builds_only_the_rows_on_screen() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Artists));
        let artist = |i: u32| lyra_core::Artist {
            id: format!("many-{i:03}"),
            name: format!("{}{i:03}", char::from(b'A' + (i / 40) as u8)),
            ..Default::default()
        };
        app.lib_artists = Load::Ready((0..1_000).map(artist).collect());
        app.lib_view_cache.get_mut().clear();
        let mut rt = Runtime::new(app, crate::ui::view, (1200.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        let rows = |rt: &Runtime<Lyra>| -> Vec<String> {
            let keys = rt.elements().into_iter().filter_map(|e| e.key);
            keys.filter(|k| k.starts_with("lib-artist-many-")).collect()
        };
        let built = rows(&rt);
        assert!(built.iter().any(|k| k.contains("many-000")), "{built:?}");
        assert!(built.len() < 80, "{} rows built", built.len());
        assert!(rt.find("letter-A-0").is_some());
        // Every row still has its place, so the page is as long as the whole list.
        let list = rt.presented("artist-list-rows").unwrap().0;
        assert!(list[3] > 1_000.0 * ARTIST_ROW_H);
    }

    #[test]
    fn narrow_library_artists_shows_list_then_detail_with_back_button() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Artists));

        let mut rt = Runtime::new(app, crate::ui::view, (640.0, 700.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        // Initially stacked narrow view shows the artist list, NOT detail buried below it.
        assert!(rt.find("artist-list").is_some());
        assert!(rt.find("artist-detail").is_none());
        assert!(rt.find("lib-artist-back").is_none());

        // Clicking an artist reveals their detail view with an All Artists back button.
        let first_artist_key = rt
            .elements()
            .into_iter()
            .find_map(|e| {
                e.key
                    .filter(|k| k.starts_with("lib-artist-") && k != "lib-artist-back")
            })
            .expect("first library artist row");
        rt.click(&first_artist_key);
        rt.frame(0.1);
        assert!(rt.find("artist-detail").is_some());
        assert!(rt.find("lib-artist-back").is_some());
        assert!(rt.find("artist-list").is_none());

        // Clicking All Artists returns cleanly to the list.
        rt.click("lib-artist-back");
        rt.frame(0.1);
        assert!(rt.find("artist-list").is_some());
        assert!(rt.find("artist-detail").is_none());
    }

    #[test]
    fn playlist_covers_outside_either_view_land_with_their_rows() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Playlists));
        let mut rt = Runtime::new(app, crate::ui::view, (960.0, 470.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }
        let grid_key = "card-lib-playlists-pl-4-4";
        let list_key = "playlists-list-row-pl-4-4";
        let grid = row_art_rect(&rt, grid_key);
        assert!(grid[1] + grid[3] > 470.0 - super::super::BAR_H);
        rt.click("playlists-view-list");
        rt.frame(0.10);
        let list = row_art_rect(&rt, list_key);
        assert!(
            (list[2] - 44.0).abs() < 1.0,
            "flew from below bar: {list:?}"
        );
        assert!(row_art_rect(&rt, "playlists-list-row-pl-0-0")[2] > 45.0);
        rt.click("playlists-view-grid");
        rt.frame(0.10);
        let back = row_art_rect(&rt, grid_key);
        assert!(
            (back[2] - grid[2]).abs() < 1.0,
            "flew to below bar: {back:?}"
        );
    }

    #[test]
    fn playlists_grid_list_toggle_and_detail_navigation_fly_matched_artwork_and_respect_reduced_motion()
     {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Playlists));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let pid = rt
            .state
            .lib_playlists
            .ready()
            .and_then(|list| list.first())
            .expect("mock library playlists")
            .id
            .clone();
        let card_needle = format!("card-lib-playlists-{pid}");
        let row_needle = format!("playlists-list-row-{pid}-");
        let art_path = |rt: &Runtime<Lyra>, needle: &str| -> String {
            rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("art") && e.path.contains(needle) && !e.exiting)
                .unwrap_or_else(|| panic!("missing artwork inside {needle}"))
                .path
        };

        let grid_rest = rt.presented(&art_path(&rt, &card_needle)).unwrap().0;
        assert!(
            grid_rest[2] > 100.0,
            "expected large grid cover, got {grid_rest:?}"
        );

        // Grid -> List: artwork flies smoothly from grid tile down toward 44pt list thumb.
        rt.click("playlists-view-list");
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let list_art = art_path(&rt, &row_needle);
        let mid_to_list = rt.presented(&list_art).expect("flying list art").0;
        assert!(
            mid_to_list[2] > 46.0 && mid_to_list[2] < grid_rest[2] - 2.0,
            "expected mid-flight grid->list artwork width in (46, {}), got {mid_to_list:?}",
            grid_rest[2] - 2.0
        );

        // Rapid toggle back to Grid mid-flight retargets cleanly without jumping straight to rest.
        rt.click("playlists-view-grid");
        for _ in 0..2 {
            rt.frame(0.02);
        }
        let grid_art_back = art_path(&rt, &card_needle);
        let mid_to_grid = rt.presented(&grid_art_back).expect("retargeted grid art").0;
        assert!(
            mid_to_grid[2] > 44.0 && mid_to_grid[2] < grid_rest[2] - 2.0,
            "expected smooth mid-flight retarget back to grid, got {mid_to_grid:?}"
        );
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let grid_landed = rt.presented(&grid_art_back).unwrap().0;
        assert!(
            (grid_landed[2] - grid_rest[2]).abs() < 1.5,
            "expected grid cover to settle at {}, got {grid_landed:?}",
            grid_rest[2]
        );

        // Switch to List, settle, then open playlist detail: 44pt thumbnail flies into hero-art.
        rt.click("playlists-view-list");
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let row_key = rt
            .elements()
            .into_iter()
            .find_map(|e| e.key.filter(|k| k.starts_with(&row_needle) && !e.exiting))
            .expect("list row key");
        let list_rest = rt.presented(&art_path(&rt, &row_key)).unwrap().0;
        assert!(
            (list_rest[2] - 44.0).abs() < 1.0,
            "expected 44pt settled list thumb, got {list_rest:?}"
        );

        rt.click(&row_key);
        assert_eq!(rt.state.page, Page::Playlist(pid.clone()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some(kit::matched_id(PLAYLISTS_ART_SCOPE, &pid).as_str())
        );
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let hero_mid = rt.presented("hero-art").expect("flying hero art").0;
        assert!(
            hero_mid[2] > 46.0 && hero_mid[2] < 258.0,
            "expected mid-flight list->detail hero width, got {hero_mid:?}"
        );
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let hero_rest = rt.presented("hero-art").expect("settled hero art").0;
        assert!(
            hero_rest[2] >= 160.0,
            "expected full hero cover, got {hero_rest:?}"
        );

        // Back from playlist detail flies hero-art smoothly back into the list row thumbnail.
        rt.click("back");
        assert_eq!(rt.state.page, Page::Library(LibTab::Playlists));
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let return_mid = rt
            .presented(&art_path(&rt, &row_needle))
            .expect("returning list thumb")
            .0;
        assert!(
            return_mid[2] > 46.0 && return_mid[2] < hero_rest[2] - 2.0,
            "expected mid-flight return from hero ({}) to list thumb, got {return_mid:?}",
            hero_rest[2]
        );

        // Under Reduced Motion, Grid <-> List switches land immediately without spatial flight.
        rt.update(|s, _| s.reduce_motion = true);
        for _ in 0..50 {
            rt.frame(0.02);
        }
        rt.click("playlists-view-grid");
        rt.frame(0.02);
        let rm_grid = rt.presented(&art_path(&rt, &card_needle)).unwrap().0;
        assert!(
            (rm_grid[2] - grid_rest[2]).abs() < 1.5,
            "reduced motion must skip list->grid flight: {rm_grid:?} vs {grid_rest:?}"
        );
        rt.click("playlists-view-list");
        rt.frame(0.02);
        let rm_list = rt.presented(&art_path(&rt, &row_needle)).unwrap().0;
        assert!(
            (rm_list[2] - 44.0).abs() < 1.0,
            "reduced motion must skip grid->list flight: {rm_list:?}"
        );
    }

    #[test]
    fn playlists_list_guards_duplicate_and_blank_ids_without_breaking_navigation() {
        let dup = vec![
            lyra_core::Playlist {
                id: "pl-0".into(),
                title: "First".into(),
                is_library: true,
                ..Default::default()
            },
            lyra_core::Playlist {
                id: "pl-0".into(),
                title: "Duplicate".into(),
                is_library: true,
                ..Default::default()
            },
            lyra_core::Playlist {
                id: String::new(),
                title: "Blank".into(),
                is_library: true,
                ..Default::default()
            },
        ];
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.library_sort.playlists_view = PlaylistsViewMode::List;
        app.lib_playlists = Load::Ready(dup);
        app.go(Page::Library(LibTab::Playlists));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.05);
        assert!(rt.find("playlists-list-row-pl-0-0").is_some());
        assert!(rt.find("playlists-list-row-pl-0-1").is_some());
        assert!(rt.find("playlists-list-row--2").is_some());
        rt.click("playlists-list-row-pl-0-0");
        assert_eq!(rt.state.page, Page::Playlist("pl-0".into()));
        assert_eq!(
            rt.state.hero_match,
            Some(kit::matched_id(PLAYLISTS_ART_SCOPE, "pl-0"))
        );
        rt.update(|s, _| s.go_back());
        for _ in 0..40 {
            rt.frame(0.02);
        }
        rt.click("playlists-list-row-pl-0-1");
        assert_eq!(rt.state.page, Page::Playlist("pl-0".into()));
        assert!(rt.state.hero_match.is_none());
    }

    #[test]
    fn library_artists_selection_pill_glides_and_narrow_panes_slide_directionally() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Library(LibTab::Artists));
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let mut artist_keys: Vec<(f32, String)> = rt
            .elements()
            .into_iter()
            .filter_map(|e| {
                let k = e.key?;
                (k.starts_with("lib-artist-")
                    && !matches!(
                        k.as_str(),
                        "lib-artist-back"
                            | "lib-artist-actions"
                            | "lib-artist-play"
                            | "lib-artist-shuffle"
                            | "lib-artist-favorite"
                            | "lib-artist-view-page"
                            | "lib-artist-songs"
                    )
                    && !e.exiting)
                    .then_some((e.rect[1], k))
            })
            .collect();
        artist_keys.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert!(
            artist_keys.len() >= 2,
            "expected at least 2 library artists"
        );
        let k0 = artist_keys[0].1.clone();
        let k1 = artist_keys[1].1.clone();

        // Wide layout keeps the released text header (no 56pt detail portrait).
        assert!(rt.find("artist-detail-art").is_none());

        // Start settled on the first visible artist row regardless of boot's initial pick.
        rt.click(&k0);
        for _ in 0..45 {
            rt.frame(0.02);
        }
        let r0 = rt.presented(&k0).expect("first row").0;
        let r1 = rt.presented(&k1).expect("second row").0;
        assert!(r1[1] > r0[1] + 20.0);

        // Selecting another artist glides the in-place selection pill smoothly.
        rt.click(&k1);
        rt.frame(0.06);
        let pill_path = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("pill") && e.path.contains(&k1) && !e.exiting)
            .expect("selection pill on second artist")
            .path;
        let pill_mid = rt.presented(&pill_path).expect("gliding pill").0;
        assert!(
            pill_mid[1] > r0[1] + 1.0 && pill_mid[1] < r1[1] - 1.0,
            "expected selection pill to glide between {} and {}, got {pill_mid:?}",
            r0[1],
            r1[1]
        );
        for _ in 0..40 {
            rt.frame(0.02);
        }
        let pill_landed = rt.presented(&pill_path).unwrap().0;
        assert!((pill_landed[1] - r1[1]).abs() < 1.0);

        // Clicking View Artist Page uses normal forward motion (no portrait matched flight).
        rt.click("lib-artist-view-page");
        assert!(matches!(rt.state.page, Page::Artist(_)));
        assert_eq!(rt.state.hero_match, None);
        assert!(
            rt.matched_handovers().is_empty(),
            "View Artist Page must use normal forward motion, not a portrait flight"
        );

        // Reduced motion skips the selection pill slide.
        rt.update(|s, _| {
            s.reduce_motion = true;
            s.go(Page::Library(LibTab::Artists));
        });
        for _ in 0..45 {
            rt.frame(0.02);
        }
        rt.click(&k0);
        rt.frame(0.02);
        let rm_pill = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("pill") && e.path.contains(&k0) && !e.exiting)
            .expect("snapped pill")
            .path;
        let rm_rect = rt.presented(&rm_pill).unwrap().0;
        assert!(
            (rm_rect[1] - r0[1]).abs() < 1.0,
            "reduced motion must land selection pill immediately: {rm_rect:?} vs {r0:?}"
        );

        // Narrow stacked layout: list <-> detail uses directional horizontal slide (page motion).
        let mut narrow = Lyra::new(Backend::mock(), Saved::default());
        narrow.sync = true;
        narrow.boot();
        narrow.go(Page::Library(LibTab::Artists));
        let mut nrt = Runtime::new(narrow, crate::ui::view, (640.0, 700.0), Env::default());
        nrt.frame(0.0);
        for _ in 0..45 {
            nrt.frame(0.02);
        }
        let list_rest_x = nrt.presented("artist-list").expect("narrow list").0[0];
        let first_key = nrt
            .elements()
            .into_iter()
            .find_map(|e| {
                e.key.filter(|k| {
                    k.starts_with("lib-artist-")
                        && !matches!(
                            k.as_str(),
                            "lib-artist-back"
                                | "lib-artist-actions"
                                | "lib-artist-play"
                                | "lib-artist-shuffle"
                                | "lib-artist-favorite"
                                | "lib-artist-view-page"
                                | "lib-artist-songs"
                        )
                        && !e.exiting
                })
            })
            .expect("first narrow artist row");

        // Forward into detail: enters from +16pt to the right, no matched flight.
        nrt.click(&first_key);
        assert!(nrt.matched_handovers().is_empty());
        assert!(nrt.find("artist-detail-art").is_none());
        let detail_enter_x = nrt
            .presented("artist-narrow-detail")
            .expect("entering narrow detail")
            .0[0];
        assert!(
            detail_enter_x > list_rest_x + 1.0,
            "narrow detail should slide in from the right: enter={detail_enter_x}, rest={list_rest_x}"
        );
        for _ in 0..45 {
            nrt.frame(0.02);
        }
        let detail_rest_x = nrt.presented("artist-narrow-detail").unwrap().0[0];
        assert!((detail_rest_x - list_rest_x).abs() < 1.0);

        // Back to list: list enters from -16pt to the left.
        nrt.click("lib-artist-back");
        let list_back_x = nrt.presented("artist-list").expect("returning list").0[0];
        assert!(
            list_back_x < list_rest_x - 1.0,
            "narrow list should slide in from the left on Back: enter={list_back_x}, rest={list_rest_x}"
        );
        for _ in 0..45 {
            nrt.frame(0.02);
        }

        // Reduced motion skips the horizontal slide.
        nrt.update(|s, _| s.reduce_motion = true);
        nrt.frame(0.02);
        nrt.click(&first_key);
        let rm_detail_x = nrt.presented("artist-narrow-detail").unwrap().0[0];
        assert!(
            (rm_detail_x - list_rest_x).abs() < 1.0,
            "reduced motion must not slide narrow detail: {rm_detail_x} vs {list_rest_x}"
        );
    }

    #[test]
    fn artist_entries_are_cached_per_lib_view_cache_view_and_invalidate_on_clear() {
        let mut cache = sort::LibraryViewCache::default();
        let artists = vec![
            lyra_core::Artist {
                id: "ar-0".into(),
                name: "Alpha".into(),
                ..Default::default()
            },
            lyra_core::Artist {
                id: "ar-1".into(),
                name: "Beta".into(),
                ..Default::default()
            },
        ];
        let aidx1 = cache.artists(&artists, ArtistSort::Name, false, "");
        let agen1 = cache.generation();
        let e1 = cached_artist_entries(&artists, &aidx1, agen1);
        let aidx2 = cache.artists(&artists, ArtistSort::Name, false, "");
        let e2 = cached_artist_entries(&artists, &aidx2, agen1);
        assert!(
            Arc::ptr_eq(&e1, &e2),
            "artist entries must reuse cached Arc across frames"
        );

        cache.clear();
        let aidx3 = cache.artists(&artists, ArtistSort::Name, false, "");
        let e3 = cached_artist_entries(&artists, &aidx3, cache.generation());
        assert!(
            !Arc::ptr_eq(&e1, &e3),
            "clearing lib_view_cache must invalidate cached artist entries"
        );
    }

    #[test]
    fn made_for_you_keeps_blank_and_duplicate_ids_and_count_equals_cards_shown() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.made_for_you = Load::Ready(vec![
            lyra_core::Playlist {
                id: "mix-1".into(),
                title: "Chill Mix A".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: "mix-1".into(),
                title: "Chill Mix B".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: String::new(),
                title: "Blank Mix 1".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: String::new(),
                title: "Blank Mix 2".into(),
                ..Default::default()
            },
        ]);
        app.heavy_rotation.clear();
        app.go(Page::Library(LibTab::MadeForYou));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        let elements = rt.elements();
        let texts: Vec<&str> = elements.iter().filter_map(|e| e.text.as_deref()).collect();
        let expected_count = tr_count!("count.mixes", 4);
        assert!(
            texts.contains(&expected_count.as_str()),
            "expected subtitle {expected_count:?} in {texts:?}"
        );
        for title in ["Chill Mix A", "Chill Mix B", "Blank Mix 1", "Blank Mix 2"] {
            assert!(
                texts.contains(&title),
                "Made for You dropped {title:?}; texts={texts:?}"
            );
        }
        let cards_shown = elements
            .iter()
            .filter(|e| e.key.as_deref() == Some("art-box") && e.path.contains("/lib-made/"))
            .count();
        assert_eq!(cards_shown, 4, "Made for You count must equal cards shown");
    }

    #[test]
    fn artist_detail_keeps_blank_and_duplicate_albums() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let detail_artist = lyra_core::Artist {
            id: "r.dup-1".into(),
            name: "Dup Detail".into(),
            albums: vec![
                lyra_core::Album {
                    id: String::new(),
                    title: "Blank Detail Album 1".into(),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: String::new(),
                    title: "Blank Detail Album 2".into(),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "alb-dup".into(),
                    title: "Dup Album A".into(),
                    ..Default::default()
                },
                lyra_core::Album {
                    id: "alb-dup".into(),
                    title: "Dup Album B".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        app.lib_artists = Load::Ready(vec![lyra_core::Artist {
            id: "r.dup-1".into(),
            name: "Dup Detail".into(),
            ..Default::default()
        }]);
        app.lib_artist_detail
            .insert("r.dup-1".into(), Load::Ready(detail_artist));
        app.library_artist_id = Some("r.dup-1".into());
        app.go(Page::Library(LibTab::Artists));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 1200.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("artist-detail-art").is_none());
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for expected in [
            "Blank Detail Album 1",
            "Blank Detail Album 2",
            "Dup Album A",
            "Dup Album B",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "artist_detail dropped {expected:?}; texts={texts:?}"
            );
        }
    }

    fn settle_lib_nav(rt: &mut Runtime<Lyra>) {
        rt.frame(0.0);
        for _ in 0..140 {
            if !rt.frame(0.02) {
                break;
            }
        }
    }

    fn scroll_lib_wheel(rt: &mut Runtime<Lyra>, at: (f32, f32), dy: f32, steps: usize) {
        for _ in 0..steps {
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(at.0, at.1).precise(true));
            rt.frame(0.02);
        }
        for _ in 0..40 {
            if !rt.frame(0.02) {
                break;
            }
        }
    }

    fn row_art_rect(rt: &Runtime<Lyra>, row_key: &str) -> [f32; 4] {
        let prefix = format!("/{row_key}/");
        let path = rt
            .elements()
            .into_iter()
            .find(|e| !e.exiting && e.key.as_deref() == Some("art") && e.path.contains(&prefix))
            .unwrap_or_else(|| panic!("art inside {row_key}"))
            .path;
        rt.presented(&path).expect("presented playlist row art").0
    }

    fn tall_mock_playlist(id: &str, title: &str, tracks: usize) -> lyra_core::Playlist {
        let base = lyra_core::mock::playlist(0);
        lyra_core::Playlist {
            id: id.into(),
            title: title.into(),
            curator: "Tester".into(),
            tracks: (0..tracks)
                .map(|i| {
                    let mut tr = base.tracks[i % base.tracks.len()].clone();
                    tr.id = format!("{id}-tr-{i}");
                    tr.title = format!("{title} Track {i}");
                    tr
                })
                .collect(),
            ..base
        }
    }

    #[test]
    fn playlists_list_suppresses_offscreen_return_flight_when_playlist_hero_scrolled_out() {
        let pl = tall_mock_playlist("pl-tall-0", "Tall List Playlist", 60);
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.library_sort.playlists_view = PlaylistsViewMode::List;
        app.lib_playlists = Load::Ready(vec![pl.clone()]);
        app.playlists.insert(pl.id.clone(), Load::Ready(pl));
        app.go(Page::Library(LibTab::Playlists));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        settle_lib_nav(&mut rt);

        let row_key = "playlists-list-row-pl-tall-0-0";
        let row_before = row_art_rect(&rt, row_key);
        assert!(
            (row_before[2] - 44.0).abs() < 1.0,
            "expected 44pt list artwork, got {row_before:?}"
        );

        // Open the playlist and scroll well past its hero artwork.
        rt.click(row_key);
        settle_lib_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Playlist("pl-tall-0".into()));
        scroll_lib_wheel(&mut rt, (760.0, 400.0), -120.0, 8);
        let pl_y = rt.scroll_offset_f64("scroll").expect("playlist scroll").1;
        assert!(pl_y > 420.0, "expected scroll past hero, got {pl_y}");

        // Back must suppress off-screen flight into the list row's 44pt artwork.
        rt.click("back");
        let art_handovers: Vec<_> = rt
            .matched_handovers()
            .into_iter()
            .filter(|h| !h.to.ends_with("/pill"))
            .collect();
        assert!(
            art_handovers.is_empty(),
            "Back from scrolled-past playlist hero must suppress list-row flight, got {art_handovers:?}"
        );
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Library(LibTab::Playlists));
        let returning = row_art_rect(&rt, row_key);
        assert!(
            (returning[2] - 44.0).abs() < 1.0 && (returning[1] - row_before[1]).abs() < 14.0,
            "suppressed list-row art must not morph from 260pt hero: expected ~{row_before:?}, got {returning:?}"
        );
        settle_lib_nav(&mut rt);

        // Re-opening without scrolling the playlist hero still flies back to the row on Back.
        rt.click(row_key);
        settle_lib_nav(&mut rt);
        rt.click("back");
        assert_eq!(rt.state.page, Page::Library(LibTab::Playlists));
        let back_art_handovers: Vec<_> = rt
            .matched_handovers()
            .into_iter()
            .filter(|h| h.from.ends_with("/hero-art") && h.to.contains(row_key))
            .collect();
        assert_eq!(
            back_art_handovers.len(),
            1,
            "unscrolled playlist Back must still fly cover into list row, got {:?}",
            rt.matched_handovers()
        );
    }

    #[test]
    fn playlists_list_staged_virtual_return_flight_restores_scroll_and_flies_cover_home() {
        let many: Vec<lyra_core::Playlist> = (0..220)
            .map(|i| {
                let mut p = lyra_core::mock::playlist(i % 4);
                p.id = format!("lib-pl-{i:03}");
                p.title = format!("Library Playlist {i:03}");
                p
            })
            .collect();

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.library_sort.playlists_view = PlaylistsViewMode::List;
        for p in &many {
            app.playlists.insert(p.id.clone(), Load::Ready(p.clone()));
        }
        app.lib_playlists = Load::Ready(many);
        app.go(Page::Library(LibTab::Playlists));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 720.0), Env::default());
        settle_lib_nav(&mut rt);

        // Scroll deeply into the virtualized Playlists List view (well past initial rows).
        scroll_lib_wheel(&mut rt, (760.0, 360.0), -180.0, 22);
        let saved_y = rt
            .scroll_offset_f64("scroll")
            .expect("lib-playlists list scroll")
            .1;
        assert!(
            saved_y > 2500.0,
            "expected deep virtualized Playlists List scroll, got {saved_y}"
        );

        // Pick a live row in the lower half of the viewport so takeoff/landing Y are distinct.
        let picked = rt
            .elements()
            .into_iter()
            .find(|e| {
                !e.exiting
                    && e.key
                        .as_deref()
                        .is_some_and(|k| k.starts_with("playlists-list-row-lib-pl-"))
                    && e.rect[1] >= 360.0
                    && e.rect[1] <= 580.0
            })
            .expect("visible deep playlist list row");
        let row_key = picked.key.clone().expect("row key");
        let row_before = row_art_rect(&rt, &row_key);
        let pl_id = row_key
            .strip_prefix("playlists-list-row-")
            .and_then(|s| s.rsplit_once('-'))
            .expect("lib-pl id")
            .0
            .to_string();

        rt.click(&row_key);
        settle_lib_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Playlist(pl_id.clone()));
        let hero_rest = rt.presented("hero-art").expect("playlist hero").0;
        assert!(
            hero_rest[1] + 150.0 < row_before[1],
            "hero {hero_rest:?} should sit well above deep list row {row_before:?}"
        );

        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Library(LibTab::Playlists));
        let restored_y = rt
            .scroll_offset_f64("scroll")
            .expect("restored list scroll")
            .1;
        assert!(
            (restored_y - saved_y).abs() < 2.0,
            "Back must restore virtualized Playlists List scroll {saved_y}, got {restored_y}"
        );
        let returning = row_art_rect(&rt, &row_key);
        assert!(
            returning[1] < row_before[1] - 35.0,
            "Back must fly cover from hero {hero_rest:?} down into deep list row {row_before:?}, got {returning:?}"
        );
        assert!(rt.duplicate_keys().is_empty());

        settle_lib_nav(&mut rt);
        let live_pages: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("page-") && k != "page-stage")
            })
            .collect();
        assert_eq!(
            live_pages.len(),
            1,
            "departing playlist must unmount cleanly after staged return flight"
        );
        let landed = row_art_rect(&rt, &row_key);
        assert!(
            (landed[1] - row_before[1]).abs() < 2.0,
            "list row artwork must land at {row_before:?}, got {landed:?}"
        );
        assert!(
            !rt.frame(0.02),
            "virtualized Playlists List Back must settle idle"
        );
    }

    #[test]
    fn playlists_list_staged_return_unmounts_departing_page_when_target_outside_viewport() {
        let many: Vec<lyra_core::Playlist> = (0..180)
            .map(|i| {
                let mut p = lyra_core::mock::playlist(i % 4);
                p.id = format!("fb-pl-{i:03}");
                p.title = format!("Fallback Playlist {i:03}");
                p
            })
            .collect();

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.library_sort.playlists_view = PlaylistsViewMode::List;
        for p in &many {
            app.playlists.insert(p.id.clone(), Load::Ready(p.clone()));
        }
        app.lib_playlists = Load::Ready(many);
        app.go(Page::Library(LibTab::Playlists));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 720.0), Env::default());
        settle_lib_nav(&mut rt);

        scroll_lib_wheel(&mut rt, (760.0, 360.0), -180.0, 18);
        let saved_y = rt.scroll_offset_f64("scroll").expect("list scroll").1;
        assert!(saved_y > 2000.0);

        let row_key = rt
            .elements()
            .into_iter()
            .find_map(|e| {
                (!e.exiting
                    && e.rect[1] >= 240.0
                    && e.rect[1] <= 560.0
                    && e.key
                        .as_deref()
                        .is_some_and(|k| k.starts_with("playlists-list-row-fb-pl-")))
                .then_some(e.key)
                .flatten()
            })
            .expect("visible fallback playlist row");
        rt.click(&row_key);
        settle_lib_nav(&mut rt);

        // Reordering the library while the detail is open moves the target
        // out of the restored viewport without removing it from the collection.
        rt.update(|s, _| s.library_sort.playlists_desc = !s.library_sort.playlists_desc);
        rt.click("back");
        settle_lib_nav(&mut rt);
        assert!(
            rt.state.active_flight_stage().is_none(),
            "fallback mount on virtualized list rows must finish flight_stage"
        );
        let live_pages: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("page-") && k != "page-stage")
            })
            .collect();
        assert_eq!(live_pages.len(), 1, "departing playlist must unmount");
        let restored_y = rt.scroll_offset_f64("scroll").expect("restored").1;
        assert!((restored_y - saved_y).abs() < 2.0);
    }
    #[test]
    fn playlist_first_occurrence_flags_are_cached_per_view_generation() {
        let all = vec![
            lyra_core::Playlist {
                id: "dup".into(),
                title: "First".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: "dup".into(),
                title: "Second".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: String::new(),
                title: "Blank".into(),
                ..Default::default()
            },
            lyra_core::Playlist {
                id: "ok".into(),
                title: "Ok".into(),
                ..Default::default()
            },
        ];
        let indices: Arc<[usize]> = vec![0, 1, 2, 3].into();
        let a = cached_playlist_first(&all, &indices, 77);
        assert_eq!(a.as_ref(), &[true, false, false, true]);
        let b = cached_playlist_first(&all, &indices, 77);
        assert!(Arc::ptr_eq(&a, &b), "same view version must reuse flags");
        let c = cached_playlist_first(&all, &indices, 78);
        assert!(
            !Arc::ptr_eq(&a, &c),
            "clearing lib_view_cache must invalidate flags"
        );
        let other: Arc<[usize]> = vec![3, 0, 1].into();
        let d = cached_playlist_first(&all, &other, 78);
        assert!(
            !Arc::ptr_eq(&c, &d),
            "a new sorted indices Arc must invalidate flags"
        );
        assert_eq!(d.as_ref(), &[true, true, false]);
    }

    #[test]
    fn artist_selection_index_is_cached_with_artist_entries() {
        let artists = vec![
            lyra_core::Artist {
                id: "ar-0".into(),
                name: "Alpha".into(),
                ..Default::default()
            },
            lyra_core::Artist {
                id: "ar-1".into(),
                name: "Beta".into(),
                ..Default::default()
            },
        ];
        let mut cache = sort::LibraryViewCache::default();
        let shown = cache.artists(&artists, ArtistSort::Name, false, "");
        let generation = cache.generation();
        let position = |shown: &Arc<[usize]>, generation, id: &str| {
            cached_artist_selection(&artists, shown, generation, id)
        };
        assert_eq!(position(&shown, generation, "ar-1"), Some(3));
        assert_eq!(position(&shown, generation, "ar-1"), Some(3));
        assert_eq!(position(&shown, generation, "missing"), None);
        assert_eq!(position(&shown, generation, "ar-0"), Some(1));
        cache.clear();
        let reversed = cache.artists(&artists, ArtistSort::Name, true, "");
        assert_eq!(position(&reversed, cache.generation(), "ar-0"), Some(3));
        let filtered = cache.artists(&artists, ArtistSort::Name, true, "Beta");
        assert_eq!(position(&filtered, cache.generation(), "ar-0"), None);
    }
}

#[cfg(test)]
mod folder_ui_tests {
    use std::sync::Arc;

    use lyra_core::PlaylistFolder;
    use lyra_core::mock::MockCatalog;
    use rune::{Env, Runtime};

    use crate::app::{AccountUi, Lyra, Page, Saved};
    use crate::backend::Backend;

    fn folder(id: &str, name: &str, parent: Option<&str>, playlists: &[&str]) -> PlaylistFolder {
        PlaylistFolder {
            id: id.into(),
            name: name.into(),
            parent: parent.map(str::to_string),
            playlists: playlists.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    fn folder_runtime() -> Runtime<Lyra> {
        let mock = MockCatalog::default();
        mock.set_playlist_folders(vec![
            folder("p.rock", "Rock", None, &["pl-0"]),
            folder("p.old", "Old", Some("p.rock"), &["pl-1"]),
            folder("p.deep", "Deep", Some("p.old"), &["pl-2"]),
            folder("p.empty", "Empty", None, &[]),
            folder("p.pinned", "Only Pinned", None, &["pl-3"]),
        ]);
        let mut be = Backend::mock();
        be.catalog = Arc::new(mock);
        let mut app = Lyra::new(be, Saved::default());
        app.sync = true;
        app.boot();
        app.settings.account = AccountUi::SignedIn {
            storefront: "us".into(),
        };
        app.toggle_playlist_pin("pl-3");
        app.hydrate_playlist_folders();
        app.go(Page::Library(crate::app::LibTab::Playlists));
        Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default())
    }

    #[test]
    fn folder_browser_expands_at_all_depths_empty_and_pinned_and_back_collapse_work() {
        let mut rt = folder_runtime();
        for _ in 0..20 {
            rt.frame(0.02);
        }
        assert!(rt.find("playlist-folders-browser").is_some());
        assert!(rt.find("lib-folder-p.rock").is_some());
        assert!(rt.find("lib-folder-p.old").is_none(), "closed by default");
        assert!(
            rt.state.playlists_filter.text.is_empty(),
            "folder browser precedes the preserved flat list"
        );
        assert!(rt.find("lib-playlists-list").is_some() || rt.find("lib-playlists").is_some());

        rt.click("lib-folder-p.rock");
        rt.frame(0.02);
        assert!(rt.find("lib-folder-p.old").is_some());
        rt.click("lib-folder-p.old");
        rt.frame(0.02);
        assert!(rt.find("lib-folder-p.deep").is_some());
        rt.click("lib-folder-p.deep");
        rt.frame(0.02);
        // Correct library playlist IDs on the nested rows; the deep folder contains pl-2.
        assert!(rt.find("lib-folder-p.deep-pl-pl-2").is_some());
        rt.click("lib-folder-p.deep-pl-pl-2");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(rt.state.page, Page::Playlist("pl-2".into()));
        assert!(rt.state.is_playlist_folder_open("p.deep"));

        // History Back returns to the folder tree with expansion retained; collapse works.
        rt.click("back");
        for _ in 0..30 {
            rt.frame(0.02);
        }
        assert_eq!(rt.state.page, Page::Library(crate::app::LibTab::Playlists));
        assert!(rt.state.is_playlist_folder_open("p.deep"));
        rt.click("lib-folder-p.rock");
        rt.frame(0.02);
        assert!(!rt.state.is_playlist_folder_open("p.rock"));
        assert!(rt.find("lib-folder-p.old").is_none());

        // Empty folders show their explicit empty label when opened.
        rt.click("lib-folder-p.empty");
        rt.frame(0.02);
        assert!(rt.find("lib-folder-empty-p.empty").is_some());
        // Sidebar pins remain at the top and a folder with only a pinned playlist says so.
        assert!(rt.state.is_playlist_pinned("pl-3"));
        assert!(rt.find("nav-folder-p.pinned").is_some());
    }
}
