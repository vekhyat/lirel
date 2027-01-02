//! Content pages inside the main column: Home, New, Search, Library, Album, Playlist, Artist, Settings.

use std::borrow::Cow;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::f32::consts::PI;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use lyra_core::{Album, Availability, Item, Track};
use rune::{
    Align, Color, Cursor, El, GrowthSpec, ScrollSpec, Side, Transition, VirtualFill, col, el, row,
    text,
};

use crate::app::{Load, Lyra, Page, PageTransition};
use crate::i18n;
use crate::icons;
use crate::queue::Start;
use crate::search::{LibraryHit, LibrarySearchResults, SearchFilter, SearchScope, results_empty};
use crate::smart_playlist::SmartPlaylist;
use crate::sort::PlaylistSort;
use crate::theme::{self, Theme, fmt_time, fmt_total, parse_hex};
use crate::ui::artist;
use crate::ui::browse;
use crate::ui::kit::{
    self, ChildOpt, ItemRef, accent_btn, artwork, ic, icon_btn, item_card_ref, pin_fill, rise,
    section_title,
};
use crate::ui::menu::{self, MenuTarget};
use crate::ui::videos;
use crate::ui::{BOTTOM_CLEAR, INSET, TOP};

const PAD: f32 = 32.0;
const THUMBNAIL_SONG_ROW_H: f32 = 48.0;

fn page_pad(avail_w: f32) -> f32 {
    if avail_w < 700.0 { 20.0 } else { PAD }
}

/// Content width and the right inset. An open inspector reserves its own width so the
/// hero's title and Play button are not laid out underneath it.
fn column_box(avail_w: f32, pad: f32, panel_w: f32) -> (f32, f32) {
    let trail = if panel_w > 0.0 {
        (panel_w + INSET + 16.0).max(pad)
    } else {
        pad
    };
    ((avail_w - pad - trail).max(200.0), trail)
}

/// Current page in the main column, crossfading gently on navigation.
/// `own_frame`: Rune drew its own window frame (Settings offers the choice from it).
pub fn page(
    s: &Lyra,
    avail_w: f32,
    lead: f32,
    sidebar_docked: bool,
    panel_w: f32,
    own_frame: bool,
    t: Theme,
) -> El {
    let current = page_entry(
        s,
        &s.page,
        s.hero_match.as_deref(),
        false,
        avail_w,
        lead,
        sidebar_docked,
        panel_w,
        own_frame,
        t,
    );
    let staged_departing = s.active_flight_stage().map(|stage| {
        let el = page_entry(
            s,
            &stage.departing_page,
            stage.departing_hero_match.as_deref(),
            true,
            avail_w,
            lead,
            sidebar_docked,
            panel_w,
            own_frame,
            t,
        );
        (stage.departing_page.key(), el)
    });
    keyed(s, current, staged_departing, t)
}

#[allow(clippy::too_many_arguments)]
fn page_entry(
    s: &Lyra,
    target_page: &Page,
    hero_match: Option<&str>,
    is_departing_stage: bool,
    avail_w: f32,
    lead: f32,
    sidebar_docked: bool,
    panel_w: f32,
    own_frame: bool,
    t: Theme,
) -> El {
    let pad = page_pad(avail_w);
    let (w, trail) = column_box(avail_w, pad, panel_w);
    let body = match target_page {
        Page::Home => home(s, w, t),
        Page::Browse => browse::new_page(s, w, t),
        Page::Radio => super::radio::page(s, w, t),
        Page::Search => search(s, w, sidebar_docked, t),
        Page::Genre(id) => browse::genre_page(s, id, w, t),
        Page::Library(tab) => super::library::page(s, *tab, w, t),
        Page::Album(id) => {
            return album_page(
                s,
                target_page,
                id,
                hero_match,
                is_departing_stage,
                lead,
                pad,
                trail,
                w,
                t,
            );
        }
        Page::Playlist(id) => {
            return playlist_page(
                s,
                target_page,
                id,
                hero_match,
                is_departing_stage,
                lead,
                pad,
                trail,
                w,
                t,
            );
        }
        Page::SmartPlaylist(id) => super::smart_playlist::page(s, id, w, t),
        Page::Artist(id) => return artist::page(s, id, lead + pad, trail, w, t),
        Page::Settings => super::settings::page(s, w, own_frame, t),
    };
    scroller(s, body, lead, pad, trail, is_departing_stage)
}

const PAGE_ENTER_X: f32 = 16.0;
const PAGE_EXIT_X: f32 = 12.0;
const PAGE_NEUTRAL_Y: f32 = 8.0;

fn page_transitions(dir: PageTransition, reduced_motion: bool) -> (Transition, Transition) {
    if reduced_motion {
        return (Transition::opacity(), Transition::opacity());
    }
    match dir {
        PageTransition::Neutral => (
            Transition::offset(0.0, PAGE_NEUTRAL_Y).combined(Transition::opacity()),
            Transition::opacity(),
        ),
        PageTransition::Forward => (
            Transition::offset(PAGE_ENTER_X, 0.0).combined(Transition::opacity()),
            Transition::offset(-PAGE_EXIT_X, 0.0).combined(Transition::opacity()),
        ),
        PageTransition::Backward => (
            Transition::offset(-PAGE_ENTER_X, 0.0).combined(Transition::opacity()),
            Transition::offset(PAGE_EXIT_X, 0.0).combined(Transition::opacity()),
        ),
    }
}

fn keyed(s: &Lyra, e: El, staged_departing: Option<(String, El)>, t: Theme) -> El {
    let reduced = t.reduced_motion || s.reduce_motion;
    let (enter, exit) = page_transitions(s.page_transition, reduced);
    let (fade_in, fade_out) = theme::page_fade();
    // The artist photo flies in place under the caption. A parent fade or
    // slide would hide it or pull it away from the card on the first frame.
    let (enter, fade_in, exit_fade) = if !reduced
        && s.page_transition == PageTransition::Forward
        && matches!(s.page, Page::Artist(_))
        && s.hero_match
            .as_ref()
            .is_some_and(|mid| !s.is_match_suppressed(mid))
    {
        (
            Transition::opacity(),
            rune::Anim::INSTANT,
            rune::Anim::INSTANT,
        )
    } else {
        (enter, fade_in, fade_out)
    };
    let wrap = |key: String, child: El| {
        pin_fill(el().key(format!("page-{key}")))
            .motion(theme::GLIDE)
            .transition(enter)
            .transition_motion(theme::GLIDE, theme::GLIDE_EXIT)
            .transition_opacity_motion(fade_in, fade_out)
            .child(child)
    };
    let mut stage = pin_fill(el().key("page-stage"))
        .child_exit(exit)
        .child_exit_motion(theme::GLIDE_EXIT)
        .child_exit_opacity_motion(exit_fade)
        .child(wrap(s.page.key(), e));
    if let Some((dep_key, dep_el)) = staged_departing
        && dep_key != s.page.key()
    {
        stage = stage.child(wrap(dep_key, dep_el));
    }
    stage
}

/// Tracks the active page's live scroll offset/max/viewport without rebuilding the view during
/// 120 Hz scrolling, and cancels any pending async Back/Forward restore on direct user scroll.
fn follow_page_scroll(s: &Lyra) -> impl Fn(rune::ScrollPos) + 'static {
    let live = Rc::clone(&s.live_scroll);
    let seq = s.page_seq();
    move |at| {
        let mut st = live.get();
        if st.seq != seq {
            return;
        }
        st.offset_y = f64::from(at.offset[1]).max(0.0);
        st.max_y = f64::from(at.max[1]).max(0.0);
        st.viewport_h = at.viewport[1].max(0.0);
        if matches!(
            at.source,
            rune::ScrollSource::Direct | rune::ScrollSource::Momentum
        ) {
            st.user_scrolled = true;
        }
        live.set(st);
    }
}

pub(super) fn attach_scroll_restore_body(s: &Lyra, body: El, is_departing_stage: bool) -> El {
    if is_departing_stage {
        return body;
    }
    let Some(pending) = s.active_pending_scroll() else {
        return body;
    };
    let seq = pending.page_seq;
    let target_y = pending.target_y;
    let anchor = Lyra::scroll_anchor_key(seq);
    body.on_layout_tx(move |s: &mut Lyra, [_, _, _, body_h], tx: &mut rune::Tx| {
        if s.page_seq() != seq {
            tx.live_only();
            return;
        }
        let Some(pending) = s.active_pending_scroll() else {
            tx.live_only();
            return;
        };
        let staged = pending.flight_stage.is_some();
        let st = s.live_scroll.get();
        if st.seq == seq && st.user_scrolled {
            s.clear_pending_scroll_restore(seq);
            return;
        }
        let layout_max = if st.viewport_h > 0.0 {
            (f64::from(body_h) - f64::from(st.viewport_h)).max(0.0)
        } else {
            0.0
        };
        let max_y = st.max_y.max(layout_max);
        if staged {
            if let Some(y) = s.finish_flight_stage(seq) {
                tx.animated();
                if (st.offset_y - y).abs() > 1.5 {
                    tx.scroll_to_instant_f64(anchor.clone(), 0.0, y);
                }
            }
            if max_y + 1.0 >= target_y && (st.offset_y - target_y).abs() <= 1.5 {
                s.clear_pending_scroll_restore(seq);
            }
            return;
        }
        if max_y + 1.0 >= target_y {
            if (st.offset_y - target_y).abs() > 1.5 {
                tx.scroll_to_instant_f64(anchor.clone(), 0.0, target_y);
            }
            s.clear_pending_scroll_restore(seq);
        } else if !s.is_current_page_loading() {
            if max_y > 0.5 && (st.offset_y - max_y).abs() > 1.5 {
                tx.scroll_to_instant_f64(anchor.clone(), 0.0, target_y);
            }
            s.clear_pending_scroll_restore(seq);
        } else {
            tx.live_only();
        }
    })
}

pub(super) fn attach_scroll_restore_viewport(
    s: &Lyra,
    mut viewport: El,
    is_departing_stage: bool,
) -> El {
    if is_departing_stage {
        return viewport;
    }
    let seq = s.page_seq();
    viewport = viewport
        .chain_scroll_offset(super::caption::follow_scroll(s))
        .chain_scroll_offset(follow_page_scroll(s));

    let pending = s.active_pending_scroll();
    let suppressed = s
        .suppressed_return_match
        .as_ref()
        .is_some_and(|(s_seq, _)| *s_seq == seq);

    if pending.is_none() && !suppressed {
        return viewport;
    }

    let anchor_key = Lyra::scroll_anchor_key(seq);
    let target_y = pending.map(|p| p.target_y);
    let staged = pending.is_some_and(|p| p.flight_stage.is_some());
    let loading = s.is_current_page_loading();

    viewport = viewport.child(
        el().key(anchor_key.clone())
            .pin(Some(0.0), Some(0.0), None, None)
            .size(0.0, 0.0)
            .a11y_hidden(),
    );

    if pending.is_some() {
        viewport = viewport.on_wheel(move |s: &mut Lyra, e: rune::WheelEvent, _| {
            if e.dy.is_finite() && e.dy.abs() > e.dx.abs() && e.dy.abs() > 0.0 {
                s.note_user_scroll_intent(seq);
            }
            false
        });
    }

    let mount_anchor = anchor_key.clone();
    viewport = viewport.on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
        if s.page_seq() != seq {
            tx.live_only();
            return;
        }
        let mut mutated = false;
        if s.clear_suppressed_return_match(seq) {
            tx.instant();
            mutated = true;
        }
        if let Some(y) = target_y {
            let st = s.live_scroll.get();
            if st.seq == seq && st.user_scrolled {
                if s.clear_pending_scroll_restore(seq) {
                    mutated = true;
                }
            } else if !s.is_current_page_loading() {
                if staged {
                    s.note_stage_scroll_requested(seq);
                }
                tx.scroll_to_instant_f64(mount_anchor.clone(), 0.0, y);
            }
        }
        if !mutated {
            tx.live_only();
        }
    });

    if let Some(y) = target_y
        && !loading
        && !staged
    {
        let ready_anchor = anchor_key;
        viewport = viewport.child(
            el().key(format!("scroll-ready-{seq}"))
                .pin(Some(0.0), Some(0.0), None, None)
                .size(0.0, 0.0)
                .a11y_hidden()
                .on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
                    if s.page_seq() != seq {
                        tx.live_only();
                        return;
                    }
                    let st = s.live_scroll.get();
                    if st.seq == seq && st.user_scrolled {
                        s.clear_pending_scroll_restore(seq);
                        return;
                    }
                    if (st.offset_y - y).abs() > 1.5 {
                        tx.scroll_to_instant_f64(ready_anchor.clone(), 0.0, y);
                    }
                    // If details failed the summary did not resize, so there may be
                    // no layout callback to finish the restore. A full page still
                    // needs the anchor through the return transition.
                    if let Page::Artist(id) = &s.page
                        && matches!(s.artists.get(id), Some(Load::Ready(a)) if a.partial)
                    {
                        s.clear_pending_scroll_restore(seq);
                    }
                    tx.live_only();
                }),
        );
    }

    viewport
}

fn scroller(
    s: &Lyra,
    content: El,
    lead: f32,
    pad: f32,
    trail: f32,
    is_departing_stage: bool,
) -> El {
    let instant_reflow = matches!(
        s.page,
        Page::Library(crate::app::LibTab::Songs) | Page::SmartPlaylist(_)
    );
    let mut body = col()
        .key("scroll-body")
        .w_full()
        .pl(lead + pad)
        .pr(trail)
        .pt(TOP + 8.0)
        .pb(BOTTOM_CLEAR);
    if instant_reflow {
        body = body.motion(rune::Spring::NONE);
    }
    let body = attach_scroll_restore_body(s, body.child(content), is_departing_stage);
    let viewport = col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(body);
    attach_scroll_restore_viewport(s, viewport, is_departing_stage)
}

pub(super) fn page_header(title: &str, subtitle: Option<&str>, t: Theme) -> El {
    kit::page_header(title, subtitle, t)
}

pub(super) fn loading(key: &str, t: Theme) -> El {
    kit::loading_cards(key, t)
}

pub(crate) fn failed(key: &str, msg: &str, t: Theme) -> El {
    kit::failed_state(key, &icons::CLOSE, tr!("page.load_failed"), msg, true, t)
}

/// Horizontal scrolling shelf of square album/playlist cards.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf(
    s: &Lyra,
    key: &str,
    title: &str,
    items: &[Item],
    card: f32,
    width: f32,
    feature_first_album: bool,
    i: usize,
    t: Theme,
) -> El {
    shelf_iter(
        s,
        key,
        title,
        items.iter().map(ItemRef::from),
        card,
        width,
        feature_first_album,
        true,
        i,
        t,
    )
}

const VIRTUAL_SHELF_MIN: usize = 24;
const VIRTUAL_GRID_MIN: usize = 32;

trait ShelfSource {
    fn count(&self) -> usize;
    fn item<'a>(&'a self, s: &'a Lyra, index: usize) -> Option<ItemRef<'a>>;
}

struct ShelfAt<F> {
    count: usize,
    item_at: F,
}

impl<F> ShelfSource for ShelfAt<F>
where
    F: for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>>,
{
    fn count(&self) -> usize {
        self.count
    }

    fn item<'a>(&'a self, s: &'a Lyra, index: usize) -> Option<ItemRef<'a>> {
        (self.item_at)(s, index)
    }
}

fn state_source<F>(count: usize, item_at: F) -> Rc<dyn ShelfSource>
where
    F: for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>> + 'static,
{
    Rc::new(ShelfAt { count, item_at })
}

struct HomeShelfSource {
    shelf_index: usize,
    count: usize,
}

impl ShelfSource for HomeShelfSource {
    fn count(&self) -> usize {
        self.count
    }

    fn item<'a>(&'a self, s: &'a Lyra, index: usize) -> Option<ItemRef<'a>> {
        s.home
            .ready()
            .and_then(|shelves| shelves.get(self.shelf_index))
            .and_then(|sh| sh.items.get(index))
            .map(ItemRef::from)
    }
}

#[derive(Clone, Copy)]
enum SearchShelfKind {
    Albums,
    Artists,
    Playlists,
    Stations,
}

struct SearchStateSource {
    count: usize,
    kind: SearchShelfKind,
}

impl ShelfSource for SearchStateSource {
    fn count(&self) -> usize {
        self.count
    }

    fn item<'a>(&'a self, s: &'a Lyra, index: usize) -> Option<ItemRef<'a>> {
        let r = s.results.ready()?;
        match self.kind {
            SearchShelfKind::Albums => r.albums.get(index).map(ItemRef::Album),
            SearchShelfKind::Artists => r.artists.get(index).map(ItemRef::Artist),
            SearchShelfKind::Playlists => r.playlists.get(index).map(ItemRef::Playlist),
            SearchShelfKind::Stations => r.stations.get(index).map(ItemRef::Station),
        }
    }
}

struct SearchArcSource {
    results: Arc<LibrarySearchResults>,
    count: usize,
    kind: SearchShelfKind,
}

impl ShelfSource for SearchArcSource {
    fn count(&self) -> usize {
        self.count
    }

    fn item<'a>(&'a self, _: &'a Lyra, index: usize) -> Option<ItemRef<'a>> {
        let r = &self.results.results;
        match self.kind {
            SearchShelfKind::Albums => r.albums.get(index).map(ItemRef::Album),
            SearchShelfKind::Artists => r.artists.get(index).map(ItemRef::Artist),
            SearchShelfKind::Playlists => r.playlists.get(index).map(ItemRef::Playlist),
            SearchShelfKind::Stations => r.stations.get(index).map(ItemRef::Station),
        }
    }
}

struct ShelfMeta {
    unique: Rc<[bool]>,
    featured_idx: Option<usize>,
    ids_hash: u64,
}

fn hash_artwork_ref(h: &mut DefaultHasher, art: Option<&lyra_core::Artwork>) {
    match art {
        Some(a) => {
            1u8.hash(h);
            a.url_template.hash(h);
            a.width.hash(h);
            a.height.hash(h);
            a.bg_color.hash(h);
            a.text_color1.hash(h);
            a.text_color2.hash(h);
        }
        None => 0u8.hash(h),
    }
}

fn hash_item_ref(h: &mut DefaultHasher, it: ItemRef<'_>) {
    match it {
        ItemRef::Album(_) => 0u8,
        ItemRef::Playlist(_) => 1u8,
        ItemRef::Artist(_) => 2u8,
        ItemRef::Station(_) => 3u8,
        ItemRef::Track(_) => 4u8,
    }
    .hash(h);
    it.id().hash(h);
    it.title().hash(h);
    it.subtitle().hash(h);
    hash_artwork_ref(h, it.artwork());
    match it {
        ItemRef::Album(a) => {
            a.explicit.hash(h);
            a.in_library.hash(h);
            a.artist_id.hash(h);
            a.tracks.len().hash(h);
            a.tracks.first().map(|t| t.id.as_str()).hash(h);
        }
        ItemRef::Playlist(p) => {
            p.is_library.hash(h);
            p.in_library.hash(h);
            p.can_edit.hash(h);
            p.is_favorites.hash(h);
            p.tracks.len().hash(h);
            p.tracks.first().map(|t| t.id.as_str()).hash(h);
        }
        ItemRef::Artist(a) => {
            a.partial.hash(h);
            a.genre.hash(h);
            a.favorite.hash(h);
        }
        ItemRef::Station(st) => {
            st.is_live.hash(h);
            st.tagline.hash(h);
        }
        ItemRef::Track(t) => {
            match t.availability {
                Availability::Available => 0u8,
                Availability::Unavailable => 1u8,
                Availability::Unreleased => 2u8,
            }
            .hash(h);
            t.playable().hash(h);
            t.is_music_video.hash(h);
            t.explicit.hash(h);
            t.in_library.hash(h);
            t.album_id.hash(h);
            t.artist_id.hash(h);
            t.duration_ms.hash(h);
        }
    }
}

fn shelf_meta<'a>(
    source: &'a dyn ShelfSource,
    s: &'a Lyra,
    feature_first_album: bool,
) -> ShelfMeta {
    let count = source.count();
    let mut unique = Vec::with_capacity(count);
    let mut seen: HashSet<&'a str> = HashSet::with_capacity(count);
    let mut featured_idx = None;
    let mut ids = DefaultHasher::new();
    for idx in 0..count {
        let Some(it) = source.item(s, idx) else {
            unique.push(false);
            idx.hash(&mut ids);
            0u8.hash(&mut ids);
            continue;
        };
        let id = it.id();
        let is_unique = !id.trim().is_empty() && seen.insert(id);
        if feature_first_album && featured_idx.is_none() && it.is_album() {
            featured_idx = Some(idx);
        }
        idx.hash(&mut ids);
        hash_item_ref(&mut ids, it);
        unique.push(is_unique);
    }
    let mut framed = DefaultHasher::new();
    count.hash(&mut framed);
    ids.finish().hash(&mut framed);
    ShelfMeta {
        unique: Rc::from(unique),
        featured_idx,
        ids_hash: framed.finish(),
    }
}

fn attach_flight_stage_fallback(s: &Lyra, card_el: El) -> El {
    if !s.flight_stage_fallback_mount() {
        return card_el;
    }
    let seq = s.page_seq();
    card_el.on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
        if let Some(target_y) = s.finish_flight_stage(seq) {
            tx.animated();
            tx.scroll_to_instant_f64(Lyra::scroll_anchor_key(seq), 0.0, target_y);
        } else {
            tx.live_only();
        }
    })
}

/// Shelf builder accepting any exact-size iterator of [`ItemRef`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf_iter<'a, I>(
    s: &Lyra,
    key: &str,
    title: &str,
    items: I,
    card: f32,
    width: f32,
    feature_first_album: bool,
    expandable: bool,
    i: usize,
    t: Theme,
) -> El
where
    I: IntoIterator<Item = ItemRef<'a>>,
    I::IntoIter: ExactSizeIterator,
{
    let iter = items.into_iter();
    let count = iter.len();
    let card = shelf_card_width(card, width);
    let expanded = expandable && s.expanded_shelf.as_deref() == Some(key);
    let hdr = shelf_header(key, title, expandable, expanded, count, card, width, t);
    let body = if expanded {
        grid_iter_scoped(s, "expanded-grid", key, iter, width, true, t)
    } else {
        let mut strip = row()
            .key("strip")
            .gap(18.0)
            .pb(8.0)
            .pt(4.0)
            .pr(if expandable { PAD } else { 8.0 });
        let mut featured_used = false;
        let mut seen = HashSet::with_capacity(count);
        for (idx, it) in iter.enumerate() {
            let unique = !it.id().trim().is_empty() && seen.insert(it.id());
            let featured = if feature_first_album && !featured_used && it.is_album() {
                featured_used = true;
                Some("featured")
            } else {
                None
            };
            let dup_key =
                (featured.is_none() && !unique).then(|| format!("card-{key}-{}#{idx}", it.id()));
            let key_override = featured.or(dup_key.as_deref());
            strip = strip.child(kit::item_card_ref_guarded(
                s,
                it,
                key,
                card,
                key_override,
                unique,
                t,
            ));
        }
        kit::horizontal_strip("strip-scroll", strip, 20.0)
    };
    rise(col().key(key).w_full().gap(10.0).child(hdr).child(body), i)
}

/// Live-indexed shelf builder. Large state-backed shelves window with [`El::virtual_cols`];
/// small ones keep the original eager rendering exact.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf_iter_at<F>(
    s: &Lyra,
    key: &str,
    title: &str,
    count: usize,
    item_at: F,
    card: f32,
    width: f32,
    feature_first_album: bool,
    expandable: bool,
    i: usize,
    t: Theme,
) -> El
where
    F: for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>> + 'static,
{
    let source = state_source(count, item_at);
    shelf_from_source(
        s,
        key,
        title,
        source,
        card,
        width,
        feature_first_album,
        expandable,
        i,
        t,
    )
}

#[allow(clippy::too_many_arguments)]
fn shelf_from_source(
    s: &Lyra,
    key: &str,
    title: &str,
    source: Rc<dyn ShelfSource>,
    card: f32,
    width: f32,
    feature_first_album: bool,
    expandable: bool,
    i: usize,
    t: Theme,
) -> El {
    let count = source.count();
    let card = shelf_card_width(card, width);
    let expanded = expandable && s.expanded_shelf.as_deref() == Some(key);
    let hdr = shelf_header(key, title, expandable, expanded, count, card, width, t);
    let meta = shelf_meta(&*source, s, feature_first_album);
    let body = if expanded {
        grid_from_source(
            s,
            "expanded-grid",
            key,
            Rc::clone(&source),
            &meta,
            width,
            true,
            t,
        )
    } else if count == 0 {
        let strip = row()
            .key("strip")
            .gap(18.0)
            .pb(8.0)
            .pt(4.0)
            .pr(if expandable { PAD } else { 8.0 });
        kit::horizontal_strip("strip-scroll", strip, 20.0)
    } else if count >= VIRTUAL_SHELF_MIN {
        shelf_virtual_strip(
            key,
            count,
            card,
            width,
            expandable,
            feature_first_album,
            &meta,
            t,
            Rc::clone(&source),
        )
    } else {
        shelf_original_strip(
            s,
            &*source,
            count,
            key,
            card,
            expandable,
            feature_first_album,
            t,
        )
    };
    rise(col().key(key).w_full().gap(10.0).child(hdr).child(body), i)
}

#[allow(clippy::too_many_arguments)]
fn shelf_original_strip<'a>(
    s: &'a Lyra,
    source: &'a dyn ShelfSource,
    count: usize,
    key: &str,
    card: f32,
    expandable: bool,
    feature_first_album: bool,
    t: Theme,
) -> El {
    let mut strip = row()
        .key("strip")
        .gap(18.0)
        .pb(8.0)
        .pt(4.0)
        .pr(if expandable { PAD } else { 8.0 });
    let mut featured_used = false;
    let mut seen: HashSet<&'a str> = HashSet::with_capacity(count);
    for idx in 0..count {
        let Some(it) = source.item(s, idx) else {
            continue;
        };
        let unique = !it.id().trim().is_empty() && seen.insert(it.id());
        let featured = if feature_first_album && !featured_used && it.is_album() {
            featured_used = true;
            Some("featured")
        } else {
            None
        };
        let dup_key =
            (featured.is_none() && !unique).then(|| format!("card-{key}-{}#{idx}", it.id()));
        let key_override = featured.or(dup_key.as_deref());
        strip = strip.child(kit::item_card_ref_guarded(
            s,
            it,
            key,
            card,
            key_override,
            unique,
            t,
        ));
    }
    kit::horizontal_strip("strip-scroll", strip, 20.0)
}

#[allow(clippy::too_many_arguments)]
fn shelf_virtual_strip(
    key: &str,
    count: usize,
    card: f32,
    width: f32,
    expandable: bool,
    feature_first_album: bool,
    meta: &ShelfMeta,
    t: Theme,
    source: Rc<dyn ShelfSource>,
) -> El {
    let key_scope: Rc<str> = Rc::from(key);
    let build_scope = Rc::clone(&key_scope);
    let key_source = Rc::clone(&source);
    let build_source = Rc::clone(&source);
    let unique = Rc::clone(&meta.unique);
    let build_unique = Rc::clone(&meta.unique);
    let featured_idx = meta.featured_idx;
    let version = (
        crate::i18n::revision(),
        card.to_bits(),
        width.to_bits(),
        feature_first_album,
        featured_idx,
        meta.ids_hash,
    );
    let strip = row()
        .key("strip")
        .gap(18.0)
        .pb(8.0)
        .pt(4.0)
        .pr(if expandable { PAD } else { 8.0 })
        .virtual_cols(
            count,
            card,
            move |s: &Lyra, idx| {
                let Some(item) = key_source.item(s, idx) else {
                    return Cow::Owned(format!("card-{}-missing-{idx}", key_scope.as_ref()));
                };
                if featured_idx == Some(idx) {
                    Cow::Borrowed("featured")
                } else if unique.get(idx).copied().unwrap_or(false) {
                    Cow::Owned(format!("card-{}-{}", key_scope.as_ref(), item.id()))
                } else {
                    Cow::Owned(format!("card-{}-{}#{idx}", key_scope.as_ref(), item.id()))
                }
            },
            move |s: &Lyra, idx| {
                let Some(it) = build_source.item(s, idx) else {
                    return el();
                };
                let unique = build_unique.get(idx).copied().unwrap_or(false);
                let featured = (featured_idx == Some(idx)).then_some("featured");
                let dup_key = (featured.is_none() && !unique)
                    .then(|| format!("card-{}-{}#{idx}", build_scope.as_ref(), it.id()));
                let key_override = featured.or(dup_key.as_deref());
                let card_el = kit::item_card_ref_guarded(
                    s,
                    it,
                    build_scope.as_ref(),
                    card,
                    key_override,
                    unique,
                    t,
                );
                attach_flight_stage_fallback(s, card_el)
            },
        )
        .virtual_rows_version(version)
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy);
    kit::horizontal_strip("strip-scroll", strip, 20.0)
}

fn shelf_card_width(card: f32, width: f32) -> f32 {
    if width < 460.0 {
        card.min(((width - 18.0) / 2.2).max(132.0))
    } else {
        card
    }
}

#[allow(clippy::too_many_arguments)]
fn shelf_header(
    key: &str,
    title: &str,
    expandable: bool,
    expanded: bool,
    count: usize,
    card: f32,
    width: f32,
    t: Theme,
) -> El {
    let mut hdr = row().w_full().min_w(0.0).center_y().gap(8.0).child(
        section_title(title, t)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    if expandable && count as f32 * (card + 18.0) > width + 18.0 {
        let id = key.to_owned();
        let label = if expanded {
            tr!("action.show_less")
        } else {
            tr!("action.see_all")
        };
        hdr = hdr.child(
            row()
                .key("expand")
                .gap(3.0)
                .center_y()
                .px(6.0)
                .py(3.0)
                .radius(5.0)
                .hover(t.hover)
                .press(t.press)
                .role("button")
                .label(label)
                .focusable(true)
                .on_press(move |s: &mut Lyra| s.expanded_shelf = (!expanded).then(|| id.clone()))
                .child(text(label).font(theme::SMALL).color(t.text2))
                .child(ic(&icons::CHEVRON_RIGHT, 12.0, t.text3)),
        );
    }
    hdr
}

/// Home shelf whose horizontal strip windows its cards. Only cards near the strip viewport are
/// built, laid out and shaped; horizontal scrolling takes Rune's remount fast path without
/// rebuilding the page. The expanded grid above remains a separate full layout.
#[allow(clippy::too_many_arguments)]
fn home_shelf(
    s: &Lyra,
    shelf_index: usize,
    key: &str,
    title: &str,
    items: &[Item],
    card: f32,
    width: f32,
    feature_first_album: bool,
    t: Theme,
) -> El {
    let card = shelf_card_width(card, width);
    let count = items.len();
    let expanded = s.expanded_shelf.as_deref() == Some(key);
    let hdr = shelf_header(key, title, true, expanded, count, card, width, t);
    let body = if expanded {
        let source: Rc<dyn ShelfSource> = Rc::new(HomeShelfSource { shelf_index, count });
        let meta = shelf_meta(&*source, s, false);
        grid_from_source(s, "expanded-grid", key, source, &meta, width, true, t)
    } else if items.is_empty() {
        let strip = row().key("strip").gap(18.0).pb(8.0).pt(4.0).pr(PAD);
        kit::horizontal_strip("strip-scroll", strip, 20.0)
    } else {
        // Precompute per-index uniqueness for key/action stability and a version covering the
        // exact row keys (item id + position), so horizontal scroll remounts never rehash rows.
        let mut seen = HashSet::with_capacity(count);
        let mut unique = Vec::with_capacity(count);
        let mut featured_idx = None;
        let mut hasher = DefaultHasher::new();
        count.hash(&mut hasher);
        for (idx, item) in items.iter().enumerate() {
            let id = item.id();
            unique.push(!id.trim().is_empty() && seen.insert(id));
            if feature_first_album && featured_idx.is_none() && matches!(item, Item::Album(_)) {
                featured_idx = Some(idx);
            }
            idx.hash(&mut hasher);
            id.hash(&mut hasher);
        }
        let build_unique: Arc<[bool]> = Arc::from(unique);
        let version = (
            crate::i18n::revision(),
            card.to_bits(),
            width.to_bits(),
            featured_idx,
            hasher.finish(),
        );
        let key_unique = Arc::clone(&build_unique);
        let build_scope = key.to_owned();
        let key_scope = build_scope.clone();
        let strip = row()
            .key("strip")
            .gap(18.0)
            .pb(8.0)
            .pt(4.0)
            .pr(PAD)
            .virtual_cols(
                count,
                card,
                move |s: &Lyra, idx| {
                    let id = s
                        .home
                        .ready()
                        .and_then(|shelves| shelves.get(shelf_index))
                        .and_then(|sh| sh.items.get(idx))
                        .map(|item| item.id())
                        .unwrap_or("");
                    if featured_idx == Some(idx) {
                        Cow::Borrowed("featured")
                    } else if key_unique[idx] {
                        Cow::Owned(format!("card-{key_scope}-{id}"))
                    } else {
                        Cow::Owned(format!("card-{key_scope}-{id}#{idx}"))
                    }
                },
                move |s: &Lyra, idx| {
                    let Some(item) = s
                        .home
                        .ready()
                        .and_then(|shelves| shelves.get(shelf_index))
                        .and_then(|sh| sh.items.get(idx))
                    else {
                        return el();
                    };
                    let it = ItemRef::from(item);
                    let unique = build_unique.get(idx).copied().unwrap_or(false);
                    let featured = (featured_idx == Some(idx)).then_some("featured");
                    let dup_key = (featured.is_none() && !unique)
                        .then(|| format!("card-{build_scope}-{}#{idx}", it.id()));
                    let key_override = featured.or(dup_key.as_deref());
                    let mut card_el = kit::item_card_ref_guarded(
                        s,
                        it,
                        &build_scope,
                        card,
                        key_override,
                        unique,
                        t,
                    );
                    if s.flight_stage_fallback_mount() {
                        let seq = s.page_seq();
                        card_el = card_el.on_mount(move |s: &mut Lyra, tx: &mut rune::Tx| {
                            if let Some(target_y) = s.finish_flight_stage(seq) {
                                tx.animated();
                                tx.scroll_to_instant_f64(
                                    Lyra::scroll_anchor_key(seq),
                                    0.0,
                                    target_y,
                                );
                            } else {
                                tx.live_only();
                            }
                        });
                    }
                    card_el
                },
            )
            .virtual_rows_version(version)
            .virtual_overscan(1.0, 0.5)
            .virtual_fill(VirtualFill::Lazy);
        kit::horizontal_strip("strip-scroll", strip, 20.0)
    };
    rise(
        col().key(key).w_full().gap(10.0).child(hdr).child(body),
        shelf_index,
    )
}

/// Reads items live by index from state, so large shelves can window
/// without cloning their payloads. Small shelves keep the original eager rendering.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shelf_row_at<F>(
    s: &Lyra,
    key: &str,
    title: &str,
    count: usize,
    item_at: F,
    card: f32,
    width: f32,
    i: usize,
    t: Theme,
) -> El
where
    F: for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>> + 'static,
{
    shelf_iter_at(
        s, key, title, count, item_at, card, width, false, true, i, t,
    )
}

/// Keep the original grid at the default zoom. On either side, gain or
/// lose columns while keeping the smallest card usable on narrow windows.
pub(super) fn library_grid(w: f32, zoom: i8) -> (usize, f32, f32) {
    let base = kit::grid_metrics(w, 18.0, 210.0);
    if zoom == 0 {
        return base;
    }
    let (normal, _, gap) = base;
    let target = normal as f32 / 1.22_f32.powi(zoom.clamp(-2, 2).into());
    let most = ((w + gap) / (112.0 + gap)).floor().max(1.0);
    let cols = if zoom > 0 {
        target.floor()
    } else {
        target.ceil()
    }
    .clamp(1.0, most);
    let card = ((w + gap) / cols - gap).floor().min(318.0);
    (cols as usize, card, gap)
}

pub(super) fn grid_iter<'a>(
    s: &Lyra,
    key: &str,
    items: impl IntoIterator<Item = ItemRef<'a>>,
    w: f32,
    t: Theme,
) -> El {
    grid_iter_scoped(s, key, key, items, w, false, t)
}

fn grid_iter_scoped<'a>(
    s: &Lyra,
    container_key: &str,
    first_row_scope: &str,
    items: impl IntoIterator<Item = ItemRef<'a>>,
    w: f32,
    skip_first_row_rise: bool,
    t: Theme,
) -> El {
    let library = matches!(s.page, Page::Library(_));
    let zoom = if library { s.library_sort.grid_zoom } else { 0 };
    let (cols, card, gap) = library_grid(w, zoom);
    let mut g = row()
        .key(container_key)
        .w_full()
        .flex_wrap()
        .gaps(24.0, gap);
    if library {
        g = g.on_magnify(Lyra::magnify_grid);
    }
    let iter = items.into_iter();
    let mut seen = HashSet::with_capacity(iter.size_hint().0);
    let share_first_row = first_row_scope != container_key;
    for (i, it) in iter.enumerate() {
        let unique = !it.id().trim().is_empty() && seen.insert(it.id());
        let in_first_row = i < cols;
        let scope = if share_first_row && in_first_row {
            first_row_scope
        } else {
            container_key
        };
        let dup_key = (!unique).then(|| format!("card-{scope}-{}#{i}", it.id()));
        let card_el = kit::item_card_ref_guarded(s, it, scope, card, dup_key.as_deref(), unique, t);
        let child = if skip_first_row_rise && in_first_row {
            card_el
        } else {
            let step = if skip_first_row_rise { i - cols } else { i };
            rise(card_el, step.min(10))
        };
        g = g.child(child);
    }
    g
}

#[allow(clippy::too_many_arguments)]
fn grid_from_source(
    s: &Lyra,
    container_key: &str,
    first_row_scope: &str,
    source: Rc<dyn ShelfSource>,
    meta: &ShelfMeta,
    w: f32,
    skip_first_row_rise: bool,
    t: Theme,
) -> El {
    let library = matches!(s.page, Page::Library(_));
    let zoom = if library { s.library_sort.grid_zoom } else { 0 };
    let (cols, card, gap) = library_grid(w, zoom);
    let count = source.count();
    if count < VIRTUAL_GRID_MIN {
        let mut g = row()
            .key(container_key)
            .w_full()
            .flex_wrap()
            .gaps(24.0, gap);
        if library {
            g = g.on_magnify(Lyra::magnify_grid);
        }
        let share_first_row = first_row_scope != container_key;
        for idx in 0..count {
            let Some(it) = source.item(s, idx) else {
                continue;
            };
            let unique = meta.unique.get(idx).copied().unwrap_or(false);
            let in_first_row = idx < cols;
            let scope = if share_first_row && in_first_row {
                first_row_scope
            } else {
                container_key
            };
            let dup_key = (!unique).then(|| format!("card-{scope}-{}#{idx}", it.id()));
            let card_el =
                kit::item_card_ref_guarded(s, it, scope, card, dup_key.as_deref(), unique, t);
            let child = if skip_first_row_rise && in_first_row {
                card_el
            } else {
                let step = if skip_first_row_rise { idx - cols } else { idx };
                rise(card_el, step.min(10))
            };
            g = g.child(child);
        }
        return g;
    }
    grid_items_scoped_source(
        s,
        container_key,
        first_row_scope,
        source,
        meta,
        w,
        skip_first_row_rise,
        t,
    )
}

#[allow(clippy::too_many_arguments)]
fn grid_items_scoped_source(
    s: &Lyra,
    container_key: &str,
    first_row_scope: &str,
    source: Rc<dyn ShelfSource>,
    meta: &ShelfMeta,
    w: f32,
    skip_first_row_rise: bool,
    t: Theme,
) -> El {
    let library = matches!(s.page, Page::Library(_));
    let zoom = if library { s.library_sort.grid_zoom } else { 0 };
    let (cols, card, gap) = library_grid(w, zoom);
    let count = source.count();
    let share_first_row = first_row_scope != container_key;
    let container: Rc<str> = Rc::from(container_key);
    let first_scope: Rc<str> = Rc::from(first_row_scope);
    let version = (
        cols,
        w.to_bits(),
        card.to_bits(),
        skip_first_row_rise,
        meta.ids_hash,
        container.as_ref(),
        first_scope.as_ref(),
    );
    let key_container = Rc::clone(&container);
    let key_first = Rc::clone(&first_scope);
    let key_source = Rc::clone(&source);
    let key_unique = Rc::clone(&meta.unique);
    let missing_scope = Rc::clone(&container);
    let build_container = Rc::clone(&container);
    let build_first = Rc::clone(&first_scope);
    let build_source = Rc::clone(&source);
    let build_unique = Rc::clone(&meta.unique);
    let ready = Rc::new(std::cell::Cell::new(false));
    let ready_build = Rc::clone(&ready);
    let ready_layout = Rc::clone(&ready);
    let grid = virtual_card_grid_with(
        Rc::clone(&container),
        count,
        cols,
        card,
        gap,
        library,
        zoom,
        version,
        move |s: &Lyra, idx| {
            let Some(item) = key_source.item(s, idx) else {
                return Cow::Owned(format!("card-{}-missing-{idx}", missing_scope.as_ref()));
            };
            let scope = if share_first_row && idx < cols {
                key_first.as_ref()
            } else {
                key_container.as_ref()
            };
            if key_unique.get(idx).copied().unwrap_or(false) {
                Cow::Owned(format!("card-{scope}-{}", item.id()))
            } else {
                Cow::Owned(format!("card-{scope}-{}#{idx}", item.id()))
            }
        },
        move |s: &Lyra, idx| {
            let Some(it) = build_source.item(s, idx) else {
                return el();
            };
            let unique = build_unique.get(idx).copied().unwrap_or(false);
            let scope = if share_first_row && idx < cols {
                build_first.as_ref()
            } else {
                build_container.as_ref()
            };
            let dup_key = (!unique).then(|| format!("card-{scope}-{}#{idx}", it.id()));
            let mut card_el =
                kit::item_card_ref_guarded(s, it, scope, card, dup_key.as_deref(), unique, t)
                    .h(card + GRID_CAPTION_H);
            card_el = attach_flight_stage_fallback(s, card_el);
            if !ready_build.get() && !(skip_first_row_rise && idx < cols) {
                let step = if skip_first_row_rise { idx - cols } else { idx };
                card_el = rise(card_el, step.min(10));
            }
            card_el
        },
    );
    grid.on_layout_tx(move |_: &mut Lyra, _, tx| {
        ready_layout.set(true);
        tx.live_only();
    })
}

pub(super) const GRID_ROW_GAP: f32 = 24.0;
pub(super) const GRID_CAPTION_H: f32 = 46.0;

#[allow(clippy::too_many_arguments)]
fn virtual_card_grid_with<H: Hash>(
    key: Rc<str>,
    count: usize,
    cols: usize,
    card: f32,
    gap: f32,
    magnify: bool,
    zoom: i8,
    version: H,
    key_at: impl for<'a> Fn(&'a Lyra, usize) -> Cow<'a, str> + 'static,
    build_at: impl Fn(&Lyra, usize) -> El + 'static,
) -> El {
    let mut grid = col().key(key).w_full();
    if magnify {
        grid = grid.on_magnify(Lyra::magnify_grid);
    }
    grid.gaps(GRID_ROW_GAP, gap)
        .virtual_grid(count, (card, card + GRID_CAPTION_H), key_at, build_at)
        .virtual_grid_cols(cols)
        .virtual_rows_version((crate::i18n::revision(), version, zoom))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy)
}

/// Virtualized 2D card grid for large library collections (only visible rows mount).
pub(super) fn virtual_card_grid(
    key: &'static str,
    count: usize,
    w: f32,
    zoom: i8,
    version: impl std::hash::Hash,
    t: Theme,
    item_at: impl for<'a> Fn(&'a Lyra, usize) -> Option<ItemRef<'a>> + Clone + 'static,
) -> El {
    let (cols, card, gap) = library_grid(w, zoom);
    let key_rc: Rc<str> = Rc::from(key);
    let key_for_key = Rc::clone(&key_rc);
    let key_for_build = Rc::clone(&key_rc);
    let item_for_key = item_at.clone();
    virtual_card_grid_with(
        key_rc,
        count,
        cols,
        card,
        gap,
        true,
        zoom,
        version,
        move |s: &Lyra, i| match item_for_key(s, i) {
            Some(it) => Cow::Owned(format!("card-{}-{}-{i}", key_for_key.as_ref(), it.id())),
            None => Cow::Owned(format!("card-{}-missing-{i}", key_for_key.as_ref())),
        },
        move |s: &Lyra, i| match item_at(s, i) {
            Some(it) => {
                let card_el = item_card_ref(s, it, key_for_build.as_ref(), card, None, t)
                    .h(card + GRID_CAPTION_H);
                attach_flight_stage_fallback(s, card_el)
            }
            None => el(),
        },
    )
}

// ── Home ─────────────────────────────────────────────────────────────────────

fn home(s: &Lyra, w: f32, t: Theme) -> El {
    let mut c = col()
        .key("home")
        .w_full()
        .gap(28.0)
        .child(page_header(tr!("home.title"), None, t));
    match &s.home {
        Load::Ready(shelves) if shelves.is_empty() => {
            let msg = if s.settings.creds.signed_in() {
                tr!("home.empty_signed_in")
            } else {
                tr!("home.empty_signed_out")
            };
            c.child(kit::empty_state(
                "home-empty",
                &icons::HOME,
                tr!("home.empty"),
                msg,
                t,
            ))
        }
        Load::Ready(shelves) => {
            let mut featured_assigned = false;
            for (shelf_index, sh) in shelves.iter().enumerate() {
                let feature_here =
                    !featured_assigned && sh.items.iter().any(|it| matches!(it, Item::Album(_)));
                featured_assigned |= feature_here;
                let key = format!("shelf-{}", sh.id);
                c = c.child(home_shelf(
                    s,
                    shelf_index,
                    &key,
                    &sh.title,
                    &sh.items,
                    176.0,
                    w,
                    feature_here,
                    t,
                ));
            }
            c
        }
        Load::Failed(e) => c.child(failed("home-failed", e, t)),
        _ => c.child(loading("home-loading", t)),
    }
}

// ── Search ───────────────────────────────────────────────────────────────────

fn search_scope_toggle(scope: SearchScope, t: Theme) -> El {
    let seg_h = kit::TOOLBAR_H - kit::TOOLBAR_SEG_INSET * 2.0;
    let active_fill = if t.dark {
        Color::WHITE.alpha(0.12)
    } else {
        t.bg
    };
    let seg = |key: &'static str, target: SearchScope| {
        let active = scope == target;
        row()
            .key(key)
            .paint_order(-i16::from(active))
            .h(seg_h)
            .px(12.0)
            .center()
            .radius(kit::TOOLBAR_SEG_R)
            .continuous_corners()
            .role("tab")
            .label(target.label())
            .checked(active)
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(if active { Color::TRANSPARENT } else { t.hover })
            .press(t.press)
            .motion(theme::SNAP)
            .on_press(move |s: &mut Lyra| s.set_search_scope(target))
            .child_opt(active.then(|| {
                kit::sliding_pill("search-scope-pill", kit::TOOLBAR_SEG_R)
                    .fill(active_fill)
                    .shadow(0.5, 2.0, t.shadow_soft)
            }))
            .child(
                kit::label(
                    target.label(),
                    if active {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    if active { t.text } else { t.text2 },
                )
                .key("label"),
            )
    };
    row()
        .key("search-scope")
        .h(kit::TOOLBAR_H)
        .padding(kit::TOOLBAR_SEG_INSET)
        .gap(2.0)
        .center_y()
        .radius(kit::TOOLBAR_R)
        .continuous_corners()
        .fill(t.surface_alt)
        .border(t.hair, t.sep)
        .role("tablist")
        .label(tr!("search.scope"))
        .child(seg("search-scope-apple", SearchScope::AppleMusic))
        .child(seg("search-scope-library", SearchScope::Library))
}

fn search_filter_pills(
    active: SearchFilter,
    r: &lyra_core::SearchResults,
    smart_count: usize,
    t: Theme,
) -> El {
    let mut tabs: Vec<(&'static str, SearchFilter, Option<usize>)> =
        vec![("search-filter-all", SearchFilter::All, None)];
    if !r.songs.is_empty() {
        tabs.push((
            "search-filter-songs",
            SearchFilter::Songs,
            Some(r.songs.len()),
        ));
    }
    if !r.albums.is_empty() {
        tabs.push((
            "search-filter-albums",
            SearchFilter::Albums,
            Some(r.albums.len()),
        ));
    }
    if !r.artists.is_empty() {
        tabs.push((
            "search-filter-artists",
            SearchFilter::Artists,
            Some(r.artists.len()),
        ));
    }
    if !r.music_videos.is_empty() {
        tabs.push((
            "search-filter-videos",
            SearchFilter::Videos,
            Some(r.music_videos.len()),
        ));
    }
    let pl_total = r.playlists.len() + smart_count;
    if pl_total > 0 {
        tabs.push((
            "search-filter-playlists",
            SearchFilter::Playlists,
            Some(pl_total),
        ));
    }
    if !r.stations.is_empty() {
        tabs.push((
            "search-filter-stations",
            SearchFilter::Stations,
            Some(r.stations.len()),
        ));
    }
    let mut bar = row()
        .key("search-filters")
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .center_y()
        .role("tablist")
        .label(tr!("search.filter_results"));
    let inactive_fill = if t.dark {
        Color::WHITE.alpha(0.05)
    } else {
        Color::BLACK.alpha(0.04)
    };
    for (key, filter, count) in tabs {
        let on = active == filter;
        let title = match count {
            Some(n) => tr!("search.count_any", category = filter.label(), count = n),
            None => filter.label().to_string(),
        };
        let ink = if on { Color::WHITE } else { t.text2 };
        let pill = row()
            .key(key)
            .paint_order(-i16::from(on))
            .h(30.0)
            .px(12.0)
            .center()
            .radius(15.0)
            .continuous_corners()
            .fill(inactive_fill)
            .border(t.hair, if on { Color::TRANSPARENT } else { t.sep })
            .role("tab")
            .label(filter.label())
            .checked(on)
            .focusable(true)
            .cursor(Cursor::Pointer)
            .hover(if on { Color::TRANSPARENT } else { t.hover })
            .press(if on {
                Color::BLACK.alpha(0.12)
            } else {
                t.press
            })
            .press_scale(0.97)
            .motion(theme::SNAP)
            .on_press(move |s: &mut Lyra| s.set_search_filter(filter))
            .child_opt(on.then(|| kit::sliding_pill("search-filter-pill", 15.0).fill(t.accent)))
            .child(
                kit::label(
                    title,
                    if on {
                        theme::SMALL_STRONG
                    } else {
                        theme::SMALL
                    },
                    ink,
                )
                .key("label"),
            );
        bar = bar.child(pill);
    }
    bar
}

fn search(s: &Lyra, w: f32, sidebar_docked: bool, t: Theme) -> El {
    let query = s.query.text.trim();
    let field = (!sidebar_docked).then(|| {
        let focused = s.search_focused;
        let input = kit::search_input(
            "search-input",
            &s.query,
            theme::BODY,
            tr!("action.search"),
            tr!("search.prompt"),
            t.text3,
            t,
            |s: &mut Lyra| &mut s.query,
        )
        .on_input_change(|s: &mut Lyra, _tx: &mut rune::Tx| s.on_query_changed())
        .on_submit(|s: &mut Lyra, tx: &mut rune::Tx| {
            s.search_now(true);
            tx.blur();
        })
        .on_focus_change(|s: &mut Lyra, f: bool, _tx: &mut rune::Tx| {
            s.on_search_focus_change(f);
        });
        let ghost = s.inline_completion_suffix();
        let wrapped_input =
            kit::ghost_input(input, &s.query.text, ghost.as_deref(), theme::BODY, t);
        let clear = (!query.is_empty()).then(|| {
            icon_btn(
                "clear-search",
                &icons::CLOSE,
                12.0,
                t.text3,
                tr!("action.clear_search"),
                t,
            )
            .preserve_focus_on_press(true)
            .on_press(|s: &mut Lyra, tx: &mut rune::Tx| {
                s.clear_search_query();
                s.on_search_focus_change(true);
                tx.focus("search-input", false);
            })
        });
        kit::search_box(
            "search-field",
            38.0,
            12.0,
            9.0,
            8.0,
            t.surface,
            (
                if focused { 1.5 } else { t.hair },
                if focused { t.accent } else { t.sep },
            ),
            15.0,
            t.text3,
            wrapped_input,
            clear,
        )
        .on_key_preview(|s: &mut Lyra, e, tx| s.on_search_input_key(e, tx))
        .max_w(540.0)
        .motion(theme::SNAP)
    });

    let title_row = row()
        .key("search-title-row")
        .w_full()
        .flex_wrap()
        .gap(12.0)
        .center_y()
        .justify_between()
        .child(
            text(tr!("action.search"))
                .font(theme::PAGE_TITLE)
                .color(t.text)
                .grow(1.0)
                .shrink()
                .min_w(140.0),
        )
        .child(search_scope_toggle(s.search_scope, t));

    let head = col()
        .key("search-head")
        .w_full()
        .gap(14.0)
        .child(title_row)
        .child_opt(field);

    let mut c = col().key("search").w_full().gap(24.0).child(head);
    if query.is_empty() {
        c = c.child_opt((!s.recent_searches.is_empty()).then(|| recent_searches(s, t)));
        return match s.search_scope {
            SearchScope::AppleMusic => c.child(browse::categories(s, w, t)),
            SearchScope::Library => {
                let songs = s.lib_songs.ready().map_or(0, Vec::len);
                let albums = s.lib_albums.ready().map_or(0, Vec::len);
                let playlists =
                    s.lib_playlists.ready().map_or(0, Vec::len) + s.smart_playlists.len();
                let summary = if songs + albums + playlists > 0 {
                    tr!(
                        "search.library_idle_counts",
                        songs = songs,
                        albums = albums,
                        playlists = playlists
                    )
                } else {
                    tr!("search.library_idle_note").into()
                };
                c.child(kit::empty_state(
                    "library-search-idle",
                    &icons::SEARCH,
                    tr!("search.library_idle"),
                    &summary,
                    t,
                ))
            }
        };
    }

    if s.search_scope == SearchScope::Library {
        let (lib, generation) = s.library_search_results(query);
        if lib.is_empty() {
            match s.library_search_gap() {
                Some(Load::Failed(why)) => {
                    return c.child(failed("library-search-failed", &why, t));
                }
                Some(_) => return c.child(loading("library-search-loading", t)),
                None => {}
            }
            let mut empty = col()
                .key("no-lib-results")
                .w_full()
                .gap(14.0)
                .child(kit::empty_state(
                    "no-results",
                    &icons::SEARCH,
                    tr!("search.no_library_matches"),
                    &tr!("search.no_library_matches_note", query = query),
                    t,
                ));
            if !s.offline_mode {
                empty = empty.child(
                    row().w_full().justify_center().child(
                        kit::secondary_btn(
                            "search-switch-apple",
                            Some(&icons::SEARCH),
                            tr!("search.apple_instead"),
                            t,
                        )
                        .on_press(|s: &mut Lyra| s.set_search_scope(SearchScope::AppleMusic)),
                    ),
                );
            }
            return c.child(empty);
        }
        if matches!(s.library_search_gap(), Some(Load::Failed(_))) {
            let missing = tr!("search.library_partial");
            c = c.child(
                row()
                    .key("library-search-partial")
                    .w_full()
                    .flex_wrap()
                    .gaps(12.0, 8.0)
                    .items_center()
                    .child(kit::label(missing, theme::BODY, t.text2))
                    .child(
                        kit::secondary_btn(
                            "library-search-partial-retry",
                            None,
                            tr!("action.try_again_button"),
                            t,
                        )
                        .on_press(|s: &mut Lyra| s.retry_load()),
                    ),
            );
        }
        return search_results_body(c, s, &lib.results, Some((&lib, generation)), &[], w, t);
    }

    match &s.results {
        Load::Ready(r) => {
            let lib_hits = s.library_quick_hits(query);
            if results_empty(r) && lib_hits.is_empty() {
                return c.child(kit::empty_state(
                    "no-results",
                    &icons::SEARCH,
                    tr!("search.no_results"),
                    &tr!("search.no_results_note", query = query),
                    t,
                ));
            }
            search_results_body(c, s, r, None, &lib_hits, w, t)
        }
        Load::Failed(e) => {
            let mut block = col()
                .w_full()
                .gap(14.0)
                .child(failed("search-failed", e, t));
            if s.offline_mode {
                block = block.child(
                    row().w_full().justify_center().child(
                        accent_btn(
                            "search-offline-library",
                            Some(&icons::SEARCH),
                            tr!("search.library_idle"),
                            t,
                        )
                        .on_press(|s: &mut Lyra| s.set_search_scope(SearchScope::Library)),
                    ),
                );
            }
            c.child(block)
        }
        Load::Loading => c.child(loading("search-loading", t)),
        Load::Idle => c,
    }
}

fn search_source(
    library: Option<&Arc<LibrarySearchResults>>,
    kind: SearchShelfKind,
    count: usize,
) -> Rc<dyn ShelfSource> {
    match library {
        Some(lib) => Rc::new(SearchArcSource {
            results: Arc::clone(lib),
            count,
            kind,
        }),
        None => Rc::new(SearchStateSource { count, kind }),
    }
}

#[allow(clippy::too_many_arguments)]
fn search_shelf_row(
    s: &Lyra,
    key: &str,
    title: &str,
    library: Option<&Arc<LibrarySearchResults>>,
    kind: SearchShelfKind,
    count: usize,
    card: f32,
    w: f32,
    i: usize,
    t: Theme,
) -> El {
    let source = search_source(library, kind, count);
    shelf_from_source(s, key, title, source, card, w, false, true, i, t)
}

#[allow(clippy::too_many_arguments)]
fn search_grid(
    s: &Lyra,
    container_key: &str,
    first_row_scope: &str,
    library: Option<&Arc<LibrarySearchResults>>,
    kind: SearchShelfKind,
    count: usize,
    w: f32,
    t: Theme,
) -> El {
    let source = search_source(library, kind, count);
    let meta = shelf_meta(&*source, s, false);
    grid_from_source(s, container_key, first_row_scope, source, &meta, w, true, t)
}

fn search_results_body(
    mut c: El,
    s: &Lyra,
    r: &lyra_core::SearchResults,
    library: Option<(&Arc<LibrarySearchResults>, u64)>,
    lib_hits: &[LibraryHit],
    w: f32,
    t: Theme,
) -> El {
    let lib_snapshot = library.map(|(lib, _)| Arc::clone(lib));
    let smart_playlists = lib_snapshot
        .as_ref()
        .map_or(&[][..], |lib| lib.smart_playlists.as_slice());
    let filter = match s.search_filter {
        SearchFilter::Songs if r.songs.is_empty() => SearchFilter::All,
        SearchFilter::Albums if r.albums.is_empty() => SearchFilter::All,
        SearchFilter::Artists if r.artists.is_empty() => SearchFilter::All,
        SearchFilter::Videos if r.music_videos.is_empty() => SearchFilter::All,
        SearchFilter::Playlists if r.playlists.is_empty() && smart_playlists.is_empty() => {
            SearchFilter::All
        }
        SearchFilter::Stations if r.stations.is_empty() => SearchFilter::All,
        other => other,
    };

    c = c.child(search_filter_pills(filter, r, smart_playlists.len(), t));
    if s.artwork_flights.is_some() {
        c = c.child(
            el().key(format!("search-filter-mounted-{filter:?}"))
                .absolute(0.0, 0.0)
                .size(0.0, 0.0)
                .a11y_hidden()
                .on_mount(|s: &mut Lyra, tx: &mut rune::Tx| {
                    s.artwork_flights = None;
                    tx.live_only();
                }),
        );
    }

    // Remove the old results as a unit before the next grid fades in. The pills
    // stay mounted and visible artwork can still hand over between sections.
    let shell = c;
    let mut c = col()
        .key(format!("results-{filter:?}"))
        .w_full()
        .gap(24.0)
        .transition(Transition::opacity())
        .transition_opacity_motion(theme::quick_fade().0, rune::Anim::INSTANT);
    let results = match filter {
        SearchFilter::All => {
            let mut idx = 1;
            if !r.top.is_empty() || !r.songs.is_empty() {
                c = c.child(rise(
                    top_results(s, &r.top, &r.songs, lib_snapshot.as_ref(), w, t),
                    idx,
                ));
                idx += 1;
            }
            let companions = top_companions(&r.top);
            if !companions.is_empty() {
                c = c.child(rise(top_companions_row(s, &companions, w, t), idx));
                idx += 1;
            }
            if !lib_hits.is_empty() {
                c = c.child(rise(library_hits_shelf(s, lib_hits, idx, t), idx));
                idx += 1;
            }
            if !smart_playlists.is_empty() {
                c = c.child(rise(smart_playlist_shelf(s, smart_playlists, t), idx));
                idx += 1;
            }
            if !r.albums.is_empty() {
                c = c.child(search_shelf_row(
                    s,
                    "res-albums",
                    tr!("label.albums"),
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Albums,
                    r.albums.len(),
                    168.0,
                    w,
                    idx,
                    t,
                ));
                idx += 1;
            }
            if !r.artists.is_empty() {
                c = c.child(search_shelf_row(
                    s,
                    "res-artists",
                    tr!("label.artists"),
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Artists,
                    r.artists.len(),
                    152.0,
                    w,
                    idx,
                    t,
                ));
                idx += 1;
            }
            if !r.music_videos.is_empty() {
                c = c.child(rise(
                    videos::shelf(
                        s,
                        "res-videos",
                        tr!("label.music_videos"),
                        &r.music_videos,
                        w,
                        t,
                    ),
                    idx,
                ));
                idx += 1;
            }
            if !r.playlists.is_empty() {
                c = c.child(search_shelf_row(
                    s,
                    "res-playlists",
                    tr!("label.playlists"),
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Playlists,
                    r.playlists.len(),
                    168.0,
                    w,
                    idx,
                    t,
                ));
                idx += 1;
            }
            if !r.stations.is_empty() {
                c = c.child(search_shelf_row(
                    s,
                    "res-stations",
                    tr!("label.stations"),
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Stations,
                    r.stations.len(),
                    168.0,
                    w,
                    idx,
                    t,
                ));
            }
            c
        }
        SearchFilter::Songs => {
            let album_w = album_col_width(w);
            let list = col().key("search-all-songs").w_full().gap(0.0).child(
                section_title(&tr!("search.count_songs", count = r.songs.len()), t).pb(10.0),
            );
            // Keep the library snapshot alive for lazy rows. Catalog results
            // already live on the app and can be read directly at mount time.
            fn song<'a>(
                s: &'a Lyra,
                lib: Option<&'a LibrarySearchResults>,
                i: usize,
            ) -> Option<&'a Track> {
                let result = match lib {
                    Some(lib) => &lib.results,
                    None => s.results.ready()?,
                };
                result.songs.get(i)
            }
            let (snapshot, generation) = library
                .map(|(lib, generation)| (Some(Arc::clone(lib)), generation))
                .unwrap_or((None, s.catalog_search_results_generation));
            let keys = snapshot.clone();
            let songs = col()
                .key("search-song-rows")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows_key_with(
                    r.songs.len(),
                    THUMBNAIL_SONG_ROW_H,
                    move |s: &Lyra, i, emit| match song(s, keys.as_deref(), i) {
                        Some(tr) => kit::emit_indexed_key("row-", &tr.id, i, emit),
                        None => kit::emit_indexed_key("row-missing-", "", i, emit),
                    },
                    move |s: &Lyra, i| {
                        let Some(tr) = song(s, snapshot.as_deref(), i) else {
                            return el();
                        };
                        let press_snapshot = snapshot.clone();
                        song_row(
                            s,
                            tr,
                            i,
                            true,
                            album_w,
                            false,
                            None,
                            t,
                            move |s: &mut Lyra| {
                                let played = match &press_snapshot {
                                    Some(lib) => lib.results.songs.get(i).cloned(),
                                    None => s.results.ready().and_then(|r| r.songs.get(i)).cloned(),
                                };
                                if let Some(track) = played {
                                    s.play_tracks(vec![track], Start::Track(0));
                                }
                            },
                        )
                    },
                )
                .virtual_rows_version((
                    crate::i18n::revision(),
                    s.search_scope,
                    generation,
                    album_w.map(f32::to_bits),
                ))
                .virtual_overscan(1.0, 0.5)
                .virtual_fill(VirtualFill::Lazy);
            c.child(list.child(songs))
        }
        SearchFilter::Albums => c.child(
            col()
                .key("search-all-albums")
                .w_full()
                .gap(12.0)
                .child(section_title(
                    &tr!("search.count_albums", count = r.albums.len()),
                    t,
                ))
                .child(search_grid(
                    s,
                    "grid-res-albums",
                    "res-albums",
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Albums,
                    r.albums.len(),
                    w,
                    t,
                )),
        ),
        SearchFilter::Artists => c.child(
            col()
                .key("search-all-artists")
                .w_full()
                .gap(12.0)
                .child(section_title(
                    &tr!("search.count_artists", count = r.artists.len()),
                    t,
                ))
                .child(search_grid(
                    s,
                    "grid-res-artists",
                    "res-artists",
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Artists,
                    r.artists.len(),
                    w,
                    t,
                )),
        ),
        SearchFilter::Videos => c.child(
            col()
                .key("search-all-videos")
                .w_full()
                .gap(12.0)
                .child(section_title(
                    &tr!("search.count_videos", count = r.music_videos.len()),
                    t,
                ))
                .child(videos::grid(s, "grid-res-videos", &r.music_videos, w, t)),
        ),
        SearchFilter::Playlists => {
            let mut section = col().key("search-all-playlists").w_full().gap(20.0);
            if !smart_playlists.is_empty() {
                section = section.child(smart_playlist_shelf(s, smart_playlists, t));
            }
            if !r.playlists.is_empty() {
                section = section.child(
                    col()
                        .w_full()
                        .gap(12.0)
                        .child(section_title(
                            &tr!("search.count_playlists", count = r.playlists.len()),
                            t,
                        ))
                        .child(search_grid(
                            s,
                            "grid-res-playlists",
                            "res-playlists",
                            lib_snapshot.as_ref(),
                            SearchShelfKind::Playlists,
                            r.playlists.len(),
                            w,
                            t,
                        )),
                );
            }
            c.child(section)
        }
        SearchFilter::Stations => c.child(
            col()
                .key("search-all-stations")
                .w_full()
                .gap(12.0)
                .child(section_title(
                    &tr!("search.count_stations", count = r.stations.len()),
                    t,
                ))
                .child(search_grid(
                    s,
                    "grid-res-stations",
                    "res-stations",
                    lib_snapshot.as_ref(),
                    SearchShelfKind::Stations,
                    r.stations.len(),
                    w,
                    t,
                )),
        ),
    };
    shell.child(results)
}

/// Up to 3 complementary Artist/Album/Playlist/Station items from `top[1..]` so a song-led search
/// (like "nights") still keeps the Artist and Album one click away without scrolling.
fn top_companions(top: &[Item]) -> Vec<&Item> {
    let Some(first) = top.first() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_kinds: Vec<std::mem::Discriminant<Item>> = Vec::new();
    for item in top.iter().skip(1).take(8) {
        if matches!(item, Item::Track(_)) {
            continue;
        }
        if item.id() == first.id() && std::mem::discriminant(item) == std::mem::discriminant(first)
        {
            continue;
        }
        let d = std::mem::discriminant(item);
        // Keep diverse entity kinds (e.g. Artist + Album + Playlist) rather than 3 albums.
        if seen_kinds.iter().filter(|&&k| k == d).count() >= 1 && out.len() >= 2 {
            continue;
        }
        seen_kinds.push(d);
        out.push(item);
        if out.len() >= 3 {
            break;
        }
    }
    out
}

fn top_companions_row(s: &Lyra, items: &[&Item], w: f32, t: Theme) -> El {
    let gap = 12.0;
    let card_w = if w >= 760.0 {
        ((w - gap * 2.0) / 3.0).floor().clamp(220.0, 320.0)
    } else if w >= 480.0 {
        ((w - gap) / 2.0).floor().clamp(180.0, 320.0)
    } else {
        w
    };
    let mut r = row().key("top-more").w_full().flex_wrap().gaps(gap, gap);
    for (i, item) in items.iter().enumerate() {
        let it = (*item).clone();
        let mid = kit::matched_id("top-more", item.id());
        let mid2 = mid.clone();
        let round = matches!(item, Item::Artist(_));
        let kind = match item {
            Item::Album(_) => tr!("label.album"),
            Item::Artist(_) => tr!("label.artist"),
            Item::Playlist(_) => tr!("label.playlist"),
            Item::Station(st) if st.is_live => tr!("label.live_radio"),
            Item::Station(_) => tr!("label.station"),
            Item::Track(track) if track.is_music_video => tr!("label.music_video"),
            Item::Track(_) => tr!("label.song"),
        };
        let explicit = match item {
            Item::Track(tr) => tr.explicit,
            Item::Album(al) => al.explicit,
            _ => false,
        };
        let sub = ItemRef::from(*item).subtitle();
        let meta = if sub.is_empty() || sub.eq_ignore_ascii_case(kind) {
            kind.to_string()
        } else {
            format!("{kind} · {sub}")
        };
        let art = kit::apply_flight_match(
            artwork(
                s,
                item.artwork(),
                48.0,
                48.0,
                if round { 24.0 } else { 6.0 },
                t,
            ),
            s,
            mid,
        );
        let card = ItemRef::from(*item)
            .action(row().key(format!("top-more-{i}")), move |s| {
                s.open_item(&it, mid2.clone())
            })
            .w(card_w)
            .h(68.0)
            .px(12.0)
            .gap(12.0)
            .center_y()
            .radius(10.0)
            .continuous_corners()
            .fill(t.surface)
            .border(t.hair, t.sep)
            .hover(t.hover)
            .press_scale(0.99)
            .motion(theme::SNAP)
            .cursor(Cursor::Pointer)
            .child(art)
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .gap(2.0)
                    .child(kit::title_with_explicit(
                        item.title(),
                        theme::BODY_STRONG,
                        t.text,
                        5.0,
                        explicit,
                        false,
                        t,
                    ))
                    .child(kit::label_trunc(meta, theme::SMALL, t.text3)),
            );
        r = r.child(card);
    }
    r
}

fn smart_playlist_card(
    s: &Lyra,
    sp: &SmartPlaylist,
    card: f32,
    match_scope: Option<&str>,
    key_override: Option<&str>,
    t: Theme,
) -> El {
    let id = sp.id.clone();
    let play_id = sp.id.clone();
    let mid = match_scope
        .filter(|_| !sp.id.trim().is_empty())
        .map(|scope| kit::matched_id(scope, &sp.id))
        .unwrap_or_default();
    let art_surface = kit::apply_flight_match(
        el().key("art")
            .size(card, card)
            .radius(8.0)
            .continuous_corners()
            .fill(t.surface_alt)
            .border(t.hair, t.art_border)
            .center()
            .child(ic(&icons::PLAYLIST, card * 0.34, t.accent_text)),
        s,
        mid,
    );
    let art = el()
        .key("art-box")
        .size(card, card)
        .radius(8.0)
        .continuous_corners()
        .shadow(3.0, 12.0, t.shadow_soft)
        .hover_scale(1.02)
        .motion(theme::SNAP)
        .child(art_surface)
        .child(
            kit::card_hover_play(!t.glass.solid)
                .role("button")
                .label(tr!("action.play_item", title = sp.shown_name()))
                .on_press(move |s: &mut Lyra| s.play_smart_playlist(&play_id, Start::Play)),
        );
    let key = key_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("card-smart-{}", sp.id));
    col()
        .key(key)
        .w(card)
        .gap(7.0)
        .hover_group()
        .role("button")
        .label(sp.shown_name())
        .focusable(true)
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut Lyra| s.go(Page::SmartPlaylist(id.clone())))
        .child(art)
        .child(kit::card_meta(
            sp.shown_name(),
            tr!("label.smart_playlist"),
            card,
            t.text2,
            t,
        ))
}

fn smart_playlist_shelf(s: &Lyra, smart: &[SmartPlaylist], t: Theme) -> El {
    let mut strip = row().key("smart-strip").gap(18.0).pb(8.0).pt(4.0).pr(PAD);
    for (idx, sp) in smart.iter().enumerate() {
        let blank = sp.id.trim().is_empty();
        let dup = !blank && smart[..idx].iter().any(|prev| prev.id == sp.id);
        let unique = !blank && !dup;
        let fallback_key = (!unique).then(|| format!("card-smart-{}-{idx}", sp.id));
        strip = strip.child(smart_playlist_card(
            s,
            sp,
            152.0,
            unique.then_some("res-smart"),
            fallback_key.as_deref(),
            t,
        ));
    }
    col()
        .key("res-smart-playlists")
        .w_full()
        .gap(10.0)
        .child(section_title(tr!("label.smart_playlists"), t))
        .child(kit::horizontal_strip("smart-scroll", strip, 20.0))
}

fn library_hits_shelf(s: &Lyra, hits: &[LibraryHit], _index: usize, t: Theme) -> El {
    let hdr = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(
            section_title(tr!("search.in_library"), t)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            row()
                .key("res-library-see-all")
                .gap(3.0)
                .center_y()
                .px(6.0)
                .py(3.0)
                .radius(5.0)
                .hover(t.hover)
                .press(t.press)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(tr!("search.see_all_library"))
                .focusable(true)
                .on_press(|s: &mut Lyra| s.set_search_scope(SearchScope::Library))
                .child(
                    text(tr!("action.see_all"))
                        .font(theme::SMALL)
                        .color(t.text2),
                )
                .child(ic(&icons::CHEVRON_RIGHT, 12.0, t.text3)),
        );
    let mut strip = row()
        .key("res-library-strip")
        .gap(18.0)
        .pb(8.0)
        .pt(4.0)
        .pr(PAD);
    let mut seen = HashSet::with_capacity(hits.len());
    for (idx, hit) in hits.iter().enumerate() {
        let card = match hit {
            LibraryHit::Item(item) => {
                let it = ItemRef::from(item.as_ref());
                let unique = !it.id().trim().is_empty() && seen.insert(it.id());
                let dup_key = (!unique).then(|| format!("card-res-library-{}#{idx}", it.id()));
                kit::item_card_ref_guarded(
                    s,
                    it,
                    "res-library",
                    152.0,
                    dup_key.as_deref(),
                    unique,
                    t,
                )
            }
            LibraryHit::SmartPlaylist(sp) => {
                let unique = !sp.id.trim().is_empty() && seen.insert(sp.id.as_str());
                let dup_key = (!unique).then(|| format!("card-smart-{}#{idx}", sp.id));
                smart_playlist_card(s, sp, 152.0, None, dup_key.as_deref(), t)
            }
        };
        strip = strip.child(card);
    }
    col()
        .key("res-library")
        .w_full()
        .gap(10.0)
        .child(hdr)
        .child(kit::horizontal_strip("res-library-scroll", strip, 20.0))
}

fn recent_searches(s: &Lyra, t: Theme) -> El {
    let mut list = row()
        .key("recent-searches")
        .gap(6.0)
        .flex_wrap()
        .w_full()
        .max_w(640.0);
    for query in s
        .recent_searches
        .iter()
        .take(crate::recommend::RECENT_SEARCH_LIMIT)
    {
        let q: Rc<str> = Rc::from(query.as_str());
        let remove_q = Rc::clone(&q);
        list = list.child(
            row()
                .key(format!("recent-{query}"))
                .h(28.0)
                .pl(10.0)
                .pr(4.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(t.surface)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .hover_group()
                .role("button")
                .label(query.as_str())
                .on_press(move |s: &mut Lyra| s.search_for(&q))
                .child(ic(&icons::CLOCK, 12.0, t.text3))
                .child(text(query.as_str()).font(theme::SMALL).color(t.text))
                .child(
                    el().key("remove")
                        .size(20.0, 20.0)
                        .radius(10.0)
                        .center()
                        .group_opacity(0.35, 1.0)
                        .hover(t.press)
                        .role("button")
                        .label(tr!("search.remove_recent", query = query))
                        .on_press(move |s: &mut Lyra| s.remove_recent_search(&remove_q))
                        .child(ic(&icons::CLOSE, 9.0, t.text2)),
                ),
        );
    }
    col()
        .w_full()
        .gap(10.0)
        .child(
            row()
                .key("recent-searches-head")
                .w_full()
                .gap(10.0)
                .center_y()
                .child(section_title(tr!("search.recent"), t))
                .child(
                    row()
                        .key("recent-searches-clear")
                        .h(24.0)
                        .px(9.0)
                        .center()
                        .radius(12.0)
                        .fill(Color::TRANSPARENT)
                        .border(t.hair, t.sep)
                        .hover(t.hover)
                        .press(t.press)
                        .motion(theme::SNAP)
                        .role("button")
                        .label(tr!("search.clear_recent"))
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .on_press(|s: &mut Lyra| s.clear_recent_searches())
                        .child(kit::label(
                            tr!("action.clear"),
                            theme::SMALL_STRONG,
                            t.accent_text,
                        )),
                ),
        )
        .child(list)
}

fn play_top_result(s: &mut Lyra, item: &Item, fallback_songs: &[Track]) {
    match item {
        Item::Album(a) => s.play_album(&a.id, Start::Play),
        Item::Playlist(p) => s.play_playlist(&p.id, Start::Play),
        Item::Station(st) => s.open_station(st.clone()),
        Item::Track(tr) if tr.is_music_video => s.open_video(tr),
        Item::Track(tr) => s.play_tracks(vec![tr.clone()], Start::Track(0)),
        Item::Artist(a) => {
            if s.artists
                .get(&a.id)
                .and_then(Load::ready)
                .is_some_and(|ar| !ar.top_songs.is_empty())
            {
                s.play_artist_top_songs(&a.id, false, Start::Play);
            } else {
                let matching: Vec<Track> = fallback_songs
                    .iter()
                    .filter(|tr| {
                        tr.playable()
                            && (tr.artist_id.as_deref() == Some(a.id.as_str())
                                || tr.artist.eq_ignore_ascii_case(&a.name))
                    })
                    .cloned()
                    .collect();
                if !matching.is_empty() {
                    s.play_tracks(matching, Start::Play);
                } else {
                    s.create_station_from_artist(&a.id);
                }
            }
        }
    }
}

fn top_results(
    s: &Lyra,
    top: &[Item],
    songs: &[Track],
    lib_snapshot: Option<&Arc<LibrarySearchResults>>,
    w: f32,
    t: Theme,
) -> El {
    let stacked = w < 690.0;
    let left_w = if stacked { w } else { 320.0f32.min(w * 0.42) };
    let mut r = if stacked { col() } else { row() }
        .key("top-results")
        .w_full()
        .gap(24.0)
        .items_start();
    if let Some(first) = top.first() {
        let mid = kit::matched_id("top", first.id());
        let it = first.clone();
        let mid2 = mid.clone();
        let kind = match first {
            Item::Album(_) => tr!("label.album"),
            Item::Artist(_) => tr!("label.artist"),
            Item::Playlist(_) => tr!("label.playlist"),
            Item::Station(st) if st.is_live => tr!("label.live_radio"),
            Item::Station(_) => tr!("label.station"),
            Item::Track(track) if track.is_music_video => tr!("label.music_video"),
            Item::Track(_) => tr!("label.song"),
        };
        let in_lib = match first {
            Item::Track(tr) => s.track_in_library(tr),
            Item::Album(al) => s.album_in_library(al),
            Item::Playlist(pl) => s.playlist_in_library(pl),
            Item::Artist(ar) => s
                .lib_artists
                .ready()
                .is_some_and(|list| list.iter().any(|entry| entry.is_catalog(&ar.id))),
            Item::Station(_) => false,
        };
        let kind_meta = if in_lib {
            tr!("label.kind_library", kind = kind)
        } else {
            kind.to_string()
        };
        let explicit = match first {
            Item::Track(tr) => tr.explicit,
            Item::Album(al) => al.explicit,
            _ => false,
        };
        let round = matches!(first, Item::Artist(_));
        let disabled = ItemRef::from(first).disabled();
        let video_first = match first {
            Item::Track(track) if track.is_music_video => Some(track.clone()),
            _ => None,
        };
        let play_btn = if let Some(video) = video_first {
            Some(
                row()
                    .key("top-card-watch")
                    .h(32.0)
                    .px(13.0)
                    .gap(6.0)
                    .center()
                    .radius(16.0)
                    .fill(t.accent)
                    .role("button")
                    .label(tr!("action.watch_video", title = video.title))
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover(Color::WHITE.alpha(0.12))
                    .press(Color::BLACK.alpha(0.14))
                    .press_scale(0.95)
                    .motion(theme::SNAP)
                    .on_press(move |s: &mut Lyra| s.open_video(&video))
                    .child(ic(&icons::EXTERNAL, 11.5, Color::WHITE))
                    .child(
                        text(tr!("action.watch_on_apple_music"))
                            .font(theme::SMALL_STRONG)
                            .color(Color::WHITE),
                    ),
            )
        } else {
            (!disabled).then(|| {
                let play_item = first.clone();
                let play_songs: Vec<Track> = songs.iter().take(5).cloned().collect();
                row()
                    .key("top-card-play")
                    .h(32.0)
                    .px(13.0)
                    .gap(6.0)
                    .center()
                    .radius(16.0)
                    .fill(t.accent)
                    .role("button")
                    .label(tr!("action.play_item", title = first.title()))
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover(Color::WHITE.alpha(0.12))
                    .press(Color::BLACK.alpha(0.14))
                    .press_scale(0.95)
                    .motion(theme::SNAP)
                    .on_press(move |s: &mut Lyra| play_top_result(s, &play_item, &play_songs))
                    .child(ic(&icons::PLAY, 11.5, Color::WHITE).offset(0.5, 0.0))
                    .child(
                        text(tr!("action.play"))
                            .font(theme::SMALL_STRONG)
                            .color(Color::WHITE),
                    )
            })
        };
        let meta = col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(3.0)
            .child(kit::title_with_explicit(
                first.title(),
                theme::H3,
                t.text,
                6.0,
                explicit,
                false,
                t,
            ))
            .child(kit::label_trunc(
                ItemRef::from(first).subtitle(),
                theme::BODY,
                t.text2,
            ))
            .child(kit::label(kind_meta, theme::SMALL, t.text3));
        let card = if stacked {
            let art = kit::apply_flight_match(
                artwork(
                    s,
                    first.artwork(),
                    76.0,
                    76.0,
                    if round { 38.0 } else { 7.0 },
                    t,
                ),
                s,
                mid,
            );
            ItemRef::from(first)
                .action(row().key("top-card"), move |s| {
                    s.open_item(&it, mid2.clone())
                })
                .w_full()
                .padding(14.0)
                .gap(14.0)
                .center_y()
                .radius(10.0)
                .continuous_corners()
                .fill(t.surface)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .press_scale(0.99)
                .motion(theme::SNAP)
                .child(art)
                .child(meta)
                .child_opt(play_btn)
        } else {
            let target_h = if !songs.is_empty() {
                (songs.len().min(5) as f32 * 48.0).clamp(168.0, 240.0)
            } else {
                180.0
            };
            let art = el()
                .size(96.0, 96.0)
                .radius(if round { 48.0 } else { 8.0 })
                .shadow(4.0, 14.0, t.shadow_soft)
                .child(kit::apply_flight_match(
                    artwork(
                        s,
                        first.artwork(),
                        96.0,
                        96.0,
                        if round { 48.0 } else { 8.0 },
                        t,
                    ),
                    s,
                    mid,
                ));
            ItemRef::from(first)
                .action(col().key("top-card"), move |s| {
                    s.open_item(&it, mid2.clone())
                })
                .w_full()
                .min_h(target_h)
                .padding(18.0)
                .gap(14.0)
                .justify_between()
                .radius(12.0)
                .continuous_corners()
                .fill(t.surface)
                .border(t.hair, t.sep)
                .hover(t.hover)
                .press_scale(0.99)
                .motion(theme::SNAP)
                .child(art)
                .child(
                    row()
                        .w_full()
                        .gap(12.0)
                        .items_end()
                        .child(meta)
                        .child_opt(play_btn),
                )
        };
        r = r.child(
            col()
                .key("top-col")
                .w(left_w)
                .gap(10.0)
                .child(section_title(tr!("search.top_result"), t))
                .child(card),
        );
    }
    if songs.is_empty() {
        return r;
    }
    let songs_hdr = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .pb(10.0)
        .gap(8.0)
        .child(
            section_title(tr!("label.songs"), t)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child_opt((songs.len() > 5).then(|| {
            row()
                .key("search-songs-see-all")
                .gap(3.0)
                .center_y()
                .px(6.0)
                .py(3.0)
                .radius(5.0)
                .hover(t.hover)
                .press(t.press)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(tr!("search.see_all_songs"))
                .focusable(true)
                .on_press(|s: &mut Lyra| s.set_search_filter(SearchFilter::Songs))
                .child(
                    text(tr!("action.see_all"))
                        .font(theme::SMALL)
                        .color(t.text2),
                )
                .child(ic(&icons::CHEVRON_RIGHT, 12.0, t.text3))
        }));
    let mut list = col()
        .key("top-songs")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(0.0)
        .child(songs_hdr);
    if stacked {
        list = list.w_full();
    }
    for (i, tr) in songs.iter().take(5).enumerate() {
        let press_lib = lib_snapshot.cloned();
        list = list.child(song_row(
            s,
            tr,
            i,
            true,
            None,
            false,
            None,
            t,
            move |s: &mut Lyra| {
                let played = match &press_lib {
                    Some(lib) => lib.results.songs.get(i).cloned(),
                    None => s.results.ready().and_then(|r| r.songs.get(i)).cloned(),
                };
                if let Some(track) = played {
                    s.play_tracks(vec![track], Start::Track(0));
                }
            },
        ));
    }
    r.child(list)
}

// ── Album and playlist ───────────────────────────────────────────────────────

struct Hero<'a> {
    id: &'a str,
    title: &'a str,
    by: &'a str,
    by_page: Option<Page>,
    meta: String,
    notes: Option<&'a str>,
    art: Option<&'a lyra_core::Artwork>,
    favorite_art: bool,
    motion: Option<lyra_core::MotionTarget>,
    traits: lyra_core::AudioTraits,
    menu: MenuTarget,
    explicit: bool,
    in_library: bool,
}

fn hero_matched_id_for(page: &Page, hero_match: Option<&str>) -> String {
    hero_match
        .map(str::to_owned)
        .unwrap_or_else(|| kit::matched_id("hero", &page.key()))
}

#[allow(clippy::too_many_arguments)]
fn hero(
    s: &Lyra,
    page: &Page,
    hero_match: Option<&str>,
    is_departing_stage: bool,
    h: Hero<'_>,
    width: f32,
    t: Theme,
    on_play: impl Fn(&mut Lyra, Start) + Clone + 'static,
    on_add: impl Fn(&mut Lyra) + 'static,
) -> El {
    let stacked = width < 580.0;
    let side = if stacked {
        (width * 0.42).clamp(150.0, 220.0)
    } else {
        (width - 310.0).clamp(160.0, 260.0)
    };
    if !is_departing_stage {
        s.note_hero_bottom(TOP + 8.0 + side);
    }
    let mid = hero_matched_id_for(page, hero_match);
    let surface = format!("hero-{}", page.key());
    let art_base = if h.favorite_art {
        kit::favorite_songs_artwork(side, side, 10.0, true, t)
    } else {
        kit::artwork_surface(s, h.art, side, side, 10.0, false, t)
            .child_opt(
                h.motion
                    .as_ref()
                    .and_then(|target| kit::motion_cover(s, h.art, target, &surface, 10.0, t)),
            )
            .child(kit::artwork_border(10.0, t))
    }
    .key("hero-art");
    let art = if is_departing_stage {
        art_base.matched(mid).matched_motion(theme::FLIGHT)
    } else {
        kit::apply_flight_match(art_base, s, mid)
    }
    .shadow(10.0, 28.0, t.shadow);

    let by_link = {
        let mut b = text(h.by)
            .font(theme::ARTIST_LINK)
            .color(t.accent_text)
            .shrink()
            .min_w(0.0)
            .truncate();
        if let Some(p) = h.by_page {
            b = b
                .role("link")
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover_brightness(1.15)
                .on_press(move |s: &mut Lyra| s.go(p.clone()));
        }
        row().w_full().min_w(0.0).child(b)
    };

    let meta_row = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .flex_wrap()
        .child(text(h.meta).font(theme::SMALL_STRONG).color(t.text2))
        .child_opt(
            crate::app::has_audio_traits(h.traits)
                .then(|| kit::trait_badges("hero-badges", h.traits, t)),
        );

    let title_row = row()
        .key("hero-title-row")
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .child(
            text(h.title)
                .key("hero-title")
                .font(theme::ALBUM_TITLE)
                .color(t.text)
                .shrink()
                .min_w(0.0)
                .wrap()
                .max_lines(if stacked { 3 } else { 2 }),
        )
        .child_opt(
            h.explicit
                .then(|| kit::explicit_mark_hero(t).key("hero-explicit")),
        );

    let top_info = col()
        .w_full()
        .min_w(0.0)
        .gap(5.0)
        .child(title_row)
        .child(by_link)
        .child(meta_row.pt(2.0))
        .child_opt(h.notes.map(|n| {
            text(n)
                .font(theme::BODY)
                .color(t.text2)
                .w_full()
                .max_w(680.0)
                .wrap()
                .max_lines(3)
                .pt(8.0)
        }));

    let play = on_play.clone();
    let btn_min_w = if width < 520.0 { 88.0 } else { 112.0 };
    let actions = row()
        .flex_wrap()
        .w_full()
        .gap(10.0)
        .center_y()
        .child(
            accent_btn("hero-play", Some(&icons::PLAY), tr!("action.play"), t)
                .min_w(btn_min_w)
                .on_press(move |s: &mut Lyra| play(s, Start::Play)),
        )
        .child(
            accent_btn(
                "hero-shuffle",
                Some(&icons::SHUFFLE),
                tr!("action.shuffle"),
                t,
            )
            .min_w(btn_min_w)
            .on_press(move |s: &mut Lyra| on_play(s, Start::Shuffle)),
        )
        .child(super::library::hero_library(h.in_library, t, on_add))
        .child(menu::more_button(
            format!("hero-more-{}", h.id),
            tr!("label.more"),
            34.0,
            h.menu,
            t.text2,
            t,
        ));

    let mut info = col()
        .key("hero-info")
        .min_w(0.0)
        .gap(if stacked { 14.0 } else { 16.0 })
        .child(top_info)
        .child(actions);
    info = if stacked {
        info.w_full()
    } else {
        info.grow(1.0)
            .shrink()
            .min_h(side)
            .justify_between()
            .pt(6.0)
    };
    (if stacked { col() } else { row() })
        .key("hero")
        .w(width)
        .pb(24.0)
        .gap(if stacked { 16.0 } else { 28.0 })
        .items_start()
        .child(art)
        .child(info)
}

pub(super) fn tracklist_head(album_col_w: Option<f32>, reorderable: bool, t: Theme) -> El {
    // Matches trailing cells in `song_row`: `row_mark(26) + gap(12) + more(26) = 64`, plus
    // `grip(22) + gap(12) = 34` when drag-to-reorder is active.
    let trailing_w = if reorderable { 98.0 } else { 64.0 };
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
                .child(text("#").font(theme::SMALL).color(t.text3)),
        )
        .child(
            text(tr!("label.song"))
                .font(theme::SMALL)
                .color(t.text3)
                .grow(1.0),
        )
        .child_opt(album_col_w.map(|aw| {
            text(tr!("label.album"))
                .key("tl-head-album")
                .font(theme::SMALL)
                .color(t.text3)
                .w(aw)
        }))
        .child(el().w(trailing_w))
        .child(
            row()
                .key("tl-head-time")
                .w(44.0)
                .justify_end()
                .child(text(tr!("label.time")).font(theme::SMALL).color(t.text3)),
        )
}

pub(super) fn album_col_width(w: f32) -> Option<f32> {
    (w >= 660.0).then(|| (w * 0.28).clamp(150.0, 220.0))
}

fn popular_star_gutter(tr: &Track, popular: bool, current: bool, t: Theme) -> El {
    if popular {
        el().key(format!("popular-{}", tr.id))
            .size(12.0, 12.0)
            .center()
            .role("status")
            .label(tr!("label.popular"))
            .child(ic(
                &icons::STAR,
                11.0,
                if current { t.accent_text } else { t.text2 },
            ))
    } else {
        el().size(12.0, 12.0).a11y_hidden()
    }
}

fn unplayed_dot(tr: &Track, t: Theme) -> El {
    el().key(format!("unplayed-{}", tr.id))
        .size(6.0, 6.0)
        .radius(3.0)
        .fill(t.accent)
        .role("status")
        .label(tr!("label.unplayed"))
}

const ROW_DRAG_MATCH: &str = "playlist-row-drag";
const PLAYLIST_ROW_H: f32 = 48.0;

/// One track row: number (or accent bars while playing; play glyph on hover), title,
/// optional thumbnail/artist/album, hover "…" menu button and right-aligned duration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn song_row(
    s: &Lyra,
    tr: &Track,
    i: usize,
    with_thumb: bool,
    album_col_w: Option<f32>,
    show_number: bool,
    in_playlist: Option<&str>,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + 'static,
) -> El {
    let reorder_allowed = in_playlist.is_some_and(|p| s.can_reorder(p));
    song_row_inner(
        s,
        tr,
        i,
        with_thumb,
        album_col_w,
        show_number,
        in_playlist,
        reorder_allowed,
        t,
        on_press,
    )
}

#[allow(clippy::too_many_arguments)]
fn song_row_inner(
    s: &Lyra,
    tr: &Track,
    i: usize,
    with_thumb: bool,
    album_col_w: Option<f32>,
    show_number: bool,
    in_playlist: Option<&str>,
    reorder_allowed: bool,
    t: Theme,
    on_press: impl Fn(&mut Lyra) + 'static,
) -> El {
    let playable = tr.playable();
    let current = playable && s.now.as_ref().is_some_and(|n| n.id == tr.id);
    let playing = current && s.is_playing();
    let is_album_row = !with_thumb && in_playlist.is_none();
    let linked = is_album_row && s.linked_album_song.as_deref() == Some(tr.id.as_str());
    let is_popular = is_album_row && s.is_popular_track(tr);
    let is_unplayed = playable && !current && s.play_stats.is_unplayed(tr);
    let row_h = if with_thumb {
        THUMBNAIL_SONG_ROW_H
    } else {
        42.0
    };
    let active_fill = if t.dark {
        Color::WHITE.alpha(0.08)
    } else {
        Color::BLACK.alpha(0.055)
    };

    let lead: Option<El> = if !show_number {
        None
    } else {
        let num_w = if is_album_row { 24.0 } else { 28.0 };
        let cell = if current {
            el().w(num_w)
                .center()
                .child(kit::equalizer("eq", playing, t.accent))
        } else {
            let num = if with_thumb {
                i + 1
            } else {
                tr.track_number.map_or(i + 1, |n| n as usize)
            };
            let number = text(format!("{num}")).font(theme::NUM).color(t.text3);
            let slot = el().w(num_w).h(20.0).center();
            if playable {
                slot.child(number.group_opacity(1.0, 0.0)).child(
                    pin_fill(el()).center().group_opacity(0.0, 1.0).child(ic(
                        &icons::PLAY,
                        12.5,
                        t.accent_text,
                    )),
                )
            } else {
                slot.child(number)
            }
        };
        Some(if is_album_row {
            row()
                .w(38.0)
                .h(20.0)
                .center_y()
                .gap(2.0)
                .child(popular_star_gutter(tr, is_popular, current, t))
                .child(cell)
        } else {
            cell
        })
    };

    let title_row = kit::title_with_explicit(
        &tr.title,
        if current {
            theme::BODY_STRONG
        } else {
            theme::BODY
        },
        if current { t.accent_text } else { t.text },
        6.0,
        tr.explicit,
        false,
        t,
    )
    .child_opt(
        tr.is_music_video
            .then(|| text(tr!("label.video")).font(theme::SMALL).color(t.text3)),
    )
    .child_opt(is_unplayed.then(|| unplayed_dot(tr, t)));

    let more_key: Rc<str> = Rc::from(format!("more-{}-{}-{i}", in_playlist.unwrap_or("x"), tr.id));
    let target = Rc::new(MenuTarget::Track {
        track: Box::new(tr.clone()),
        playlist: in_playlist.map(|p| (p.to_string(), i)),
    });
    let reorder = in_playlist.filter(|_| reorder_allowed);
    let drag = s
        .row_drag
        .as_ref()
        .filter(|d| d.armed && Some(d.playlist.as_str()) == reorder);
    let settle_this = drag.is_none()
        && s.row_drag_settle
            .as_ref()
            .is_some_and(|(p, idx, _)| Some(p.as_str()) == reorder && *idx == i);
    let settle_cancelled = drag.is_none()
        && s.row_drag_settle
            .as_ref()
            .is_some_and(|(p, _, cancelled)| *cancelled && Some(p.as_str()) == reorder);

    let row_label: Cow<'_, str> = match tr.availability {
        Availability::Available => Cow::Borrowed(tr.title.as_str()),
        Availability::Unavailable => {
            Cow::Owned(tr!("collection.row_unavailable", title = tr.title))
        }
        Availability::Unreleased => match tr.release_date.as_deref().and_then(i18n::release_date) {
            Some(date) => Cow::Owned(tr!(
                "collection.row_releases",
                title = tr.title,
                date = date
            )),
            None => Cow::Owned(tr!("collection.row_unreleased", title = tr.title)),
        },
    };

    let sec_target = Rc::clone(&target);
    let sec_anchor = Rc::clone(&more_key);
    let mut r = row()
        .key(format!("row-{}-{i}", tr.id))
        .w_full()
        .h(row_h)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .hover_group()
        .focusable(true)
        .label(row_label.as_ref())
        .on_secondary_press(move |s: &mut Lyra, _, tx: &mut rune::Tx| {
            menu::open(s, tx, (*sec_target).clone(), sec_anchor.to_string());
        })
        // Removing the divider shifts every unkeyed child by one, so a track
        // switch interpolates the thumbnail into a row-wide hairline.
        .child(
            el().pin(Some(12.0), None, Some(12.0), Some(0.0))
                .h(t.hair)
                .fill(if current {
                    Color::TRANSPARENT
                } else {
                    t.sep_subtle
                })
                .a11y_hidden(),
        );
    r = if playable {
        if tr.is_music_video {
            let video_target = Rc::clone(&target);
            r.hover(t.hover)
                .press(t.press)
                .role("button")
                .label(tr!("action.watch_video", title = tr.title))
                .on_press(move |s: &mut Lyra| {
                    if let MenuTarget::Track { track, .. } = &*video_target {
                        s.open_video(track.as_ref());
                    }
                })
        } else {
            r.hover(t.hover)
                .press(t.press)
                .role("button")
                .on_press(on_press)
        }
    } else {
        r.opacity(0.5)
    }
    .child_opt(linked.then(|| {
        pin_fill(el().key(format!("row-linked-{}", tr.id)))
            .radius(8.0)
            .fill(if t.dark {
                Color::WHITE.alpha(0.11)
            } else {
                Color::BLACK.alpha(0.075)
            })
            .a11y_hidden()
    }))
    .child_opt(lead);
    if linked {
        r = r
            .description_static(tr!("collection.linked_song"))
            .a11y_selected(true);
    }

    let dragging_this = drag.is_some_and(|d| d.from == i);
    if current {
        r = r.fill(active_fill);
    } else if !i.is_multiple_of(2) {
        r = r.fill(t.row_alt);
    }
    if let Some(d) = drag {
        r = r.animated_changes();
        if dragging_this {
            // Keep the grabbed row's grip mounted for drag capture while the lifted proxy paints
            // above neighbors, tracking `dy` 1:1 so cancel/same-slot release springs smoothly back.
            r = r
                .opacity(0.0)
                .opacity_motion(rune::Spring::NONE)
                .offset(0.0, d.dy)
                .offset_motion(rune::Spring::NONE);
        } else if d.from < i && i <= d.to {
            r = r.offset(0.0, -row_h).offset_motion(theme::SNAP);
        } else if d.to <= i && i < d.from {
            r = r.offset(0.0, row_h).offset_motion(theme::SNAP);
        } else {
            r = r.offset_motion(theme::SNAP);
        }
    } else if settle_this {
        r = r
            .animated_changes()
            .opacity_motion(rune::Spring::NONE)
            .matched(ROW_DRAG_MATCH)
            .matched_in_place()
            .matched_motion(theme::SNAP);
    } else if settle_cancelled {
        r = r.animated_changes();
    }

    if with_thumb {
        let mut thumb = el()
            .size(34.0, 34.0)
            .radius(4.0)
            .clip_rounded(4.0)
            .child(kit::thumb(s, tr, 34.0, t));
        if playable && !show_number {
            thumb = thumb.child(
                pin_fill(el())
                    .center()
                    .fill(Color::BLACK.alpha(0.45))
                    .group_opacity(if current { 1.0 } else { 0.0 }, 1.0)
                    .child(if current {
                        kit::equalizer("eq", playing, Color::WHITE)
                    } else {
                        ic(&icons::PLAY, 12.0, Color::WHITE)
                    }),
            );
        }
        r = r.child(thumb);
    }

    let title_col = if with_thumb {
        let artist_el = if !tr.artist.is_empty() && s.can_open_track_artist(tr) {
            let artist_target = Rc::clone(&target);
            row().w_full().min_w(0.0).child(
                row()
                    .key(format!("row-artist-{}-{i}", tr.id))
                    .shrink()
                    .min_w(0.0)
                    .role("link")
                    .label(tr.artist.as_str())
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover_group()
                    .on_press(move |s: &mut Lyra| {
                        if let MenuTarget::Track { track, .. } = &*artist_target {
                            s.open_track_artist(track.as_ref());
                        }
                    })
                    .child(
                        text(tr.artist.as_str())
                            .font(theme::SMALL)
                            .color(t.text2)
                            .group_color(t.text)
                            .shrink()
                            .min_w(0.0)
                            .truncate(),
                    ),
            )
        } else {
            text(tr.artist.as_str())
                .font(theme::SMALL)
                .color(t.text2)
                .w_full()
                .truncate()
        };
        col()
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .gap(1.0)
            .child(title_row)
            .child(artist_el)
    } else {
        el().grow(1.0).shrink().min_w(0.0).child(title_row)
    };

    let album_col = album_col_w.map(|aw| {
        if !tr.album.is_empty() && s.can_open_track_album(tr) {
            let album_target = Rc::clone(&target);
            row().w(aw).min_w(0.0).child(
                row()
                    .key(format!("row-album-{}-{i}", tr.id))
                    .shrink()
                    .min_w(0.0)
                    .role("link")
                    .label(tr.album.as_str())
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .hover_group()
                    .on_press(move |s: &mut Lyra| {
                        if let MenuTarget::Track { track, .. } = &*album_target {
                            s.open_track_album(track.as_ref());
                        }
                    })
                    .child(
                        text(tr.album.as_str())
                            .font(theme::SMALL)
                            .color(t.text2)
                            .group_color(t.text)
                            .shrink()
                            .min_w(0.0)
                            .truncate(),
                    ),
            )
        } else {
            text(tr.album.as_str())
                .font(theme::SMALL)
                .color(t.text2)
                .w(aw)
                .truncate()
        }
    });

    let time = match tr.availability {
        Availability::Unreleased => tr
            .release_date
            .as_deref()
            .and_then(i18n::release_date_short)
            .unwrap_or_default(),
        Availability::Unavailable if tr.duration_ms == 0 => String::new(),
        _ => fmt_time(tr.duration_ms),
    };
    r.child(title_col)
        .child_opt(album_col)
        .child_opt(reorder.map(|pid| menu::grip(pid.to_string(), tr.id.clone(), i, row_h, t)))
        .child(super::library::row_mark(s, tr, t))
        .child(
            menu::more_button_rc(
                more_key,
                tr!("label.track_options"),
                26.0,
                target,
                t.text2,
                t,
            )
            .radius(5.0)
            .group_opacity(0.0, 1.0),
        )
        .child(
            row()
                .w(44.0)
                .justify_end()
                .child(text(time).font(theme::NUM).color(t.text3)),
        )
}

/// Elevated visual copy of the actively dragged playlist track row. Lives outside `virtual_rows`
/// so it remains smoothly glued to the pointer even if auto-scroll moves the origin slot outside
/// the virtualized window, then hands off to the destination row via `ROW_DRAG_MATCH`.
fn song_row_drag_proxy(s: &Lyra, tr: &Track, i: usize, album_col_w: Option<f32>, t: Theme) -> El {
    let playable = tr.playable();
    let current = playable && s.now.as_ref().is_some_and(|n| n.id == tr.id);
    let playing = current && s.is_playing();
    let lead = if current {
        el().w(28.0)
            .center()
            .child(kit::equalizer("drag-eq", playing, t.accent))
    } else {
        el().w(28.0)
            .h(20.0)
            .center()
            .child(text(format!("{}", i + 1)).font(theme::NUM).color(t.text3))
    };
    let title_row = kit::title_with_explicit(
        &tr.title,
        if current {
            theme::BODY_STRONG
        } else {
            theme::BODY
        },
        if current { t.accent_text } else { t.text },
        6.0,
        tr.explicit,
        false,
        t,
    )
    .child_opt(
        tr.is_music_video
            .then(|| text(tr!("label.video")).font(theme::SMALL).color(t.text3)),
    );
    let thumb = el()
        .size(34.0, 34.0)
        .radius(4.0)
        .clip_rounded(4.0)
        .child(kit::thumb(s, tr, 34.0, t));
    let title_col = col()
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
        );
    let album_col = album_col_w.map(|aw| {
        text(tr.album.as_str())
            .font(theme::SMALL)
            .color(t.text2)
            .w(aw)
            .truncate()
    });
    let time = match tr.availability {
        Availability::Unreleased => tr
            .release_date
            .as_deref()
            .and_then(i18n::release_date_short)
            .unwrap_or_default(),
        Availability::Unavailable if tr.duration_ms == 0 => String::new(),
        _ => fmt_time(tr.duration_ms),
    };
    let mut r = row()
        .key("row-drag-proxy")
        .w_full()
        .h(PLAYLIST_ROW_H)
        .px(10.0)
        .gap(12.0)
        .center_y()
        .radius(8.0)
        .continuous_corners()
        .fill(t.surface)
        .border(t.hair, t.sep)
        .shadow(4.0, 14.0, t.shadow)
        .cursor(Cursor::Grabbing)
        .child(lead)
        .child(thumb)
        .child(title_col)
        .child_opt(album_col)
        .child(
            el().size(22.0, 26.0)
                .center()
                .child(ic(&icons::GRIP, 14.0, t.text2)),
        )
        .child(el().size(26.0, 26.0))
        .child(el().size(26.0, 26.0))
        .child(
            row()
                .w(44.0)
                .justify_end()
                .child(text(time).font(theme::NUM).color(t.text3)),
        );
    if !playable {
        r = r.opacity(0.5);
    }
    r
}

const DISC_H: f32 = 38.0;

/// The disc that begins at each song, for an album that has more than one.
fn disc_starts(tracks: &[Track]) -> Vec<Option<u32>> {
    if !tracks.iter().any(|track| track.disc_number > Some(1)) {
        return Vec::new();
    }
    let mut last = None;
    tracks
        .iter()
        .map(|track| {
            let disc = track.disc_number.filter(|&disc| last != Some(disc));
            last = track.disc_number.or(last);
            disc
        })
        .collect()
}

fn disc_heading(disc: u32, t: Theme) -> El {
    row()
        .key("disc")
        .w_full()
        .h(DISC_H)
        .px(10.0)
        .pb(8.0)
        .items_end()
        .child(kit::label(
            tr!("label.disc", disc = disc),
            theme::SMALL_STRONG,
            t.text2,
        ))
}

#[allow(clippy::too_many_arguments)]
fn track_scroller(
    s: &Lyra,
    target_page: &Page,
    is_departing_stage: bool,
    head: El,
    footer: Option<El>,
    extras: Option<El>,
    tracks: &[Track],
    with_thumb: bool,
    album_col_w: Option<f32>,
    tint: Option<Color>,
    lead: f32,
    pad: f32,
    trail: f32,
    t: Theme,
) -> El {
    let page = target_page.clone();
    let page2 = target_page.clone();
    let row_h = if with_thumb { 48.0 } else { 42.0 };
    let order_ver = match target_page {
        Page::Playlist(id) => s.track_order.get(id).map(|v| v.as_slice()),
        _ => None,
    };
    let version = (
        target_page.key(),
        album_col_w.map(f32::to_bits),
        tracks.as_ptr() as usize,
        tracks.len(),
        tracks.first().map(|t| t.id.as_str()),
        tracks.last().map(|t| t.id.as_str()),
        order_ver,
    );
    let discs: Rc<[Option<u32>]> = disc_starts(tracks).into();
    let starts = Rc::clone(&discs);
    let list = col()
        .key("tracks")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            tracks.len(),
            row_h,
            move |s: &Lyra, i, emit| match tracks_of(s, &page).and_then(|tr| tr.get(i)) {
                Some(tr) => kit::emit_indexed_key("", &tr.id, i, emit),
                None => kit::emit_indexed_key("missing-", "", i, emit),
            },
            move |s: &Lyra, i| {
                let Some(tr) = tracks_of(s, &page2).and_then(|tr| tr.get(i)) else {
                    return el();
                };
                let p = page2.clone();
                let song = song_row(
                    s,
                    tr,
                    i,
                    with_thumb,
                    album_col_w,
                    true,
                    match &page2 {
                        Page::Playlist(id) => Some(id.as_str()),
                        _ => None,
                    },
                    t,
                    move |s: &mut Lyra| match &p {
                        Page::Album(id) => s.play_album(&id.clone(), Start::Track(i)),
                        Page::Playlist(id) => s.play_playlist(&id.clone(), Start::Track(i)),
                        _ => {}
                    },
                );
                match discs.get(i).copied().flatten() {
                    Some(disc) => col().w_full().child(disc_heading(disc, t)).child(song),
                    None => song,
                }
            },
        )
        .virtual_row_heights(move |_: &Lyra, i| match starts.get(i) {
            Some(Some(_)) => row_h + DISC_H,
            _ => row_h,
        })
        .virtual_row_heights_version(&version)
        .virtual_rows_version((crate::i18n::revision(), version))
        .virtual_overscan(1.0, 0.5)
        .virtual_fill(VirtualFill::Lazy);

    let inner = col()
        .key("scroll-body")
        .w_full()
        .pl(lead + pad)
        .pr(trail)
        .pt(TOP + 8.0)
        .pb(BOTTOM_CLEAR)
        .gap(0.0)
        .motion(rune::Spring::NONE)
        .child(head)
        .child(if album_col_w.is_some() {
            tracklist_head(album_col_w, false, t)
        } else {
            kit::divider(t)
        })
        .child(list)
        .child_opt(extras)
        .child_opt(footer);

    let inner = attach_scroll_restore_body(s, inner, is_departing_stage);

    let viewport = col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .key("scroll-wrap")
                .w_full()
                .child(header_tint(tint, t))
                .child(inner),
        );
    attach_scroll_restore_viewport(s, viewport, is_departing_stage)
}

/// A wash of the artwork's own background colour behind an album or playlist header.
fn header_tint(tint: Option<Color>, t: Theme) -> El {
    let band = el()
        .key("header-tint")
        .pin(Some(0.0), Some(0.0), Some(0.0), None)
        .h(TOP + 8.0 + 260.0 + 140.0)
        .a11y_hidden();
    let Some(c) = tint else { return band };
    let [l, a, b, _] = c.to_oklab();
    let (chroma, hue) = ((a * a + b * b).sqrt(), b.atan2(a).to_degrees());
    let (c, strength) = if t.dark {
        (
            rune::oklch(l.clamp(0.40, 0.52), chroma.clamp(0.02, 0.10), hue),
            0.42,
        )
    } else {
        (
            rune::oklch(l.clamp(0.80, 0.90), chroma.clamp(0.02, 0.07), hue),
            0.60,
        )
    };
    band.linear_gradient(
        PI,
        [
            (0.0, c.alpha(strength)),
            (0.55, c.alpha(strength * 0.55)),
            (1.0, c.alpha(0.0)),
        ],
    )
}

fn art_tint(art: Option<&lyra_core::Artwork>) -> Option<Color> {
    art.and_then(|a| a.bg_color.as_deref()).and_then(parse_hex)
}

fn tracks_of<'a>(s: &'a Lyra, page: &Page) -> Option<&'a [Track]> {
    match page {
        Page::Album(id) => s
            .albums
            .get(id)
            .and_then(Load::ready)
            .map(|a| a.tracks.as_slice()),
        Page::Playlist(id) => s
            .playlists
            .get(id)
            .and_then(Load::ready)
            .map(|p| p.tracks.as_slice()),
        _ => None,
    }
}

fn more_by_title(artist: &str) -> Cow<'static, str> {
    if artist.is_empty() {
        Cow::Borrowed(tr!("collection.more_by_unknown"))
    } else {
        Cow::Owned(tr!("collection.more_by", artist = artist))
    }
}

#[cfg(test)]
fn album_shelf_titles(album: &Album) -> Vec<String> {
    let mut titles = Vec::new();
    if !album.more_by.is_empty() {
        titles.push(more_by_title(&album.artist).into_owned());
    }
    if !album.related.is_empty() {
        titles.push(tr!("collection.also_like").into());
    }
    if !album.other_versions.is_empty() {
        titles.push(tr!("collection.other_versions").into());
    }
    titles
}

fn album_shelves(s: &Lyra, page_key: &str, album: &Album, w: f32, t: Theme) -> Option<El> {
    if album.more_by.is_empty() && album.related.is_empty() && album.other_versions.is_empty() {
        return None;
    }
    let mut body = col().key("album-shelves").w_full().pt(28.0).gap(28.0);
    let mut i = 0usize;
    let more_title = (!album.more_by.is_empty()).then(|| more_by_title(&album.artist));
    for (list_kind, base_key, title, list) in [
        (
            0usize,
            "more-by",
            more_title.as_deref().unwrap_or(""),
            &album.more_by,
        ),
        (
            1,
            "related-albums",
            tr!("collection.also_like"),
            &album.related,
        ),
        (
            2,
            "other-versions",
            tr!("collection.other_versions"),
            &album.other_versions,
        ),
    ] {
        if !list.is_empty() {
            let key = format!("{base_key}-{}", album.id);
            // Linked library albums resolve to a catalog ID, but stay cached under the
            // requested page key, so the live shelf lookup must use that key.
            let page_key: Rc<str> = Rc::from(page_key);
            body = body.child(shelf_row_at(
                s,
                &key,
                title,
                list.len(),
                move |s: &Lyra, idx| {
                    let album = s.albums.get(page_key.as_ref()).and_then(Load::ready)?;
                    let list = match list_kind {
                        0 => &album.more_by,
                        1 => &album.related,
                        _ => &album.other_versions,
                    };
                    list.get(idx).map(ItemRef::Album)
                },
                168.0,
                w,
                i,
                t,
            ));
            i += 1;
        }
    }
    Some(body)
}

/// "12 songs, 45 minutes".
pub(super) fn collection_length(count: usize, total_ms: u64) -> String {
    let songs = tr_count!("count.songs", count);
    tr!(
        "collection.length",
        songs = songs,
        length = fmt_total(total_ms)
    )
}

fn collection_footer(
    key: &str,
    count: usize,
    total_ms: u64,
    copyright: Option<&str>,
    t: Theme,
) -> El {
    col()
        .key(key)
        .w_full()
        .pt(20.0)
        .gap(4.0)
        .child(kit::label(
            collection_length(count, total_ms),
            theme::SMALL,
            t.text3,
        ))
        .child_opt(copyright.map(|cp| kit::label_wrap(cp, theme::SMALL, t.text3)))
}

#[allow(clippy::too_many_arguments)]
fn album_page(
    s: &Lyra,
    target_page: &Page,
    id: &str,
    hero_match: Option<&str>,
    is_departing_stage: bool,
    lead: f32,
    pad: f32,
    trail: f32,
    w: f32,
    t: Theme,
) -> El {
    match s.albums.get(id) {
        Some(Load::Ready(a)) => {
            let total: u64 = a.tracks.iter().map(|tr| tr.duration_ms).sum();
            let meta = match (a.genre.as_deref(), i18n::album_release(a)) {
                (Some(g), Some(when)) => format!("{g} · {when}"),
                (Some(g), None) => g.to_string(),
                (None, Some(when)) => when,
                (None, None) => String::new(),
            };
            let page_id = id.to_string();
            let aid_add = a.id.clone();
            let h = hero(
                s,
                target_page,
                hero_match,
                is_departing_stage,
                Hero {
                    id: &a.id,
                    title: &a.title,
                    by: &a.artist,
                    by_page: a
                        .artist_id
                        .as_deref()
                        .filter(|cid| s.can_open_catalog_artist_id(cid))
                        .map(|cid| Page::Artist(cid.to_string())),
                    meta,
                    notes: a.editorial_notes.as_deref(),
                    art: a.artwork.as_ref(),
                    favorite_art: false,
                    motion: a
                        .tracks
                        .iter()
                        .find(|tr| !lyra_core::is_library_song_id(&tr.id))
                        .map(|tr| lyra_core::MotionTarget::Song(tr.id.clone())),
                    traits: a.traits,
                    menu: MenuTarget::Album(a.id.clone()),
                    explicit: a.explicit,
                    in_library: s.album_in_library(a),
                },
                w,
                t,
                move |s, start| s.play_album(&page_id, start),
                move |s| s.add_album_to_library(&aid_add),
            );
            let foot = collection_footer(
                "album-footer",
                a.tracks.len(),
                total,
                a.copyright.as_deref(),
                t,
            );
            track_scroller(
                s,
                target_page,
                is_departing_stage,
                h,
                Some(foot),
                album_shelves(s, id, a, w, t),
                &a.tracks,
                false,
                None,
                art_tint(a.artwork.as_ref()),
                lead,
                pad,
                trail,
                t,
            )
        }
        Some(Load::Failed(e)) => scroller(
            s,
            failed("album-failed", e, t),
            lead,
            pad,
            trail,
            is_departing_stage,
        ),
        _ => scroller(
            s,
            hero_loading(s, target_page, hero_match, is_departing_stage, w, t),
            lead,
            pad,
            trail,
            is_departing_stage,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn playlist_page(
    s: &Lyra,
    target_page: &Page,
    id: &str,
    hero_match: Option<&str>,
    is_departing_stage: bool,
    lead: f32,
    pad: f32,
    trail: f32,
    w: f32,
    t: Theme,
) -> El {
    match s.playlists.get(id) {
        Some(Load::Ready(p)) => {
            let (total, traits) = summarize_playlist_tracks(&p.tracks);
            let pid = p.id.clone();
            let pid_add = p.id.clone();
            let count = p.tracks.len();
            let mut meta = collection_length(count, total);
            if s.has_custom_order(&p.id) {
                meta.push_str(tr!("collection.custom_order"));
            }
            let favorite_art = kit::is_favorite_playlist_art(p)
                && p.artwork.as_ref().is_none_or(|a| a.url_template.is_empty())
                && s.art.get(p.artwork.as_ref()).is_none();
            let motion = (!favorite_art && !p.is_library && !p.id.starts_with("p."))
                .then(|| lyra_core::MotionTarget::Playlist(p.id.clone()));
            let h = hero(
                s,
                target_page,
                hero_match,
                is_departing_stage,
                Hero {
                    id: &p.id,
                    title: &p.title,
                    by: &p.curator,
                    by_page: None,
                    meta,
                    notes: p.description.as_deref(),
                    art: p.artwork.as_ref(),
                    favorite_art,
                    motion,
                    traits,
                    menu: MenuTarget::Playlist(p.id.clone()),
                    explicit: false,
                    in_library: s.playlist_in_library(p),
                },
                w,
                t,
                move |s, start| s.play_shown_playlist(&pid, start),
                move |s| s.add_playlist_to_library(&pid_add),
            );
            let filtered = !s.playlist_filter.text.trim().is_empty();
            let indices = s.shown_playlist_tracks(id, &p.tracks);
            let tools = playlist_tools(s, indices.len(), p.tracks.len(), filtered, t);
            let foot = if filtered && indices.is_empty() {
                None
            } else if filtered {
                let shown_ms: u64 = indices
                    .iter()
                    .filter_map(|&idx| p.tracks.get(idx))
                    .map(|tr| tr.duration_ms)
                    .sum();
                Some(collection_footer(
                    "playlist-footer",
                    indices.len(),
                    shown_ms,
                    None,
                    t,
                ))
            } else {
                Some(collection_footer(
                    "playlist-footer",
                    p.tracks.len(),
                    total,
                    None,
                    t,
                ))
            };
            playlist_track_scroller(
                s,
                target_page,
                is_departing_stage,
                id,
                h,
                tools,
                foot,
                &p.tracks,
                indices,
                filtered,
                album_col_width(w),
                art_tint(p.artwork.as_ref()).or_else(|| favorite_art.then_some(t.accent)),
                lead,
                pad,
                trail,
                t,
            )
        }
        Some(Load::Failed(e)) => scroller(
            s,
            failed("playlist-failed", e, t),
            lead,
            pad,
            trail,
            is_departing_stage,
        ),
        _ => scroller(
            s,
            hero_loading(s, target_page, hero_match, is_departing_stage, w, t),
            lead,
            pad,
            trail,
            is_departing_stage,
        ),
    }
}

fn playlist_tools(s: &Lyra, shown: usize, total: usize, filtered: bool, t: Theme) -> El {
    let filter_box = kit::toolbar_filter(
        "playlist-filter",
        "playlist-filter-input",
        "playlist-filter-clear",
        tr!("collection.filter"),
        tr!("collection.filter_placeholder"),
        &s.playlist_filter,
        |s: &mut Lyra| &mut s.playlist_filter,
        |s: &mut Lyra| s.clear_playlist_filter(),
        t,
    )
    .w(220.0)
    .max_w(260.0);

    let badge = filtered.then(|| {
        row()
            .key("playlist-filter-count")
            .h(kit::TOOLBAR_H)
            .px(10.0)
            .center_y()
            .radius(kit::TOOLBAR_R)
            .continuous_corners()
            .fill(t.surface_alt)
            .border(t.hair, t.sep)
            .role("status")
            .child(kit::label(
                tr!("collection.showing", shown = shown, total = total),
                theme::SMALL,
                t.text2,
            ))
    });

    row()
        .key("playlist-tools")
        .w_full()
        .pb(12.0)
        .flex_wrap()
        .gap(kit::TOOLBAR_GAP)
        .items_start()
        .child(filter_box)
        .child(playlist_sort_menu(s, t))
        .child_opt(badge)
}

fn playlist_sort_menu(s: &Lyra, t: Theme) -> El {
    let active = s.library_sort.playlist_tracks;
    let desc = s.library_sort.playlist_tracks_desc;
    kit::toolbar_sort_btn("playlist-sort-btn", active.label(), desc, t)
        .on_press(|s: &mut Lyra| s.toggle_playlist_sort_menu())
}

/// Floating Sort By popover anchored below the playlist page's `playlist-sort-btn`.
pub fn playlist_sort_popover(s: &Lyra, t: Theme) -> Option<El> {
    if !s.playlist_sort_open || s.fullscreen || s.mini.active {
        return None;
    }
    let Page::Playlist(id) = &s.page else {
        return None;
    };
    s.playlists.get(id).and_then(Load::ready)?;
    let active = s.library_sort.playlist_tracks;

    const OPTIONS: [(&str, PlaylistSort); 6] = [
        ("playlist-sort-manual", PlaylistSort::Manual),
        ("playlist-sort-title", PlaylistSort::Title),
        ("playlist-sort-artist", PlaylistSort::Artist),
        ("playlist-sort-album", PlaylistSort::Album),
        ("playlist-sort-duration", PlaylistSort::Duration),
        ("playlist-sort-date-added", PlaylistSort::DateAdded),
    ];

    let mut menu = col().min_w(188.0).padding(4.0);
    for (key, sort) in OPTIONS {
        let is_active = active == sort;
        menu = menu.child(
            row()
                .key(key)
                .w_full()
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .role("menuitemradio")
                .label(sort.label())
                .checked(is_active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .hover(t.glass.hover)
                .press(t.press)
                .on_press(move |s: &mut Lyra| s.set_playlist_track_sort(sort))
                .child(
                    kit::label(
                        sort.label(),
                        if is_active {
                            theme::SMALL_STRONG
                        } else {
                            theme::SMALL
                        },
                        if is_active { t.accent_text } else { t.text },
                    )
                    .grow(1.0),
                )
                .child_opt(is_active.then(|| ic(&icons::CHECK, 12.0, t.accent_text))),
        );
    }
    Some(kit::anchored_popover(
        menu,
        "playlist-sort-menu",
        Some(tr!("sort.songs")),
        10.0,
        "playlist-sort-btn".to_string(),
        Side::Bottom,
        Align::Start,
        6.0,
        Some((0.06, 0.95)),
        t,
        |s: &mut Lyra| s.playlist_sort_open = false,
    ))
}

#[allow(clippy::too_many_arguments)]
fn playlist_track_scroller(
    s: &Lyra,
    target_page: &Page,
    is_departing_stage: bool,
    playlist_id: &str,
    head: El,
    tools: El,
    footer: Option<El>,
    tracks: &[Track],
    indices: Arc<[usize]>,
    filtered: bool,
    album_col_w: Option<f32>,
    tint: Option<Color>,
    lead: f32,
    pad: f32,
    trail: f32,
    t: Theme,
) -> El {
    let empty_filter = filtered && !tracks.is_empty() && indices.is_empty();
    let can_reorder = s.can_reorder(playlist_id);
    let list_body = if empty_filter {
        kit::empty_state(
            "playlist-filter-empty",
            &icons::SEARCH,
            tr!("collection.filter_empty"),
            tr!("collection.filter_empty_note"),
            t,
        )
        .child(
            kit::secondary_btn(
                "playlist-filter-empty-clear",
                None,
                tr!("action.clear_filter"),
                t,
            )
            .on_press(|s: &mut Lyra| s.clear_playlist_filter()),
        )
    } else {
        let pid: Arc<str> = Arc::from(playlist_id);
        let key_pid = Arc::clone(&pid);
        let row_pid = Arc::clone(&pid);
        let key_indices = Arc::clone(&indices);
        let row_indices = Arc::clone(&indices);
        let order_ver = s.track_order.get(playlist_id).map(|v| v.as_slice());
        let version = (
            target_page.key(),
            album_col_w.map(f32::to_bits),
            s.library_sort.playlist_tracks as u8,
            s.library_sort.playlist_tracks_desc,
            s.playlist_filter.text.as_str(),
            tracks.as_ptr() as usize,
            tracks.len(),
            tracks.first().map(|tr| tr.id.as_str()),
            tracks.last().map(|tr| tr.id.as_str()),
            indices.as_ptr() as usize,
            indices.len(),
            order_ver,
        );
        let tracks_list = col()
            .key("tracks")
            .w_full()
            .growth(GrowthSpec::default())
            .instant_changes()
            .virtual_rows_key_with(
                indices.len(),
                PLAYLIST_ROW_H,
                move |s: &Lyra, i, emit| {
                    let tr = s
                        .playlists
                        .get(&*key_pid)
                        .and_then(Load::ready)
                        .and_then(|p| p.tracks.get(*key_indices.get(i)?));
                    match tr {
                        Some(tr) => kit::emit_indexed_key("", &tr.id, i, emit),
                        None => kit::emit_indexed_key("missing-", "", i, emit),
                    }
                },
                move |s: &Lyra, i| {
                    let Some(tr) = s
                        .playlists
                        .get(&*row_pid)
                        .and_then(Load::ready)
                        .and_then(|p| p.tracks.get(*row_indices.get(i)?))
                    else {
                        return el();
                    };
                    let play_pid = Arc::clone(&row_pid);
                    let play_indices = Arc::clone(&row_indices);
                    song_row_inner(
                        s,
                        tr,
                        i,
                        true,
                        album_col_w,
                        true,
                        Some(&row_pid),
                        can_reorder,
                        t,
                        move |s: &mut Lyra| s.play_playlist_filtered(&play_pid, &play_indices, i),
                    )
                },
            )
            .virtual_rows_version((crate::i18n::revision(), can_reorder, version))
            .virtual_overscan(1.0, 0.5)
            .virtual_fill(VirtualFill::Lazy);
        let drag_proxy = s
            .row_drag
            .as_ref()
            .filter(|d| d.armed && d.playlist == playlist_id && can_reorder)
            .and_then(|d| {
                let tr = tracks.get(*indices.get(d.from)?)?;
                Some(
                    song_row_drag_proxy(s, tr, d.from, album_col_w, t)
                        .pin(
                            Some(0.0),
                            Some(d.from as f32 * PLAYLIST_ROW_H),
                            Some(0.0),
                            None,
                        )
                        .offset(0.0, d.dy)
                        .offset_motion(rune::Spring::NONE)
                        .raise()
                        .matched(ROW_DRAG_MATCH)
                        .matched_in_place()
                        .matched_motion(theme::SNAP)
                        .a11y_hidden(),
                )
            });
        col()
            .key("tracks-stage")
            .w_full()
            .child(tracks_list)
            .child_opt(drag_proxy)
    };

    let inner = col()
        .key("scroll-body")
        .w_full()
        .pl(lead + pad)
        .pr(trail)
        .pt(TOP + 8.0)
        .pb(BOTTOM_CLEAR)
        .gap(0.0)
        .motion(rune::Spring::NONE)
        .child(head)
        .child(tools)
        .child(if !empty_filter && album_col_w.is_some() {
            tracklist_head(album_col_w, can_reorder, t)
        } else {
            kit::divider(t)
        })
        .child(list_body)
        .child_opt(footer);

    let inner = attach_scroll_restore_body(s, inner, is_departing_stage);

    let viewport = col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .key("scroll-wrap")
                .w_full()
                .child(header_tint(tint, t))
                .child(inner),
        );
    attach_scroll_restore_viewport(s, viewport, is_departing_stage)
}

fn summarize_playlist_tracks(tracks: &[Track]) -> (u64, lyra_core::AudioTraits) {
    let mut total = 0u64;
    let mut lossless = !tracks.is_empty();
    let mut hi_res = lossless;
    let mut atmos = lossless;
    let mut dolby_audio = lossless;
    for tr in tracks {
        total += tr.duration_ms;
        lossless &= tr.traits.lossless;
        hi_res &= tr.traits.hi_res_lossless;
        atmos &= tr.traits.atmos;
        dolby_audio &= tr.traits.dolby_audio;
    }
    (
        total,
        lyra_core::AudioTraits {
            lossless,
            hi_res_lossless: hi_res,
            atmos,
            dolby_audio,
        },
    )
}

fn hero_loading(
    s: &Lyra,
    target_page: &Page,
    hero_match: Option<&str>,
    is_departing_stage: bool,
    width: f32,
    t: Theme,
) -> El {
    let mid = hero_matched_id_for(target_page, hero_match);
    let stacked = width < 580.0;
    let side = if stacked {
        (width * 0.42).clamp(150.0, 220.0)
    } else {
        (width - 310.0).clamp(160.0, 260.0)
    };
    if !is_departing_stage {
        s.note_hero_bottom(TOP + 8.0 + side);
    }
    let bar_w = if stacked {
        width.min(320.0)
    } else {
        (width - side - 28.0).clamp(140.0, 320.0)
    };
    let sk = kit::skeleton("sk-art", side, side, 10.0, t);
    let art = if is_departing_stage {
        sk.matched(mid).matched_motion(theme::FLIGHT)
    } else {
        kit::apply_flight_match(sk, s, mid)
    };
    let bars = col()
        .gap(12.0)
        .pt(8.0)
        .child(kit::skeleton("sk-t1", bar_w, 32.0, 6.0, t))
        .child(kit::skeleton(
            "sk-t2",
            (bar_w * 0.6).max(100.0),
            22.0,
            5.0,
            t,
        ))
        .child(kit::skeleton(
            "sk-t3",
            (bar_w * 0.78).max(120.0),
            14.0,
            4.0,
            t,
        ));
    (if stacked { col() } else { row() })
        .key("hero-loading")
        .w(width)
        .gap(if stacked { 16.0 } else { 28.0 })
        .pt(6.0)
        .items_start()
        .child(art)
        .child(bars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreleased_rows_are_dimmed_and_inert_across_track_lists() {
        use rune::{Env, Runtime, TextEdit};
        let tracks = vec![
            Track {
                id: "later".into(),
                title: "Later".into(),
                availability: lyra_core::Availability::Unreleased,
                release_date: Some("2999-01-22".into()),
                ..Default::default()
            },
            Track {
                id: "ready".into(),
                title: "Ready".into(),
                duration_ms: 120000,
                ..Default::default()
            },
        ];
        for page in [
            Page::Album("a".into()),
            Page::Playlist("p".into()),
            Page::Search,
        ] {
            let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
            app.sync = true;
            app.boot();
            let (later, ready) = if page == Page::Search {
                ("row-later-0", "row-ready-1")
            } else {
                ("later-0", "ready-1")
            };
            app.page = page;
            app.albums.insert(
                "a".into(),
                Load::Ready(Album {
                    id: "a".into(),
                    tracks: tracks.clone(),
                    ..Default::default()
                }),
            );
            app.playlists.insert(
                "p".into(),
                Load::Ready(lyra_core::Playlist {
                    id: "p".into(),
                    tracks: tracks.clone(),
                    ..Default::default()
                }),
            );
            app.query = TextEdit::new("songs");
            app.results_for = "songs".into();
            app.results = Load::Ready(lyra_core::SearchResults {
                songs: tracks.clone(),
                ..Default::default()
            });
            let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
            rt.frame(0.0);
            rt.click(later);
            assert!(rt.state.now.is_none());
            assert!(rt.state.toast.is_none());
            let elements = rt.elements();
            let row = |key: &str| {
                elements
                    .iter()
                    .find(|e| e.key.as_deref() == Some(key))
                    .unwrap()
            };
            assert!(row(later).focusable);
            assert_eq!(
                row(later).label.as_deref(),
                Some("Later, releases January 22, 2999")
            );
            let menu_x = |id: &str| {
                elements
                    .iter()
                    .find(|e| {
                        e.key
                            .as_deref()
                            .is_some_and(|key| key.starts_with("more-") && key.ends_with(id))
                    })
                    .unwrap()
                    .rect[0]
            };
            assert_eq!(menu_x("-later-0"), menu_x("-ready-1"));
            assert!(row(later).opacity < row(ready).opacity);
            assert!(elements.iter().any(|e| e.text.as_deref() == Some("Jan 22")));
            rt.click(ready);
            assert_eq!(rt.state.now.as_ref().unwrap().id, "ready");
        }
    }

    #[test]
    fn linked_library_album_shelves_render_from_the_requested_page_key() {
        use rune::{Env, Runtime};
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.albums.insert(
            "l.library-album".into(),
            Load::Ready(Album {
                id: "catalog-album-1".into(),
                title: "Library Copy".into(),
                artist: "Library Artist".into(),
                more_by: vec![Album {
                    id: "album-0".into(),
                    title: "After Hours".into(),
                    ..Album::default()
                }],
                related: vec![Album {
                    id: "album-1".into(),
                    title: "City Static".into(),
                    ..Album::default()
                }],
                other_versions: vec![Album {
                    id: "album-2".into(),
                    title: "Deluxe".into(),
                    ..Album::default()
                }],
                ..Album::default()
            }),
        );
        app.go(Page::Album("l.library-album".into()));
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let keys: Vec<String> = rt.elements().into_iter().filter_map(|e| e.key).collect();
        for prefix in [
            "card-more-by-",
            "card-related-albums-",
            "card-other-versions-",
        ] {
            assert!(
                keys.iter().any(|key| key.starts_with(prefix)),
                "linked library album shelf {prefix} is missing: {keys:?}"
            );
        }
    }

    #[test]
    fn album_shelves_hide_when_empty_and_name_the_artist() {
        assert!(album_shelf_titles(&Album::default()).is_empty());
        let album = Album {
            artist: "Neon Tides".into(),
            more_by: vec![Album {
                id: "b".into(),
                title: "After Hours".into(),
                ..Album::default()
            }],
            related: vec![Album {
                id: "r".into(),
                title: "Glass Gardens".into(),
                ..Album::default()
            }],
            other_versions: vec![Album {
                id: "v".into(),
                title: "Midnight Arcade (Deluxe)".into(),
                ..Album::default()
            }],
            ..Album::default()
        };
        assert_eq!(
            album_shelf_titles(&album),
            [
                "More by Neon Tides".to_string(),
                "You Might Also Like".to_string(),
                "Other Versions".to_string(),
            ]
        );
        assert_eq!(more_by_title(""), "More by this artist");
    }

    #[test]
    fn a_library_search_says_when_songs_could_not_be_loaded() {
        use rune::{Env, Runtime, TextEdit};
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.page = Page::Search;
        app.search_scope = SearchScope::Library;
        app.query = TextEdit::new("zzqx nothing");
        app.lib_songs = Load::Failed("network: unreachable".into());
        app.lib_albums = Load::Ready(Vec::new());
        app.lib_artists = Load::Ready(Vec::new());
        app.lib_playlists = Load::Ready(Vec::new());
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("library-search-failed-retry");
        rt.frame(0.1);
        assert!(rt.state.lib_songs.ready().is_some(), "the songs load again");
        assert!(rt.state.library_search_gap().is_none());

        // Also above what the rest of the library matched.
        rt.state.lib_albums = Load::Ready(vec![lyra_core::mock::album(0)]);
        rt.state.lib_songs = Load::Failed("network: unreachable".into());
        rt.state.query = TextEdit::new("midnight");
        rt.frame(0.2);
        rt.click("library-search-partial-retry");
        rt.frame(0.3);
        assert!(rt.state.library_search_gap().is_none());
    }

    #[test]
    fn song_row_artist_and_album_links_navigate_without_playing() {
        use rune::{Env, Runtime, TextEdit};
        let track = Track {
            id: "170000000000".into(),
            title: "Signal".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            artist_id: None,
            album_id: None,
            duration_ms: 180_000,
            ..Default::default()
        };
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.page = Page::Search;
        app.query = TextEdit::new("signal");
        app.results_for = "signal".into();
        app.results = Load::Ready(lyra_core::SearchResults {
            songs: vec![track.clone()],
            ..Default::default()
        });
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.click("row-artist-170000000000-0");
        rt.frame(0.1);
        assert!(rt.state.now.is_none(), "clicking artist should not play");
        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));

        rt.state.page = Page::Playlist("p.mine".into());
        rt.state.playlists.insert(
            "p.mine".into(),
            Load::Ready(lyra_core::Playlist {
                id: "p.mine".into(),
                title: "Mine".into(),
                tracks: vec![track],
                ..Default::default()
            }),
        );
        rt.frame(0.1);
        rt.click("row-album-170000000000-0");
        rt.frame(0.1);
        assert!(rt.state.now.is_none(), "clicking album should not play");
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
    }

    #[test]
    fn album_link_highlights_the_named_song_until_navigation() {
        let mut rt = nav_runtime((1280.0, 800.0), false);
        rt.update(|s, _| {
            s.open_linked_album("album-0".into(), Some("170000000000".into()));
        });
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        assert!(
            rt.find("row-linked-170000000000").is_some(),
            "album ?i= song should be visibly marked"
        );
        assert!(rt.find("row-linked-170000000001").is_none());

        rt.update(|s, _| s.go(Page::Home));
        settle_nav(&mut rt);
        assert_eq!(rt.state.linked_album_song, None);
        assert!(rt.find("row-linked-170000000000").is_none());
    }

    #[test]
    fn album_link_reveals_late_virtualized_track_with_focus_and_accessible_feedback() {
        use rune::{Env, Runtime};

        let tracks: Vec<Track> = (0..120)
            .map(|i| Track {
                id: format!("late-{i:03}"),
                title: format!("Late Track {i:03}"),
                artist: "Neon Tides".into(),
                album: "Long Album".into(),
                duration_ms: 180_000,
                track_number: Some((i + 1) as u32),
                ..Default::default()
            })
            .collect();
        let album = Album {
            id: "alb-long".into(),
            title: "Long Album".into(),
            artist: "Neon Tides".into(),
            tracks,
            ..Default::default()
        };
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.reduce_motion = true;
        app.boot();
        app.albums.insert("alb-long".into(), Load::Loading);
        app.go(Page::Album("alb-long".into()));
        app.open_linked_album("alb-long".into(), Some("late-100".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.poll = Some(|s, t, tx| s.tick(t, tx));
        for _ in 0..4 {
            rt.frame(0.02);
        }
        assert!(
            rt.find("late-100-100").is_none(),
            "the late track starts outside the album's first virtual viewport"
        );

        rt.update(|s, _| {
            s.albums.insert("alb-long".into(), Load::Ready(album));
            s.dirty = true;
        });
        for _ in 0..8 {
            rt.frame(0.02);
        }
        assert!(
            rt.find("late-100-100").is_some(),
            "revealing the linked song must mount the late virtualized row"
        );
        assert!(
            rt.find("row-linked-late-100").is_some(),
            "revealed late song keeps its linked highlight"
        );
        let row = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("late-100-100") && !e.exiting)
            .expect("late linked row");
        assert!(row.focused, "linked track row receives keyboard focus");
        assert_eq!(
            row.description.as_deref(),
            Some(tr!("collection.linked_song")),
            "linked row explains its marker to assistive technology"
        );
        assert!(
            !rt.state.linked_album_reveal,
            "the reveal runs once after the album loads"
        );
        let rect = rt
            .presented("late-100-100")
            .expect("presented linked row")
            .0;
        assert!(
            rect[1] >= 0.0 && rect[1] + rect[3] <= 800.5,
            "revealed row must be on screen: {rect:?}"
        );
        let announcements = rt.take_announcements();
        assert!(
            announcements
                .iter()
                .any(|(text, kind)| *kind == rune::LiveRegion::Polite
                    && text.contains("Late Track 100")
                    && text.contains("Long Album")),
            "revealed row announces song and album politely: {announcements:?}"
        );

        // The same album is already ready and laid out. A second `?i=` link must still reveal
        // and focus its own row even though the track list's layout rect never changes.
        rt.update(|s, _| {
            s.open_linked_album("alb-long".into(), Some("late-110".into()));
        });
        for _ in 0..8 {
            rt.frame(0.02);
        }
        assert!(
            rt.find("row-linked-late-110").is_some(),
            "second link moves the linked highlight"
        );
        let row = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("late-110-110") && !e.exiting)
            .expect("second late linked row");
        assert!(
            row.focused,
            "second linked track row receives keyboard focus"
        );
        assert_eq!(
            row.description.as_deref(),
            Some(tr!("collection.linked_song"))
        );
        assert!(!rt.state.linked_album_reveal);
        let rect = rt
            .presented("late-110-110")
            .expect("presented second linked row")
            .0;
        assert!(
            rect[1] >= 0.0 && rect[1] + rect[3] <= 800.5,
            "second revealed row must be on screen: {rect:?}"
        );
        let announcements = rt.take_announcements();
        assert!(
            announcements
                .iter()
                .any(|(text, kind)| *kind == rune::LiveRegion::Polite
                    && text.contains("Late Track 110")
                    && text.contains("Long Album")),
            "second revealed row announces song and album politely: {announcements:?}"
        );
    }

    #[test]
    fn album_page_renders_popular_markers_only_for_popular_tracks_and_keeps_alignment() {
        use rune::{Env, Runtime};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        let tracks = vec![
            Track {
                id: "pop-1".into(),
                title: "Hit Single".into(),
                artist: "Neon Tides".into(),
                duration_ms: 210_000,
                track_number: Some(1),
                popular: true,
                ..Default::default()
            },
            Track {
                id: "deep-2".into(),
                title: "Album Cut".into(),
                artist: "Neon Tides".into(),
                duration_ms: 195_000,
                track_number: Some(2),
                popular: false,
                ..Default::default()
            },
        ];
        app.albums.insert(
            "alb-pop".into(),
            Load::Ready(Album {
                id: "alb-pop".into(),
                title: "Test LP".into(),
                artist: "Neon Tides".into(),
                tracks,
                ..Default::default()
            }),
        );
        app.page = Page::Album("alb-pop".into());

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        let elements = rt.elements();
        let star = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("popular-pop-1"))
            .expect("popular track must render popular-* marker");
        assert_eq!(star.label.as_deref(), Some("Popular"));
        assert!(
            !elements
                .iter()
                .any(|e| e.key.as_deref() == Some("popular-deep-2")),
            "non-popular track must not render popular-* marker"
        );

        let title_x = |txt: &str| {
            elements
                .iter()
                .find(|e| e.text.as_deref() == Some(txt))
                .expect("title text")
                .rect[0]
        };
        assert_eq!(
            title_x("Hit Single"),
            title_x("Album Cut"),
            "popular star gutter must keep track titles aligned"
        );
    }

    #[test]
    fn track_rows_render_unplayed_dot_until_played() {
        use std::time::{Duration, Instant};

        use lyra_core::{PlayerState, PlayerStatus};
        use rune::{Env, Runtime};

        let baseline = crate::play_stats::parse_iso8601_unix("2026-06-01T00:00:00Z").unwrap();
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.play_stats = crate::play_stats::PlayStats::in_memory_at(baseline);
        app.boot();

        let unplayed = Track {
            id: "lib-fresh".into(),
            title: "Fresh Addition".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            duration_ms: 180_000,
            in_library: true,
            date_added: Some("2026-06-10T12:00:00Z".into()),
            ..Default::default()
        };
        let pre_existing = Track {
            id: "lib-old".into(),
            title: "Old Library Song".into(),
            artist: "Neon Tides".into(),
            album: "Midnight Arcade".into(),
            duration_ms: 180_000,
            in_library: true,
            date_added: Some("2024-03-01T12:00:00Z".into()),
            ..Default::default()
        };
        app.lib_songs = Load::Ready(vec![unplayed.clone(), pre_existing.clone()]);
        app.page = Page::Library(crate::app::LibTab::Songs);

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        assert!(
            rt.find("unplayed-lib-fresh").is_some(),
            "newly added unplayed library track must render unplayed-* dot"
        );
        assert!(
            rt.find("unplayed-lib-old").is_none(),
            "pre-baseline library track must not render unplayed-* dot"
        );

        // Clicking the track starts playback, immediately hiding the unplayed dot while active.
        rt.click("row-lib-fresh-0");
        rt.frame(0.1);
        assert_eq!(
            rt.state.now.as_ref().map(|t| t.id.as_str()),
            Some("lib-fresh")
        );
        assert!(
            rt.find("unplayed-lib-fresh").is_none(),
            "unplayed-* dot must hide while the track is playing"
        );

        // Playing the track for 30s triggers PlaySink (HistoryDue) and clears the dot permanently.
        let base = Instant::now();
        let unix_ms = (baseline + 900_000) * 1_000;
        let st0 = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(0),
            duration: Duration::from_secs(180),
            ..Default::default()
        };
        let st30 = PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::from_secs(30),
            duration: Duration::from_secs(180),
            ..Default::default()
        };
        rt.state.tick_play_sinks_at(&st0, base, unix_ms);
        assert!(rt.state.tick_play_sinks_at(
            &st30,
            base + Duration::from_secs(30),
            unix_ms + 30_000,
        ));
        // Switch away so the track is no longer currently playing; dot must stay gone!
        rt.state.now = None;
        rt.invalidate();
        rt.frame(0.2);

        assert!(
            rt.find("unplayed-lib-fresh").is_none(),
            "unplayed-* dot must disappear once track has been played"
        );
    }

    #[test]
    fn playlist_page_sort_and_filter_updates_rows_disables_reorder_and_plays_exact_track() {
        use rune::{Env, Runtime, TextEdit};

        let tracks = vec![
            Track {
                id: "trk-z".into(),
                title: "The Zephyr".into(),
                artist: "Édith Piaf".into(),
                album: "Chansons".into(),
                duration_ms: 210_000,
                ..Default::default()
            },
            Track {
                id: "trk-a".into(),
                title: "Alpha Signal".into(),
                artist: "Björk".into(),
                album: "Naïve".into(),
                duration_ms: 150_000,
                ..Default::default()
            },
            Track {
                id: "trk-m".into(),
                title: "Midnight Run".into(),
                artist: "Aurelie".into(),
                album: "The Glow".into(),
                duration_ms: 180_000,
                ..Default::default()
            },
        ];
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.playlists.insert(
            "p.mix".into(),
            Load::Ready(lyra_core::Playlist {
                id: "p.mix".into(),
                title: "Night Drive".into(),
                curator: "You".into(),
                is_library: true,
                can_edit: true,
                tracks,
                ..Default::default()
            }),
        );
        app.go(Page::Playlist("p.mix".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        // Initial Manual order: reorder enabled, grips present, tracks in playlist order
        assert!(rt.find("playlist-tools").is_some());
        assert!(rt.find("playlist-filter").is_some());
        assert!(rt.find("playlist-sort-btn").is_some());
        assert!(rt.state.can_reorder("p.mix"));
        assert!(rt.find("grip-p.mix-0").is_some());
        assert!(rt.find("trk-z-0").is_some());
        assert!(rt.find("trk-a-1").is_some());
        assert!(rt.find("trk-m-2").is_some());

        // Sort by Title via dropdown: Alpha Signal -> Midnight Run -> The Zephyr
        rt.click("playlist-sort-btn");
        rt.frame(0.05);
        assert!(rt.find("playlist-sort-menu").is_some());
        rt.click("playlist-sort-title");
        rt.frame(0.05);
        assert_eq!(rt.state.library_sort.playlist_tracks, PlaylistSort::Title);
        assert!(!rt.state.playlist_sort_open);
        assert!(!rt.state.can_reorder("p.mix"));
        assert!(rt.find("grip-p.mix-0").is_none());
        assert!(rt.find("trk-a-0").is_some());
        assert!(rt.find("trk-m-1").is_some());
        assert!(rt.find("trk-z-2").is_some());

        // Clicking row 1 (Midnight Run) in the sorted view plays Midnight Run
        rt.click("trk-m-1");
        rt.frame(0.05);
        assert_eq!(rt.state.now.as_ref().map(|t| t.id.as_str()), Some("trk-m"));

        // Filter to "naive" (matches Alpha Signal via diacritic-folded album):
        rt.update(|s, _| s.playlist_filter = TextEdit::new("naive"));
        rt.frame(0.05);
        assert!(rt.find("playlist-filter-count").is_some());
        assert!(rt.find("playlist-filter-clear").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Showing 1 of 3"))
        );
        assert!(rt.find("trk-a-0").is_some());
        assert!(rt.find("trk-m-1").is_none());
        assert!(!rt.state.can_reorder("p.mix"));

        // Clicking the filtered row plays Alpha Signal
        rt.click("trk-a-0");
        rt.frame(0.05);
        assert_eq!(rt.state.now.as_ref().map(|t| t.id.as_str()), Some("trk-a"));

        // Inline clear button restores all tracks
        rt.click("playlist-filter-clear");
        rt.frame(0.05);
        assert!(rt.state.playlist_filter.text.is_empty());
        assert!(rt.find("playlist-filter-count").is_none());
        assert!(rt.find("trk-m-1").is_some());

        // Non-matching filter shows empty state with Clear filter button
        rt.update(|s, _| s.playlist_filter = TextEdit::new("zzznomatch"));
        rt.frame(0.05);
        assert!(rt.find("playlist-filter-empty").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("No songs match your filter"))
        );
        rt.click("playlist-filter-empty-clear");
        rt.frame(0.05);
        assert!(rt.state.playlist_filter.text.is_empty());
        assert!(rt.find("playlist-filter-empty").is_none());
        assert!(rt.find("trk-a-0").is_some());

        // Hero Play starts with the first song shown, not the playlist's own first one.
        rt.click("hero-play");
        rt.frame(0.05);
        assert_eq!(rt.state.now.as_ref().map(|t| t.id.as_str()), Some("trk-a"));

        // Return sort to Manual asc -> reorder re-enabled
        rt.click("playlist-sort-btn");
        rt.frame(0.05);
        rt.click("playlist-sort-manual");
        rt.frame(0.05);
        assert!(rt.state.can_reorder("p.mix"));
        assert!(rt.find("grip-p.mix-0").is_some());
    }

    #[test]
    fn album_hero_explicit_badge_sits_tightly_beside_title_and_wraps_on_narrow_widths() {
        use rune::{Env, Runtime};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.go(Page::Album("album-0".into()));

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
        let title = rect_of("hero-title");
        let badge = rect_of("hero-explicit");
        let gap = badge[0] - (title[0] + title[2]);
        assert!(
            (6.0..=10.0).contains(&gap),
            "explicit badge should sit ~8pt beside album title, got gap={gap:.1} (title={title:?}, badge={badge:?})"
        );

        // Long explicit title at narrow 560x520 stays within the viewport without pushing badge off-screen.
        let mut narrow = Lyra::new(crate::backend::Backend::mock(), Default::default());
        narrow.sync = true;
        narrow.boot();
        if let Some(Load::Ready(alb)) = narrow.albums.get_mut("album-0") {
            alb.title = "Midnight Arcade Extended Collector's Edition (Remastered Vol. IV)".into();
            alb.explicit = true;
        }
        narrow.go(Page::Album("album-0".into()));
        let mut nrt = Runtime::new(narrow, crate::ui::view, (560.0, 520.0), Env::default());
        nrt.frame(0.0);
        let n_badge = nrt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("hero-explicit"))
            .expect("narrow explicit badge")
            .rect;
        assert!(
            n_badge[0] + n_badge[2] <= 560.0,
            "narrow hero explicit badge must not overflow viewport: {n_badge:?}"
        );
    }

    #[test]
    fn playlist_tracklist_head_aligns_album_and_time_with_rows() {
        use rune::{Env, Runtime};

        let tracks = vec![
            Track {
                id: "al-1".into(),
                title: "Signal".into(),
                artist: "Neon Tides".into(),
                album: "Midnight Arcade".into(),
                duration_ms: 185_000,
                ..Default::default()
            },
            Track {
                id: "al-2".into(),
                title: "Halo".into(),
                artist: "Neon Tides".into(),
                album: "Midnight Arcade".into(),
                duration_ms: 210_000,
                ..Default::default()
            },
        ];
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.playlists.insert(
            "p.align".into(),
            Load::Ready(lyra_core::Playlist {
                id: "p.align".into(),
                title: "Align Check".into(),
                curator: "You".into(),
                is_library: true,
                can_edit: true,
                tracks,
                ..Default::default()
            }),
        );
        app.go(Page::Playlist("p.align".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);

        // Reorderable (Manual) mode: Album header aligns with row album text.
        let elements = rt.elements();
        let hdr_album = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("tl-head-album"))
            .expect("album header")
            .rect;
        let row_album = elements
            .iter()
            .find(|e| e.text.as_deref() == Some("Midnight Arcade"))
            .expect("row album text")
            .rect;
        assert!(
            (hdr_album[0] - row_album[0]).abs() < 1.0,
            "reorderable Album header x ({:.1}) must match row album x ({:.1})",
            hdr_album[0],
            row_album[0]
        );

        // Switch to Title sort (non-reorderable): settle GLIDE motion and verify Album header
        // still aligns with row album text.
        rt.click("playlist-sort-btn");
        rt.frame(0.05);
        rt.click("playlist-sort-title");
        for _ in 0..30 {
            rt.frame(0.05);
        }
        let elements = rt.elements();
        let hdr_album = elements
            .iter()
            .find(|e| e.key.as_deref() == Some("tl-head-album"))
            .expect("album header sorted")
            .rect;
        let row_album = elements
            .iter()
            .find(|e| e.text.as_deref() == Some("Midnight Arcade"))
            .expect("row album text sorted")
            .rect;
        assert!(
            (hdr_album[0] - row_album[0]).abs() < 1.0,
            "sorted Album header x ({:.1}) must match row album x ({:.1})",
            hdr_album[0],
            row_album[0]
        );
    }

    #[test]
    fn recent_searches_clear_pill_sits_beside_heading_and_clears_history() {
        use rune::{Env, Runtime};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.recent_searches = vec!["Neon Tides".into(), "Ambient".into()];
        app.go(Page::Search);

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        let elems = rt.elements();
        let heading = elems
            .iter()
            .find(|e| e.text.as_deref() == Some("Recent searches"))
            .expect("Recent searches heading")
            .rect;
        let clear = elems
            .iter()
            .find(|e| e.key.as_deref() == Some("recent-searches-clear"))
            .expect("recent-searches-clear")
            .rect;
        let gap = clear[0] - (heading[0] + heading[2]);
        assert!(
            (4.0..=32.0).contains(&gap),
            "Clear pill should sit snugly beside heading, got gap {gap:.1} (heading={heading:?}, clear={clear:?})"
        );

        rt.click("recent-searches-clear");
        rt.frame(0.1);
        assert!(rt.state.recent_searches.is_empty());
        assert!(rt.find("recent-searches-clear").is_none());
    }

    #[test]
    fn albums_with_several_discs_say_where_each_begins() {
        let on = |disc| Track {
            disc_number: disc,
            ..Default::default()
        };
        assert!(disc_starts(&[on(Some(1)), on(Some(1)), on(None)]).is_empty());
        let two = [on(Some(1)), on(None), on(Some(2)), on(Some(2))];
        assert_eq!(disc_starts(&two), [Some(1), None, Some(2), None]);
    }

    #[test]
    fn a_cover_has_a_menu_for_an_album_that_was_never_opened() {
        use rune::{Env, Runtime};
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 1200.0), Env::default());
        rt.frame(0.0);
        rt.click("more-card-shelf-new-album-9");
        rt.frame(0.1);
        let menu = rt.state.menu.as_ref().expect("an open menu");
        assert_eq!(menu.target, MenuTarget::Album("album-9".into()));
        assert!(rt.find("menu-next").is_some());
    }

    #[test]
    fn search_companion_cards_mark_explicit_albums() {
        use rune::{Env, Runtime, TextEdit};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.page = Page::Search;
        app.query = TextEdit::new("nights");
        app.results_for = "nights".into();
        let album = |id: &str, explicit| {
            Item::Album(Album {
                id: id.into(),
                title: "Nights".into(),
                artist: "The Satellites".into(),
                explicit,
                ..Album::default()
            })
        };
        app.results = Load::Ready(lyra_core::SearchResults {
            top: vec![
                Item::Track(Track {
                    id: "song".into(),
                    title: "Nights".into(),
                    ..Track::default()
                }),
                album("clean", false),
                album("explicit", true),
            ],
            ..Default::default()
        });
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        let elements = rt.elements();
        let card = |key: &str| {
            elements
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
        };
        let badges = |key: &str| {
            let [x, y, w, h] = card(key).rect;
            elements
                .iter()
                .filter(|e| e.label.as_deref() == Some(tr!("label.explicit")))
                .filter(|e| {
                    let [bx, by, bw, bh] = e.rect;
                    bx >= x && by >= y && bx + bw <= x + w && by + bh <= y + h
                })
                .count()
        };
        assert_eq!(badges("top-more-0"), 0);
        assert_eq!(badges("top-more-1"), 1);
        assert_eq!(
            card("top-more-0").accessible_name.as_deref(),
            Some("Nights")
        );
        assert_eq!(
            card("top-more-1").accessible_name.as_deref(),
            Some(format!("Nights · {}", tr!("label.explicit")).as_str())
        );
    }

    fn nav_runtime(size: (f32, f32), reduce_motion: bool) -> rune::Runtime<Lyra> {
        use rune::{Env, Runtime};
        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.reduce_motion = reduce_motion;
        app.boot();
        let mut rt = Runtime::new(app, crate::ui::view, size, Env::default());
        for _ in 0..45 {
            rt.frame(0.02);
        }
        rt
    }

    fn settle_nav(rt: &mut rune::Runtime<Lyra>) {
        for _ in 0..60 {
            rt.frame(0.02);
        }
    }

    fn page_info(rt: &rune::Runtime<Lyra>, key: &str, exiting: bool) -> Option<rune::ElementInfo> {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && e.exiting == exiting)
    }

    fn card_art_rect(rt: &rune::Runtime<Lyra>, card_key: &str) -> [f32; 4] {
        let path = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("art") && e.path.contains(card_key) && !e.exiting)
            .unwrap_or_else(|| panic!("missing live artwork for {card_key}"))
            .path;
        rt.presented(&path)
            .unwrap_or_else(|| panic!("missing presented rect for {path}"))
            .0
    }

    #[test]
    fn page_transitions_are_direction_aware_and_restrained() {
        let mut rt = nav_runtime((1440.0, 900.0), false);

        // Forward drill-in: entering page glides in from the right, exiting page leaves to the left.
        rt.update(|s, tx| {
            s.go_from(
                Page::Album("album-0".into()),
                kit::matched_id("shelf-recent", "album-0"),
            );
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering = page_info(&rt, "page-album-album-0", false).expect("album entering");
        let exiting = page_info(&rt, "page-home", true).expect("home exiting");
        assert!(
            entering.rect[0] > 4.0 && entering.rect[0] <= PAGE_ENTER_X + 0.5,
            "Forward enter should come from right within restrained travel: {:?}",
            entering.rect
        );
        assert!(entering.rect[1].abs() < 0.5, "{:?}", entering.rect);
        assert!(
            exiting.rect[0] < -1.0 && exiting.rect[0] >= -PAGE_EXIT_X - 0.5,
            "Forward exit should leave to left within restrained travel: {:?}",
            exiting.rect
        );
        assert!(exiting.rect[1].abs() < 0.5, "{:?}", exiting.rect);
        settle_nav(&mut rt);
        assert!(page_info(&rt, "page-home", true).is_none());
        let settled = page_info(&rt, "page-album-album-0", false).expect("album settled");
        assert!(settled.rect[0].abs() < 0.5 && settled.opacity > 0.99);

        // Backward history step: entering page glides in from the left, exiting page leaves right.
        rt.update(|s, tx| {
            s.go_back();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering = page_info(&rt, "page-home", false).expect("home entering");
        let exiting = page_info(&rt, "page-album-album-0", true).expect("album exiting");
        assert!(
            entering.rect[0] < -4.0 && entering.rect[0] >= -PAGE_ENTER_X - 0.5,
            "Backward enter should come from left: {:?}",
            entering.rect
        );
        assert!(entering.rect[1].abs() < 0.5, "{:?}", entering.rect);
        assert!(
            exiting.rect[0] > 1.0 && exiting.rect[0] <= PAGE_EXIT_X + 0.5,
            "Backward exit should leave to right: {:?}",
            exiting.rect
        );
        assert!(exiting.rect[1].abs() < 0.5, "{:?}", exiting.rect);
        settle_nav(&mut rt);

        // Forward history step mirrors Forward drill-in.
        rt.update(|s, tx| {
            s.go_forward();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering = page_info(&rt, "page-album-album-0", false).expect("album re-entering");
        let exiting = page_info(&rt, "page-home", true).expect("home exiting forward");
        assert!(entering.rect[0] > 4.0, "{:?}", entering.rect);
        assert!(exiting.rect[0] < -1.0, "{:?}", exiting.rect);
        settle_nav(&mut rt);

        // Top-level peer switch stays Neutral (subtle vertical settle, no horizontal drift).
        rt.update(|s, tx| {
            s.go(Page::Browse);
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering = page_info(&rt, "page-browse", false).expect("browse entering");
        let exiting = page_info(&rt, "page-album-album-0", true).expect("album exiting neutral");
        assert!(
            entering.rect[0].abs() < 0.5
                && entering.rect[1] > 1.0
                && entering.rect[1] <= PAGE_NEUTRAL_Y + 0.5,
            "Peer switch should settle vertically without horizontal slide: {:?}",
            entering.rect
        );
        assert!(
            exiting.rect[0].abs() < 0.5 && exiting.rect[1].abs() < 0.5,
            "Peer switch exit should fade cleanly in place: {:?}",
            exiting.rect
        );
    }

    #[test]
    fn nested_back_and_forward_preserve_source_aware_artwork_and_skip_stale_ordinary_flights() {
        let mut rt = nav_runtime((1600.0, 1500.0), false);

        // Album 5 appears in both shelf-recent (top) and shelf-new (lower). Opening from shelf-new
        // must fly from, return to, and re-launch forward from shelf-new (never shelf-recent).
        let recent_rect = card_art_rect(&rt, "card-shelf-recent-album-5");
        let new_rect = card_art_rect(&rt, "card-shelf-new-album-5");
        assert!(
            new_rect[1] - recent_rect[1] > 300.0,
            "expected distinct vertical shelves: recent={recent_rect:?}, new={new_rect:?}"
        );

        rt.click("card-shelf-new-album-5");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-5".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-new:album-5")
        );
        let takeoff = rt.presented("hero-art").expect("hero taking off").0;
        assert!(
            (takeoff[1] - new_rect[1]).abs() < (takeoff[1] - recent_rect[1]).abs()
                && takeoff[1] > 400.0,
            "forward takeoff must originate from shelf-new {new_rect:?}, got {takeoff:?}"
        );
        settle_nav(&mut rt);
        let hero_rest = rt.presented("hero-art").expect("hero settled").0;
        assert!(hero_rest[1] < 200.0, "{hero_rest:?}");

        // Back flies into shelf-new while shelf-recent stays stationary.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.04);
        assert_eq!(rt.state.page, Page::Home);
        let returning_new = card_art_rect(&rt, "card-shelf-new-album-5");
        let staying_recent = card_art_rect(&rt, "card-shelf-recent-album-5");
        assert!(
            returning_new[1] < new_rect[1] - 40.0,
            "Back must fly artwork back down into shelf-new {new_rect:?}, got {returning_new:?}"
        );
        assert!(
            (staying_recent[1] - recent_rect[1]).abs() < 20.0,
            "unclicked shelf-recent card must not hijack return flight: {staying_recent:?} vs {recent_rect:?}"
        );
        settle_nav(&mut rt);

        // Forward restores shelf-new origin and flies from shelf-new again.
        rt.click("forward");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-5".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-new:album-5")
        );
        let fwd_takeoff = rt.presented("hero-art").expect("forward hero takeoff").0;
        assert!(
            fwd_takeoff[1] > 400.0,
            "Forward must take off from shelf-new {new_rect:?}, got {fwd_takeoff:?}"
        );
        settle_nav(&mut rt);

        // Nested chain: Home -> featured (album-0) -> related album-1 -> ordinary go(Artist 0).
        rt.click("back");
        settle_nav(&mut rt);
        let featured_rect = card_art_rect(&rt, "featured");

        rt.click("featured");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-recent:album-0")
        );
        let hero0_rest = rt.presented("hero-art").expect("album-0 hero").0;
        let rel_key = "card-related-albums-album-0-album-1";
        let rel_rect = card_art_rect(&rt, rel_key);
        assert!(
            rel_rect[1] > hero0_rest[1] + 400.0,
            "related shelf card should sit well below hero: hero={hero0_rest:?}, rel={rel_rect:?}"
        );

        rt.click(rel_key);
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-1".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:related-albums-album-0:album-1")
        );
        let rel_takeoff = rt.presented("hero-art").expect("album-1 takeoff").0;
        assert!(
            rel_takeoff[1] > hero0_rest[1] + 200.0,
            "nested album-1 should take off from related card {rel_rect:?}, got {rel_takeoff:?}"
        );
        settle_nav(&mut rt);

        // Ordinary detail-to-detail navigation must NOT reuse Album 1's hero_match.
        rt.update(|s, tx| {
            s.go(Page::Artist("artist-0".into()));
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.02);
        assert_eq!(rt.state.hero_match, None);
        let artist_banner = rt.presented("artist-hero-art").expect("artist hero").0;
        assert!(
            artist_banner[2] > 1000.0,
            "ordinary go() to Artist must not morph from square Album cover: {artist_banner:?}"
        );
        settle_nav(&mut rt);

        // Back #1: Artist 0 -> Album 1 restores Album 1's related-shelf origin.
        rt.click("back");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-1".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:related-albums-album-0:album-1")
        );

        // Back #2: Album 1 -> Album 0 flies back down to Album 0's related shelf card and restores
        // Album 0's Home origin.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.04);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-recent:album-0")
        );
        let rel_returning = card_art_rect(&rt, rel_key);
        assert!(
            rel_returning[1] < rel_rect[1] - 40.0,
            "Back #2 must return artwork into Album 0's related card {rel_rect:?}, got {rel_returning:?}"
        );
        settle_nav(&mut rt);

        // Back #3: Album 0 -> Home still flies back into Home's featured card.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.04);
        assert_eq!(rt.state.page, Page::Home);
        let feat_returning = card_art_rect(&rt, "featured");
        assert!(
            feat_returning[2] > featured_rect[2] + 20.0,
            "Back #3 must shrink hero back into featured card {featured_rect:?}, got {feat_returning:?}"
        );
        settle_nav(&mut rt);

        // Forward #1 & #2 reverse the full nested chain with source-aware flights.
        rt.click("forward");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        let fwd0 = rt.presented("hero-art").expect("forward album-0 takeoff").0;
        assert!(
            fwd0[2] < 245.0,
            "Forward #1 must grow from featured card width into 260pt hero, got {fwd0:?}"
        );
        settle_nav(&mut rt);

        rt.click("forward");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-1".into()));
        let fwd1 = rt.presented("hero-art").expect("forward album-1 takeoff").0;
        assert!(
            fwd1[1] > hero0_rest[1] + 200.0,
            "Forward #2 must take off from Album 0's related card {rel_rect:?}, got {fwd1:?}"
        );
    }

    #[test]
    fn async_detail_load_keeps_matched_origin_across_loading_ready_back_and_forward() {
        let mut rt = nav_runtime((1600.0, 1100.0), false);
        let card_rect = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(card_rect[1] > 500.0, "{card_rect:?}");

        // Keep album-9 in Load::Loading while navigating from shelf-new.
        rt.state.albums.remove("album-9");
        rt.state.sync = false;
        rt.click("card-shelf-new-album-9");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        assert!(matches!(
            rt.state.albums.get("album-9"),
            Some(Load::Loading)
        ));
        let sk_takeoff = rt.presented("sk-art").expect("loading hero skeleton").0;
        assert!(
            sk_takeoff[1] > 400.0,
            "loading skeleton should take off from clicked card {card_rect:?}, got {sk_takeoff:?}"
        );
        settle_nav(&mut rt);

        // Async load lands while on Album 9: hero-art retains the exact origin for Back.
        rt.update(|s, tx| {
            s.albums
                .insert("album-9".into(), Load::Ready(lyra_core::mock::album(9)));
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.02);
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-new:album-9")
        );
        let hero_rect = rt.presented("hero-art").expect("loaded hero-art").0;
        assert!(hero_rect[1] < 200.0, "{hero_rect:?}");
        settle_nav(&mut rt);

        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.04);
        let ret_rect = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            ret_rect[1] < card_rect[1] - 40.0,
            "Back after async load must fly into clicked card {card_rect:?}, got {ret_rect:?}"
        );
        settle_nav(&mut rt);

        // Forward while uncached (Loading) -> Back before load finishes -> load finishes on Home
        // -> Forward again still takes off from the clicked card into the loaded hero.
        rt.state.albums.remove("album-9");
        rt.click("forward");
        rt.frame(0.02);
        assert!(matches!(
            rt.state.albums.get("album-9"),
            Some(Load::Loading)
        ));
        assert!(rt.presented("sk-art").expect("loading sk-art").0[1] > 400.0);

        rt.click("back");
        settle_nav(&mut rt);
        rt.update(|s, _| {
            s.albums
                .insert("album-9".into(), Load::Ready(lyra_core::mock::album(9)));
        });
        rt.frame(0.0);

        rt.click("forward");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-new:album-9")
        );
        let ready_takeoff = rt.presented("hero-art").expect("ready forward hero-art").0;
        assert!(
            ready_takeoff[1] > 400.0,
            "Forward after background load must still fly from shelf-new {card_rect:?}, got {ready_takeoff:?}"
        );
    }

    #[test]
    fn reduce_motion_suppresses_directional_page_travel_and_artwork_flight() {
        for dir in [
            PageTransition::Neutral,
            PageTransition::Forward,
            PageTransition::Backward,
        ] {
            assert_eq!(
                page_transitions(dir, true),
                (Transition::opacity(), Transition::opacity())
            );
        }

        let mut rt = nav_runtime((1600.0, 1100.0), true);
        let card_rect = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(card_rect[1] > 500.0, "{card_rect:?}");

        // Forward under Reduce Motion: zero page offset travel and zero artwork flight.
        rt.update(|s, tx| {
            s.go_from(
                Page::Album("album-9".into()),
                kit::matched_id("shelf-new", "album-9"),
            );
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let entering = page_info(&rt, "page-album-album-9", false).expect("album entering");
        assert!(
            entering.rect[0].abs() < 0.01 && entering.rect[1].abs() < 0.01,
            "Reduce Motion must not translate entering page: {:?}",
            entering.rect
        );
        if let Some(exiting) = page_info(&rt, "page-home", true) {
            assert!(
                exiting.rect[0].abs() < 0.01 && exiting.rect[1].abs() < 0.01,
                "Reduce Motion must not translate exiting page: {:?}",
                exiting.rect
            );
        }
        let hero_rect = rt.presented("hero-art").expect("hero-art at rest").0;
        assert!(
            hero_rect[1] < 200.0,
            "Reduce Motion must skip artwork flight from lower shelf: {hero_rect:?}"
        );
        settle_nav(&mut rt);

        // Back under Reduce Motion: zero page travel and card lands immediately at its slot.
        rt.update(|s, tx| {
            s.go_back();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        let home = page_info(&rt, "page-home", false).expect("home entering");
        assert!(home.rect[0].abs() < 0.01 && home.rect[1].abs() < 0.01);
        if let Some(exiting) = page_info(&rt, "page-album-album-9", true) {
            assert!(exiting.rect[0].abs() < 0.01 && exiting.rect[1].abs() < 0.01);
        }
        let card_now = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            (card_now[1] - card_rect[1]).abs() < 1.0,
            "Reduce Motion Back must not fly card from hero: {card_now:?} vs {card_rect:?}"
        );
        settle_nav(&mut rt);

        // Forward still retains origin metadata without flying while Reduce Motion stays enabled.
        rt.update(|s, tx| {
            s.go_forward();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.04);
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-new:album-9")
        );
        let re_entering = page_info(&rt, "page-album-album-9", false).expect("album re-entering");
        assert!(re_entering.rect[0].abs() < 0.01 && re_entering.rect[1].abs() < 0.01);
    }

    #[test]
    fn rapid_mid_transition_interruptions_settle_cleanly_without_stuck_pages() {
        let mut rt = nav_runtime((1600.0, 1100.0), false);

        // Rapid reversals and deeper pushes mid-transition (before 100ms page exits finish).
        rt.update(|s, tx| {
            s.go_from(
                Page::Album("album-0".into()),
                kit::matched_id("shelf-recent", "album-0"),
            );
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.03);

        rt.update(|s, tx| {
            s.go_back();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.03);

        rt.update(|s, tx| {
            s.go_forward();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.03);

        rt.update(|s, tx| {
            s.go_from(
                Page::Album("album-1".into()),
                kit::matched_id("related-albums-album-0", "album-1"),
            );
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.03);

        rt.update(|s, tx| {
            s.go_back();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.02);

        rt.update(|s, tx| {
            s.go_back();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.02);

        rt.update(|s, tx| {
            s.go_forward();
            tx.animated();
        });
        rt.frame(0.0);
        rt.frame(0.02);

        for _ in 0..80 {
            rt.frame(0.02);
        }

        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        assert_eq!(
            rt.state.hero_match.as_deref(),
            Some("art:shelf-recent:album-0")
        );
        assert_eq!(rt.state.back, vec![Page::Home]);
        assert_eq!(rt.state.fwd, vec![Page::Album("album-1".into())]);

        let pages: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("page-") && k != "page-stage")
            })
            .collect();
        assert_eq!(
            pages.len(),
            1,
            "all interrupted exiting pages must unmount after settle: {:?}",
            pages
                .iter()
                .map(|e| (&e.key, e.exiting))
                .collect::<Vec<_>>()
        );
        assert_eq!(pages[0].key.as_deref(), Some("page-album-album-0"));
        assert!(!pages[0].exiting);
        assert!(pages[0].rect[0].abs() < 0.5 && pages[0].rect[1].abs() < 0.5);
        assert!(pages[0].opacity > 0.99);
        let hero_rect = rt.presented("hero-art").expect("settled hero-art").0;
        assert!(hero_rect[1] < 200.0 && (hero_rect[2] - 260.0).abs() < 1.0);
    }

    fn scroll_wheel(rt: &mut rune::Runtime<Lyra>, at: (f32, f32), dy: f32, steps: usize) {
        for _ in 0..steps {
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(at.0, at.1).precise(true));
            rt.frame(1.0 / 60.0);
        }
        for _ in 0..20 {
            rt.frame(0.02);
        }
    }

    fn tall_mock_album(n: usize, track_count: usize) -> lyra_core::Album {
        let mut alb = lyra_core::mock::album(n);
        let base_tracks = alb.tracks.clone();
        alb.tracks = (0..track_count)
            .map(|i| {
                let mut tr = base_tracks[i % base_tracks.len()].clone();
                tr.id = format!("{}-t-{i}", alb.id);
                tr.title = format!("Track {}", i + 1);
                tr.track_number = Some((i + 1) as u32);
                tr
            })
            .collect();
        alb
    }

    #[test]
    fn back_and_forward_restore_scroll_on_ordinary_pages_and_fly_cover_home() {
        let mut rt = nav_runtime((1280.0, 640.0), false);
        rt.update(|s, _| {
            s.albums
                .insert("album-9".into(), Load::Ready(tall_mock_album(9, 40)));
        });
        settle_nav(&mut rt);

        // Scroll Home down so shelf-new's album-9 card sits inside the lower viewport.
        scroll_wheel(&mut rt, (760.0, 320.0), -60.0, 6);
        let saved_home_y = rt.scroll_offset_f64("scroll").expect("home scroll").1;
        assert!(
            saved_home_y > 200.0,
            "expected scrolled Home, got {saved_home_y}"
        );
        let card_before = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            card_before[1] > 180.0 && card_before[1] + card_before[3] < 640.0,
            "card should be visible in scrolled Home viewport: {card_before:?}"
        );

        // Open Album 9 from the scrolled Home card: new navigation starts at y = 0.
        rt.click("card-shelf-new-album-9");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        assert!(
            rt.scroll_offset_f64("scroll")
                .is_some_and(|p| p.1.abs() < 1.0),
            "fresh navigation must start at top"
        );
        // Scroll Album 9 slightly (hero still visible) so Forward also tests scroll restore.
        scroll_wheel(&mut rt, (760.0, 320.0), -30.0, 3);
        let saved_album_y = rt.scroll_offset_f64("scroll").expect("album scroll").1;
        assert!(
            saved_album_y > 40.0 && saved_album_y < 180.0,
            "expected modest album scroll keeping hero visible, got {saved_album_y}"
        );

        // Back must restore Home's scroll offset AND fly the cover back down to the clicked card.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Home);
        let restored_home_y = rt.scroll_offset_f64("scroll").expect("restored home").1;
        assert!(
            (restored_home_y - saved_home_y).abs() < 2.0,
            "Back must restore Home scroll {saved_home_y}, got {restored_home_y}"
        );
        let returning = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            returning[1] < card_before[1] - 30.0,
            "Back must fly artwork from hero down into scrolled card {card_before:?}, got {returning:?}"
        );
        settle_nav(&mut rt);
        let landed = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            (landed[1] - card_before[1]).abs() < 2.0,
            "card must settle at scrolled slot {card_before:?}, got {landed:?}"
        );
        assert!(!rt.frame(0.02), "Home must settle idle after Back restore");

        // Forward must restore Album 9's scroll offset.
        rt.click("forward");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        let restored_album_y = rt.scroll_offset_f64("scroll").expect("restored album").1;
        assert!(
            (restored_album_y - saved_album_y).abs() < 2.0,
            "Forward must restore Album scroll {saved_album_y}, got {restored_album_y}"
        );

        // Fresh sidebar navigation to Home starts at top (0.0), not the prior Back offset.
        rt.click("nav-home");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Home);
        assert!(
            rt.scroll_offset_f64("scroll")
                .is_some_and(|p| p.1.abs() < 1.0),
            "fresh navigation to Home must start at top, got {:?}",
            rt.scroll_offset_f64("scroll")
        );
    }

    #[test]
    fn back_to_scrolled_virtualized_library_restores_scroll_and_flies_cover_home() {
        let mut rt = nav_runtime((1280.0, 720.0), false);
        let many: Vec<lyra_core::Album> = (0..300)
            .map(|i| {
                let mut a = lyra_core::mock::album(i % 12);
                a.id = format!("lib-alb-{i:03}");
                a.title = format!("Library Album {i:03}");
                a
            })
            .collect();
        rt.update(|s, _| {
            for a in &many {
                s.albums.insert(a.id.clone(), Load::Ready(a.clone()));
            }
            s.lib_albums = Load::Ready(many);
            s.go(Page::Library(crate::app::LibTab::Albums));
        });
        settle_nav(&mut rt);

        // Scroll deeply down into the virtualised grid (far beyond initial rows 0..4).
        scroll_wheel(&mut rt, (760.0, 360.0), -180.0, 22);
        let saved_y = rt.scroll_offset_f64("scroll").expect("lib-albums scroll").1;
        assert!(
            saved_y > 2500.0,
            "expected deep virtualised scroll, got {saved_y}"
        );

        // Pick a live card comfortably inside the lower half of the viewport so takeoff/landing
        // geometry is distinct from the top-left Album hero.
        let picked = rt
            .elements()
            .into_iter()
            .find(|e| {
                !e.exiting
                    && e.key
                        .as_deref()
                        .is_some_and(|k| k.starts_with("card-lib-albums-lib-alb-"))
                    && e.rect[1] >= 210.0
                    && e.rect[1] <= 480.0
            })
            .expect("visible deep library album card");
        let card_key = picked.key.clone().expect("card key");
        let card_before = card_art_rect(&rt, &card_key);
        let album_id = card_key
            .strip_prefix("card-lib-albums-")
            .and_then(|s| s.rsplit_once('-'))
            .expect("lib-alb id")
            .0
            .to_string();

        rt.click(&card_key);
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album(album_id.clone()));
        // Confirm the old library page has fully exited and pruned before pressing Back.
        assert!(page_info(&rt, "page-lib-albums", true).is_none());
        let hero_rest = rt.presented("hero-art").expect("album hero").0;
        assert!(
            hero_rest[1] + 150.0 < card_before[1],
            "hero {hero_rest:?} should sit well above deep card {card_before:?}"
        );

        // Back: virtualised scroll must jump immediately AND fly hero-art into the deep card.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Library(crate::app::LibTab::Albums));
        let restored_y = rt
            .scroll_offset_f64("scroll")
            .expect("restored lib scroll")
            .1;
        assert!(
            (restored_y - saved_y).abs() < 2.0,
            "Back must restore virtualised scroll {saved_y}, got {restored_y}"
        );
        let returning = card_art_rect(&rt, &card_key);
        assert!(
            returning[1] < card_before[1] - 35.0,
            "Back must fly cover from hero {hero_rest:?} down into deep virtualised card {card_before:?}, got {returning:?}"
        );
        assert!(rt.duplicate_keys().is_empty());

        settle_nav(&mut rt);
        let live_pages: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("page-") && k != "page-stage")
            })
            .collect();
        assert_eq!(live_pages.len(), 1, "departing album must unmount cleanly");
        let landed = card_art_rect(&rt, &card_key);
        assert!(
            (landed[1] - card_before[1]).abs() < 2.0,
            "virtualised card must land at {card_before:?}, got {landed:?}"
        );
        assert!(!rt.frame(0.02), "virtualised Back must settle idle");
    }

    #[test]
    fn async_page_restores_scroll_when_ready_and_never_fights_user_scroll() {
        // Part A: async page restores scroll once Load::Ready arrives and content is tall enough.
        let mut rt = nav_runtime((1280.0, 640.0), false);
        let tall = tall_mock_album(0, 60);
        rt.update(|s, _| {
            s.albums.insert("album-0".into(), Load::Ready(tall.clone()));
            s.go(Page::Album("album-0".into()));
        });
        settle_nav(&mut rt);

        scroll_wheel(&mut rt, (760.0, 320.0), -100.0, 8);
        let saved_y = rt.scroll_offset_f64("scroll").expect("album scroll").1;
        assert!(
            saved_y > 500.0,
            "expected scrolled tall album, got {saved_y}"
        );

        rt.update(|s, _| s.go(Page::Home));
        settle_nav(&mut rt);

        // Simulate album-0 needing an async reload on Back.
        rt.update(|s, _| {
            s.sync = false;
            s.albums.insert("album-0".into(), Load::Loading);
        });
        rt.click("back");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-0".into()));
        assert!(
            rt.scroll_offset_f64("scroll")
                .is_some_and(|p| p.1.abs() < 1.0),
            "loading skeleton has no overflow yet"
        );
        assert!(
            rt.state.active_pending_scroll().is_some(),
            "pending restore must remain armed while loading"
        );

        // Deliver async Load::Ready: scroll must restore automatically once content is tall enough.
        rt.update(|s, _| {
            s.albums.insert("album-0".into(), Load::Ready(tall.clone()));
        });
        settle_nav(&mut rt);
        let restored_y = rt.scroll_offset_f64("scroll").expect("async restored").1;
        assert!(
            (restored_y - saved_y).abs() < 2.0,
            "async load must restore saved scroll {saved_y}, got {restored_y}"
        );
        assert!(rt.state.active_pending_scroll().is_none());

        // Part B: if the user starts scrolling before async content arrives, do not fight them.
        rt.update(|s, _| s.go(Page::Home));
        settle_nav(&mut rt);
        rt.update(|s, _| {
            s.albums.insert("album-0".into(), Load::Loading);
        });
        rt.click("back");
        settle_nav(&mut rt);
        assert!(rt.state.active_pending_scroll().is_some());

        // User sends a vertical wheel scroll before Load::Ready lands.
        rt.wheel_event(
            rune::WheelEvent::new(0.0, -40.0)
                .at(760.0, 320.0)
                .precise(true),
        );
        rt.frame(0.02);

        rt.update(|s, _| {
            s.albums.insert("album-0".into(), Load::Ready(tall));
        });
        settle_nav(&mut rt);
        let after_user_scroll = rt.scroll_offset_f64("scroll").expect("after user").1;
        assert!(
            after_user_scroll < 100.0,
            "pending async restore must not yank scroll back to {saved_y} after user scrolled, got {after_user_scroll}"
        );
        assert!(rt.state.active_pending_scroll().is_none());
    }

    #[test]
    fn scrolled_past_detail_hero_suppresses_offscreen_cover_flight_on_back() {
        let mut rt = nav_runtime((1600.0, 1100.0), false);
        rt.update(|s, _| {
            s.albums
                .insert("album-9".into(), Load::Ready(tall_mock_album(9, 60)));
        });
        settle_nav(&mut rt);
        let card_rect = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(card_rect[1] > 500.0, "{card_rect:?}");

        rt.click("card-shelf-new-album-9");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));

        // Scroll Album 9 well past its hero artwork so hero-art is completely off screen.
        scroll_wheel(&mut rt, (800.0, 400.0), -120.0, 8);
        let album_y = rt.scroll_offset_f64("scroll").expect("album scroll").1;
        assert!(album_y > 420.0, "expected scroll past hero, got {album_y}");

        // Back must NOT fling Home's card in from off-screen top (no 260pt hero morph and
        // card stays at or slightly below its resting y from the 10pt card entrance rise).
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Home);
        let returning = card_art_rect(&rt, "card-shelf-new-album-9");
        assert!(
            returning[1] >= card_rect[1] - 1.0
                && returning[1] <= card_rect[1] + 12.0
                && (returning[2] - card_rect[2]).abs() < 1.0,
            "scrolled-past detail hero must not fling card from off screen: expected ~{card_rect:?}, got {returning:?}"
        );
        settle_nav(&mut rt);

        // Forward back into the scrolled-down detail page must also avoid flying the card off
        // the top of the screen while restoring the saved scroll position.
        rt.click("forward");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        let restored_album_y = rt
            .scroll_offset_f64("scroll")
            .expect("forward album scroll")
            .1;
        assert!(
            (restored_album_y - album_y).abs() < 2.0,
            "Forward must restore album scroll {album_y}, got {restored_album_y}"
        );
        let fwd_hero = rt.presented("hero-art").expect("forward hero-art").0;
        assert!(
            fwd_hero[1] + fwd_hero[3] <= 0.5,
            "Forward into scrolled-past detail page must not launch hero-art across viewport: {fwd_hero:?}"
        );
        settle_nav(&mut rt);

        // Return to Home and click that same card again: fresh Forward starts at top and flies!
        rt.click("back");
        settle_nav(&mut rt);
        rt.click("card-shelf-new-album-9");
        rt.frame(0.02);
        assert_eq!(rt.state.page, Page::Album("album-9".into()));
        let takeoff = rt.presented("hero-art").expect("re-opened hero-art").0;
        assert!(
            takeoff[1] > 400.0,
            "Forward flight must still work after suppressed Back: {takeoff:?}"
        );
    }

    #[test]
    fn scrolling_at_120hz_triggers_zero_view_rebuilds() {
        // Check both an ordinary page (Home) and a large virtualised list (Library > Albums).
        let mut rt = nav_runtime((1280.0, 640.0), false);
        rt.check_live_only(false);
        let many: Vec<lyra_core::Album> = (0..500)
            .map(|i| {
                let mut a = lyra_core::mock::album(i % 12);
                a.id = format!("hz-alb-{i:03}");
                a.title = format!("Scroll Album {i:03}");
                a
            })
            .collect();
        rt.update(|s, _| {
            s.lib_albums = Load::Ready(many);
        });

        for target in [Page::Home, Page::Library(crate::app::LibTab::Albums)] {
            rt.update(|s, _| s.go(target.clone()));
            settle_nav(&mut rt);
            // Retry once if a parallel `i18n` test flipped Rune's global text language mid-remount.
            let mut clean_burst = false;
            let mut last_rebuilds = 0;
            for _attempt in 0..3 {
                let y0 = rt.scroll_offset_f64("scroll").expect("scroll").1;
                let rebuilds0 = rt.stats.rebuilds;
                let dy = if y0 > 200.0 { 18.0 } else { -18.0 };
                for _ in 0..60 {
                    rt.wheel_event(
                        rune::WheelEvent::new(0.0, dy)
                            .at(760.0, 320.0)
                            .precise(true),
                    );
                    rt.frame(1.0 / 120.0);
                }
                let y1 = rt.scroll_offset_f64("scroll").expect("scroll").1;
                assert!(
                    (y1 - y0).abs() > 200.0,
                    "{target:?}: expected real scroll movement, got {y0} -> {y1}"
                );
                last_rebuilds = rt.stats.rebuilds - rebuilds0;
                if last_rebuilds == 0 {
                    clean_burst = true;
                    break;
                }
            }
            assert!(
                clean_burst,
                "{target:?}: 120 Hz scrolling must not rebuild the view (got {last_rebuilds} rebuilds)"
            );
        }
    }

    #[test]
    fn narrow_library_artists_returns_to_artist_detail_pane_on_back_using_same_history_entry() {
        let mut rt = nav_runtime((640.0, 720.0), false);
        rt.update(|s, _| s.go(Page::Library(crate::app::LibTab::Artists)));
        settle_nav(&mut rt);

        let first_artist_id = rt
            .state
            .lib_artists
            .ready()
            .and_then(|list| list.first())
            .expect("mock library artists")
            .id
            .clone();
        rt.update(|s, _| s.open_library_artist(&first_artist_id));
        settle_nav(&mut rt);
        assert!(rt.state.lib_artist_detail_open);
        assert!(rt.find("lib-artist-back").is_some());
        assert!(rt.find("artist-list").is_none());

        let back_len_before = rt.state.back.len();
        rt.update(|s, _| s.go(Page::Artist("artist-0".into())));
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Artist("artist-0".into()));
        assert_eq!(
            rt.state.back.len(),
            back_len_before + 1,
            "detail pane must reuse the same Library > Artists history entry"
        );
        assert!(!rt.state.lib_artist_detail_open);

        rt.click("back");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Library(crate::app::LibTab::Artists));
        assert_eq!(rt.state.back.len(), back_len_before);
        assert!(
            rt.state.lib_artist_detail_open,
            "Back on narrow Library > Artists must return to the artist detail pane"
        );
        assert!(rt.find("lib-artist-back").is_some());
        assert!(rt.find("artist-list").is_none());
    }

    #[test]
    fn regression_history_restores_an_expanded_shelf_and_its_scroll() {
        let mut rt = nav_runtime((1000.0, 640.0), false);
        let expand = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("expand") && e.path.contains("shelf-recent"))
            .expect("See All")
            .path;
        rt.click(&expand);
        settle_nav(&mut rt);
        scroll_wheel(&mut rt, (700.0, 310.0), -122.0, 4);
        let saved_y = rt.scroll_offset_f64("scroll").unwrap().1;
        assert!(saved_y > 300.0, "{saved_y}");

        rt.update(|s, _| s.go(Page::Settings));
        settle_nav(&mut rt);
        rt.click("back");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Home);
        assert_eq!(rt.state.expanded_shelf.as_deref(), Some("shelf-recent"));
        assert!(rt.find("expanded-grid").is_some());
        let restored_y = rt.scroll_offset_f64("scroll").unwrap().1;
        assert!(
            (restored_y - saved_y).abs() < 2.0,
            "{restored_y} vs {saved_y}"
        );

        rt.click("forward");
        settle_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Settings);
        assert!(rt.state.expanded_shelf.is_none());
    }

    #[test]
    fn shelf_see_all_and_show_less_glide_first_row_cards_and_respect_reduce_motion() {
        let mut rt = nav_runtime((1280.0, 800.0), false);
        let expand_path = |rt: &rune::Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .find(|e| {
                    !e.exiting
                        && e.key.as_deref() == Some("expand")
                        && e.path.contains("shelf-recent")
                })
                .expect("shelf-recent expand button")
                .path
        };

        let strip_rect = card_art_rect(&rt, "card-shelf-recent-album-3");
        assert!(
            (strip_rect[2] - 176.0).abs() < 1.5,
            "expected 176pt strip card, got {strip_rect:?}"
        );

        // Expand ("See All"): visible first-row cards glide from strip into row 1 without
        // matching off-screen row-2 cards from the clipped horizontal strip.
        let btn = expand_path(&rt);
        rt.click(&btn);
        assert_eq!(rt.state.expanded_shelf.as_deref(), Some("shelf-recent"));
        let expand_handovers = rt.matched_handovers();
        assert!(
            expand_handovers
                .iter()
                .any(|h| h.to.contains("card-shelf-recent-album-3")),
            "See All must hand over visible first-row card artwork, got {expand_handovers:?}"
        );
        assert!(
            !expand_handovers.iter().any(|h| h.to.contains("album-8")),
            "See All must not fly off-screen row-2 cards across row 1, got {expand_handovers:?}"
        );
        rt.frame(0.06);
        let expand_mid = card_art_rect(&rt, "card-shelf-recent-album-3");
        settle_nav(&mut rt);
        let grid_rect = card_art_rect(&rt, "card-shelf-recent-album-3");
        assert!(
            grid_rect[2] > strip_rect[2] + 4.0,
            "expanded grid card {grid_rect:?} should be wider than strip card {strip_rect:?}"
        );
        assert!(
            expand_mid[2] > strip_rect[2] + 0.5 && expand_mid[2] < grid_rect[2] - 0.5,
            "See All mid-motion width should glide from {} to {}, got {expand_mid:?}",
            strip_rect[2],
            grid_rect[2]
        );
        assert!(
            expand_mid[0] > strip_rect[0] + 0.5 && expand_mid[0] < grid_rect[0] - 0.5,
            "See All mid-motion x should glide from {} to {}, got {expand_mid:?}",
            strip_rect[0],
            grid_rect[0]
        );
        assert!(
            !rt.frame(0.02),
            "expanded shelf must settle completely idle"
        );

        // Collapse ("Show Less"): first-row cards glide smoothly back into the strip.
        let btn = expand_path(&rt);
        rt.click(&btn);
        assert_eq!(rt.state.expanded_shelf, None);
        let collapse_handovers = rt.matched_handovers();
        assert!(
            collapse_handovers
                .iter()
                .any(|h| h.to.contains("card-shelf-recent-album-3")),
            "Show Less must hand over first-row card back to strip, got {collapse_handovers:?}"
        );
        rt.frame(0.06);
        let collapse_mid = card_art_rect(&rt, "card-shelf-recent-album-3");
        assert!(
            collapse_mid[2] > strip_rect[2] + 0.5 && collapse_mid[2] < grid_rect[2] - 0.5,
            "Show Less mid-motion width should glide back from {} to {}, got {collapse_mid:?}",
            grid_rect[2],
            strip_rect[2]
        );
        settle_nav(&mut rt);
        let back_rect = card_art_rect(&rt, "card-shelf-recent-album-3");
        assert!(
            (back_rect[0] - strip_rect[0]).abs() < 1.0
                && (back_rect[2] - strip_rect[2]).abs() < 1.0,
            "Show Less must land back at strip slot {strip_rect:?}, got {back_rect:?}"
        );
        assert!(
            !rt.frame(0.02),
            "collapsed shelf must settle completely idle"
        );

        // Reduce Motion: instant snap with no mid-flight travel.
        let mut reduced = nav_runtime((1280.0, 800.0), true);
        let btn = expand_path(&reduced);
        reduced.click(&btn);
        reduced.frame(0.02);
        let reduced_rect = card_art_rect(&reduced, "card-shelf-recent-album-3");
        assert!(
            (reduced_rect[2] - grid_rect[2]).abs() < 1.0
                && (reduced_rect[0] - grid_rect[0]).abs() < 1.0,
            "Reduce Motion must land immediately at {grid_rect:?}, got {reduced_rect:?}"
        );
    }

    #[test]
    fn search_filter_offscreen_covers_land_with_the_new_cards() {
        for (tab, result_scope) in [
            ("search-filter-albums", "res-albums"),
            ("search-filter-artists", "res-artists"),
            ("search-filter-playlists", "res-playlists"),
            ("search-filter-stations", "res-stations"),
        ] {
            let mut rt = nav_runtime((1280.0, 800.0), false);
            rt.update(|s, _| {
                s.go(Page::Search);
                s.query = rune::TextEdit::new("Ne");
                s.on_query_changed();
            });
            settle_nav(&mut rt);
            let prefix = format!("card-{result_scope}-");
            let card_key = rt
                .elements()
                .into_iter()
                .filter_map(|e| e.key)
                .find(|key| key.starts_with(&prefix))
                .expect("card in Top Results");
            let start = card_art_rect(&rt, &card_key);
            assert!(start[1] >= 800.0, "{tab}: origin was visible at {start:?}");

            rt.click(tab);
            rt.frame(0.05);
            let entering = card_art_rect(&rt, &card_key);
            assert!(
                rt.presented("top-results")
                    .is_none_or(|(_, opacity)| opacity < 0.01),
                "old songs still painted over {tab}"
            );
            settle_nav(&mut rt);
            let rest = card_art_rect(&rt, &card_key);
            assert!(
                rest[1] < 400.0,
                "{tab}: target is not in the visible grid {rest:?}"
            );
            assert!(
                (entering[1] - rest[1]).abs() < 2.0,
                "{tab}: cover travelled from off-screen {start:?} through {entering:?} to {rest:?}"
            );
            rt.click("search-filter-all");
            rt.frame(0.08);
            let returning = card_art_rect(&rt, &card_key);
            assert!(
                returning[1] >= 800.0,
                "{tab}: flew below the bar: {returning:?}"
            );
        }
    }

    #[test]
    fn search_filter_covers_stay_opaque_while_they_fly() {
        let mut rt = nav_runtime((1280.0, 1280.0), false);
        rt.update(|s, _| {
            s.go(Page::Search);
            s.query = rune::TextEdit::new("a");
            s.results_for = "a".into();
            s.search_now(false);
        });
        settle_nav(&mut rt);
        let id = rt.state.results.ready().expect("results").albums[0]
            .id
            .clone();
        let card = format!("card-res-albums-{id}");
        let cover = |rt: &rune::Runtime<Lyra>| {
            let path = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("art") && e.path.contains(&card) && !e.exiting)
                .expect("live cover")
                .path;
            rt.presented(&path).expect("presented cover")
        };
        for tab in ["search-filter-albums", "search-filter-all"] {
            let from = cover(&rt).0;
            rt.click(tab);
            let mut flown = Vec::new();
            for delta in [0.0, 0.02, 0.03, 0.05, 0.05] {
                rt.frame(delta);
                flown.push(cover(&rt));
                let [x, y, w, h] = cover(&rt).0;
                let hit = rt.element_at(x + w * 0.5, y + h * 0.5);
                assert!(
                    hit.is_some_and(|e| e.path.contains(&card)),
                    "{tab}: cover clipped or covered at y {y}"
                );
                if tab == "search-filter-albums" {
                    assert!(
                        rt.presented("top-results")
                            .is_none_or(|(_, opacity)| opacity < 0.01),
                        "old songs still painted"
                    );
                }
            }
            settle_nav(&mut rt);
            let to = cover(&rt).0;
            assert!((from[1] - to[1]).abs() > 80.0, "{from:?} -> {to:?}");
            assert!((flown[0].0[1] - from[1]).abs() < 40.0, "{tab}: {flown:?}");
            assert!(
                (flown[3].0[1] - from[1]).abs() > 5.0 && (flown[3].0[1] - to[1]).abs() > 5.0,
                "{tab}: not in motion: {flown:?}"
            );
            assert!(
                flown.iter().all(|(_, opacity)| *opacity > 0.99),
                "{tab}: cover faded in flight: {flown:?}"
            );
        }
    }

    #[test]
    fn search_filter_pills_slide_highlight_and_glide_shared_result_cards() {
        let setup = |reduce_motion: bool| {
            let mut rt = nav_runtime((1280.0, 1280.0), reduce_motion);
            rt.update(|s, _| {
                s.go(Page::Search);
                s.query = rune::TextEdit::new("a");
                s.results_for = "a".into();
                s.search_now(false);
            });
            settle_nav(&mut rt);
            rt
        };

        let mut rt = setup(false);
        assert_eq!(rt.state.search_filter, SearchFilter::All);
        let first_album_id = rt
            .state
            .results
            .ready()
            .expect("search results")
            .albums
            .first()
            .expect("search album")
            .id
            .clone();
        let card_key = format!("card-res-albums-{first_album_id}");

        let pill_rect = |rt: &rune::Runtime<Lyra>, tab_key: &str| {
            let path = rt
                .elements()
                .into_iter()
                .find(|e| {
                    !e.exiting && e.key.as_deref() == Some("pill") && e.path.contains(tab_key)
                })
                .unwrap_or_else(|| panic!("missing sliding pill inside {tab_key}"))
                .path;
            rt.presented(&path).expect("presented filter pill").0
        };

        let all_tab = rt.presented("search-filter-all").expect("all tab").0;
        let albums_tab = rt.presented("search-filter-albums").expect("albums tab").0;
        assert!(albums_tab[0] > all_tab[0] + 40.0);
        let pill_at_all = pill_rect(&rt, "search-filter-all");
        assert!((pill_at_all[0] - all_tab[0]).abs() < 1.0);
        let album_in_all = card_art_rect(&rt, &card_key);

        // Switch Top Results -> Albums: highlight pill slides right AND shared album card glides up.
        rt.click("search-filter-albums");
        assert_eq!(rt.state.search_filter, SearchFilter::Albums);
        let handovers = rt.matched_handovers();
        assert!(
            handovers
                .iter()
                .any(|h| h.to.contains("search-filter-albums") && h.to.ends_with("/pill")),
            "filter switch must slide search-filter-pill, got {handovers:?}"
        );
        assert!(
            handovers.iter().any(|h| h.to.contains(&card_key)),
            "filter switch must glide shared album card {card_key}, got {handovers:?}"
        );
        assert!(rt.duplicate_keys().is_empty());

        rt.frame(0.05);
        let pill_mid = pill_rect(&rt, "search-filter-albums");
        let card_mid = card_art_rect(&rt, &card_key);
        settle_nav(&mut rt);
        let pill_at_albums = pill_rect(&rt, "search-filter-albums");
        let album_in_grid = card_art_rect(&rt, &card_key);

        assert!(
            pill_mid[0] > all_tab[0] + 2.0 && pill_mid[0] < albums_tab[0] - 2.0,
            "filter pill must glide from {} to {}, got {pill_mid:?}",
            all_tab[0],
            albums_tab[0]
        );
        assert!(
            (pill_at_albums[0] - albums_tab[0]).abs() < 1.0,
            "filter pill must land on Albums tab {albums_tab:?}, got {pill_at_albums:?}"
        );
        assert!(
            album_in_all[1] > album_in_grid[1] + 80.0,
            "album shelf {album_in_all:?} should start below Albums grid {album_in_grid:?}"
        );
        assert!(
            card_mid[1] > album_in_grid[1] + 5.0 && card_mid[1] < album_in_all[1] - 5.0,
            "shared album card must glide from {} to {}, got {card_mid:?}",
            album_in_all[1],
            album_in_grid[1]
        );
        assert!(!rt.frame(0.02), "Albums filter view must settle idle");

        // Switch back Albums -> Top Results: pill slides left and album glides back down.
        rt.click("search-filter-all");
        assert_eq!(rt.state.search_filter, SearchFilter::All);
        rt.frame(0.05);
        let pill_back_mid = pill_rect(&rt, "search-filter-all");
        let card_back_mid = card_art_rect(&rt, &card_key);
        assert!(
            pill_back_mid[0] > all_tab[0] + 2.0 && pill_back_mid[0] < albums_tab[0] - 2.0,
            "return filter pill must glide left from {} to {}, got {pill_back_mid:?}",
            albums_tab[0],
            all_tab[0]
        );
        assert!(
            card_back_mid[1] > album_in_grid[1] + 5.0 && card_back_mid[1] < album_in_all[1] - 5.0,
            "shared album card must glide back from {} to {}, got {card_back_mid:?}",
            album_in_grid[1],
            album_in_all[1]
        );
        settle_nav(&mut rt);
        assert!(!rt.frame(0.02), "Top Results return must settle idle");

        // Reduce Motion: pill and card snap immediately without mid-motion travel.
        let mut reduced = setup(true);
        reduced.click("search-filter-albums");
        reduced.frame(0.02);
        let reduced_pill = pill_rect(&reduced, "search-filter-albums");
        let reduced_card = card_art_rect(&reduced, &card_key);
        assert!(
            (reduced_pill[0] - albums_tab[0]).abs() < 1.0,
            "Reduce Motion filter pill must land at {albums_tab:?}, got {reduced_pill:?}"
        );
        assert!(
            (reduced_card[1] - album_in_grid[1]).abs() < 1.0,
            "Reduce Motion result card must land at {album_in_grid:?}, got {reduced_card:?}"
        );
    }

    #[test]
    fn playlist_track_drag_lifts_shifts_neighbors_settles_on_drop_and_respects_reduce_motion() {
        let setup = |reduce_motion: bool| {
            let mut rt = nav_runtime((1280.0, 860.0), reduce_motion);
            let tracks: Vec<Track> = (0..8)
                .map(|i| Track {
                    id: format!("pt-{i}"),
                    title: format!("Playlist Song {i}"),
                    artist: "Neon Tides".into(),
                    album: "Midnight Arcade".into(),
                    duration_ms: 180_000,
                    ..Track::default()
                })
                .collect();
            let made = rt
                .state
                .be
                .catalog
                .create_library_playlist("Drag Mix", None, &tracks)
                .unwrap();
            let id = made.id.clone();
            let pl = lyra_core::Playlist {
                id: id.clone(),
                title: "Drag Mix".into(),
                is_library: true,
                can_edit: true,
                tracks,
                ..Default::default()
            };
            rt.update(|s, _| {
                s.playlists.insert(id.clone(), Load::Ready(pl));
                s.go(Page::Playlist(id.clone()));
            });
            settle_nav(&mut rt);
            (rt, id)
        };

        let (mut rt, pid) = setup(false);
        let row0_start = rt.presented("pt-0-0").expect("row 0").0;
        let row1_start = rt.presented("pt-1-1").expect("row 1").0;
        let row2_start = rt.presented("pt-2-2").expect("row 2").0;
        let row3_start = rt.presented("pt-3-3").expect("row 3").0;
        let grip = rt.presented(&format!("grip-{pid}-0")).expect("grip 0").0;
        let gx = grip[0] + grip[2] * 0.5;
        let gy = grip[1] + grip[3] * 0.5;

        // Pointer down + tiny move below slop: nothing lifts yet.
        rt.pointer_down(gx, gy);
        rt.frame(0.016);
        rt.pointer_move(gx, gy + 2.0);
        rt.frame(0.016);
        assert!(rt.find("row-drag-proxy").is_none());

        // Drag down 82pt (target index 2 = +96pt, leaving 14pt settle gap).
        rt.pointer_move(gx, gy + 82.0);
        rt.frame(0.016);
        let proxy = rt.presented("row-drag-proxy").expect("lifted drag proxy").0;
        assert!(
            ((proxy[1] - row0_start[1]) - 82.0).abs() < 0.5,
            "dragged row must follow pointer exactly: start={row0_start:?}, proxy={proxy:?}"
        );
        // Neighbor rows animate smoothly out of the way (mid-motion check).
        rt.frame(0.04);
        let row1_mid = rt.presented("pt-1-1").expect("row 1 mid").0;
        assert!(
            row1_mid[1] < row1_start[1] - 2.0 && row1_mid[1] > row1_start[1] - PLAYLIST_ROW_H + 2.0,
            "displaced neighbor must glide smoothly from {} to {}, got {row1_mid:?}",
            row1_start[1],
            row1_start[1] - PLAYLIST_ROW_H
        );
        settle_nav(&mut rt);
        let row1_shifted = rt.presented("pt-1-1").expect("row 1 shifted").0;
        let row2_shifted = rt.presented("pt-2-2").expect("row 2 shifted").0;
        let row3_still = rt.presented("pt-3-3").expect("row 3 still").0;
        assert!((row1_shifted[1] - (row1_start[1] - PLAYLIST_ROW_H)).abs() < 0.5);
        assert!((row2_shifted[1] - (row2_start[1] - PLAYLIST_ROW_H)).abs() < 0.5);
        assert!((row3_still[1] - row3_start[1]).abs() < 0.5);

        // Drop: row 0 moves to index 2 and settles smoothly from release y (+82) into slot 2 (+96).
        rt.pointer_up(gx, gy + 82.0);
        rt.frame(0.0);
        assert!(rt.state.row_drag.is_none());
        let ids: Vec<&str> = rt
            .state
            .playlists
            .get(&pid)
            .and_then(Load::ready)
            .expect("playlist")
            .tracks
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(&ids[..4], &["pt-1", "pt-2", "pt-0", "pt-3"]);
        let handovers = rt.matched_handovers();
        assert!(
            handovers.iter().any(|h| h.to.contains("pt-0-2")),
            "drop must hand over dragged proxy into landed pt-0-2, got {handovers:?}"
        );
        rt.frame(0.04);
        let dropped_mid = rt.presented("pt-0-2").expect("dropped row mid").0;
        assert!(
            dropped_mid[1] > row0_start[1] + 82.5 && dropped_mid[1] < row2_start[1] - 0.5,
            "dropped row must settle smoothly from {} to {}, got {dropped_mid:?}",
            row0_start[1] + 82.0,
            row2_start[1]
        );
        settle_nav(&mut rt);
        let dropped_landed = rt.presented("pt-0-2").expect("dropped row landed").0;
        assert!((dropped_landed[1] - row2_start[1]).abs() < 0.5);
        assert!(!rt.frame(0.02), "playlist must settle idle after drop");

        // Escape cancels drag without reordering and returns row + neighbors smoothly.
        let grip0 = rt
            .presented(&format!("grip-{pid}-0"))
            .expect("new grip 0")
            .0;
        let gx0 = grip0[0] + grip0[2] * 0.5;
        let gy0 = grip0[1] + grip0[3] * 0.5;
        let first_before = rt.presented("pt-1-0").expect("first row").0;
        rt.pointer_down(gx0, gy0);
        rt.frame(0.016);
        rt.pointer_move(gx0, gy0 + 76.0);
        rt.frame(0.016);
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.row_drag.is_none());
        rt.frame(0.04);
        let cancel_mid = rt.presented("pt-1-0").expect("cancelled row mid").0;
        assert!(
            cancel_mid[1] > first_before[1] + 2.0 && cancel_mid[1] < first_before[1] + 75.0,
            "cancelled row must spring smoothly back to {}, got {cancel_mid:?}",
            first_before[1]
        );
        settle_nav(&mut rt);
        let first_after = rt.presented("pt-1-0").expect("first row restored").0;
        assert!((first_after[1] - first_before[1]).abs() < 0.5);
        assert!(!rt.frame(0.02), "playlist must settle idle after cancel");

        // Reduce Motion: dragged row still tracks 1:1, neighbors snap, and drop lands immediately.
        let (mut reduced, rid) = setup(true);
        let r0 = reduced.presented("pt-0-0").expect("r0").0;
        let r1 = reduced.presented("pt-1-1").expect("r1").0;
        let r2 = reduced.presented("pt-2-2").expect("r2").0;
        let rg = reduced.presented(&format!("grip-{rid}-0")).expect("rg").0;
        let (rx, ry) = (rg[0] + rg[2] * 0.5, rg[1] + rg[3] * 0.5);
        reduced.pointer_down(rx, ry);
        reduced.frame(0.016);
        reduced.pointer_move(rx, ry + 82.0);
        reduced.frame(0.016);
        let rproxy = reduced.presented("row-drag-proxy").expect("rproxy").0;
        assert!(((rproxy[1] - r0[1]) - 82.0).abs() < 0.5);
        let r1_now = reduced.presented("pt-1-1").expect("r1 now").0;
        assert!((r1_now[1] - (r1[1] - PLAYLIST_ROW_H)).abs() < 0.5);
        reduced.pointer_up(rx, ry + 82.0);
        reduced.frame(0.016);
        let r_landed = reduced.presented("pt-0-2").expect("r landed").0;
        assert!(
            (r_landed[1] - r2[1]).abs() < 0.5,
            "Reduce Motion drop must land immediately at {r2:?}, got {r_landed:?}"
        );
    }

    #[test]
    fn long_playlist_track_drag_only_mounts_visible_rows_and_auto_scrolls_at_edges() {
        let mut rt = nav_runtime((1280.0, 640.0), false);
        let tracks: Vec<Track> = (0..200)
            .map(|i| Track {
                id: format!("long-{i:03}"),
                title: format!("Long Track {i:03}"),
                artist: "Neon Tides".into(),
                album: "Extended Mix".into(),
                duration_ms: 180_000,
                ..Track::default()
            })
            .collect();
        let made = rt
            .state
            .be
            .catalog
            .create_library_playlist("Long Playlist", None, &tracks)
            .unwrap();
        let pid = made.id.clone();
        let pl = lyra_core::Playlist {
            id: pid.clone(),
            title: "Long Playlist".into(),
            is_library: true,
            can_edit: true,
            tracks,
            ..Default::default()
        };
        rt.update(|s, _| {
            s.playlists.insert(pid.clone(), Load::Ready(pl));
            s.go(Page::Playlist(pid.clone()));
        });
        settle_nav(&mut rt);

        // Only visible + overscan rows mount, never all 200.
        let mounted_rows = |rt: &rune::Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .filter(|e| !e.exiting && e.key.as_deref().is_some_and(|k| k.starts_with("long-")))
                .count()
        };
        assert!(
            mounted_rows(&rt) < 60,
            "virtualized playlist mounted {} rows",
            mounted_rows(&rt)
        );
        assert!(rt.find("long-150-150").is_none());

        // Drag track 0 down into the bottom edge zone to trigger edge auto-scroll.
        let grip = rt.presented(&format!("grip-{pid}-0")).expect("grip 0").0;
        let gx = grip[0] + grip[2] * 0.5;
        let gy = grip[1] + grip[3] * 0.5;
        let edge_y = 626.0;
        rt.pointer_down(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(gx, edge_y);
        for _ in 0..45 {
            rt.frame(1.0 / 60.0);
        }

        let scrolled_y = rt.scroll_offset_f64("scroll").expect("scroll").1;
        assert!(
            scrolled_y > 180.0,
            "holding dragged track at bottom edge must auto-scroll playlist, got scroll_y={scrolled_y}"
        );
        assert!(
            mounted_rows(&rt) < 60,
            "auto-scrolling drag must keep only visible+overscan rows mounted, got {}",
            mounted_rows(&rt)
        );
        let drag_to = rt.state.row_drag.as_ref().expect("active row drag").to;
        assert!(
            drag_to >= 8,
            "auto-scroll must advance target index as content scrolls underneath, got to={drag_to}"
        );
        let proxy = rt
            .presented("row-drag-proxy")
            .expect("proxy during auto-scroll")
            .0;
        assert!(
            (proxy[1] + proxy[3] * 0.5 - edge_y).abs() < 28.0,
            "dragged proxy must stay near pointer at edge_y={edge_y}, got {proxy:?}"
        );

        // Drop commits track 0 at the scrolled-to index and stops auto-scrolling.
        rt.pointer_up(gx, edge_y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.row_drag.is_none());
        let stopped_y = rt.scroll_offset_f64("scroll").expect("scroll after up").1;
        for _ in 0..10 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            (rt.scroll_offset_f64("scroll").expect("scroll still").1 - stopped_y).abs() < 0.5,
            "auto-scroll must stop cleanly on release"
        );
        let pos = rt
            .state
            .playlists
            .get(&pid)
            .and_then(Load::ready)
            .expect("playlist")
            .tracks
            .iter()
            .position(|t| t.id == "long-000")
            .expect("moved track");
        assert_eq!(pos, drag_to, "track 0 must commit at scrolled target index");
    }

    #[test]
    fn playlist_track_drag_gates_edge_scroll_then_holds_at_both_edges_and_cancels_cleanly() {
        let mut rt = nav_runtime((1280.0, 640.0), false);
        let tracks: Vec<Track> = (0..200)
            .map(|i| Track {
                id: format!("edge-{i:03}"),
                title: format!("Edge Track {i:03}"),
                artist: "Neon Tides".into(),
                album: "Extended Mix".into(),
                duration_ms: 180_000,
                ..Track::default()
            })
            .collect();
        let pl = lyra_core::Playlist {
            id: "p.edge".into(),
            title: "Edge Playlist".into(),
            is_library: true,
            can_edit: true,
            tracks,
            ..Default::default()
        };
        rt.update(|s, _| {
            s.playlists.insert("p.edge".into(), Load::Ready(pl));
            s.go(Page::Playlist("p.edge".into()));
        });
        settle_nav(&mut rt);

        let scroll_y = |rt: &rune::Runtime<Lyra>| {
            rt.scroll_offset_f64("scroll")
                .expect("playlist scroll viewport")
                .1
        };
        let visible_grip = |rt: &rune::Runtime<Lyra>, min_y: f32, max_y: f32| {
            rt.elements()
                .into_iter()
                .filter(|e| {
                    !e.exiting
                        && e.key
                            .as_deref()
                            .is_some_and(|k| k.starts_with("grip-p.edge-"))
                })
                .filter_map(|e| {
                    let key = e.key?;
                    let rect = rt.presented(&key)?.0;
                    let cy = rect[1] + rect[3] * 0.5;
                    (cy >= min_y && cy <= max_y).then_some((key, rect))
                })
                .next()
        };

        // Put a row's grip inside the bottom edge zone but clear of the floating play bar so it
        // can receive the press. A press with drift below the reorder slop must not scroll.
        rt.update(|_, tx| tx.scroll_to_instant_f64("scroll", 0.0, 700.0));
        rt.frame(0.016);
        rt.frame(0.016);
        let (grip_key, grip_rect) = visible_grip(&rt, 100.0, 540.0).expect("visible grip");
        let current = scroll_y(&rt);
        let target_y = 540.0;
        let grip_cy = grip_rect[1] + grip_rect[3] * 0.5;
        rt.update(|_, tx| {
            // Content moves up as the scroll offset grows, so subtract the delta needed to
            // move this grip down into the bottom edge zone.
            tx.scroll_to_instant_f64(
                "scroll",
                0.0,
                (current - f64::from(target_y - grip_cy)).max(0.0),
            );
        });
        for _ in 0..4 {
            rt.frame(0.016);
        }
        let grip = rt.presented(&grip_key).expect("aligned grip").0;
        let gx = grip[0] + grip[2] * 0.5;
        let gy = grip[1] + grip[3] * 0.5;
        assert!(
            (gy - target_y).abs() < 2.0,
            "grip must align in edge zone: {gy}"
        );

        let before = scroll_y(&rt);
        rt.pointer_down(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(gx, gy + 2.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.state.row_drag.as_ref().is_some_and(|d| !d.armed),
            "small drift below slop must keep the drag unarmed"
        );
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            (scroll_y(&rt) - before).abs() < 0.5,
            "unarmed grip press near an edge must not auto-scroll"
        );
        rt.pointer_up(gx, gy + 2.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.row_drag.is_none());

        // Continued hold in the bottom edge zone scrolls down and advances the target.
        let grip = rt.presented(&grip_key).expect("grip before bottom hold").0;
        let gx = grip[0] + grip[2] * 0.5;
        let gy = grip[1] + grip[3] * 0.5;
        let before = scroll_y(&rt);
        rt.pointer_down(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(gx, 620.0);
        for _ in 0..45 {
            rt.frame(1.0 / 60.0);
        }
        let bottom_y = scroll_y(&rt);
        assert!(
            bottom_y > before + 30.0,
            "holding armed drag at bottom edge must scroll down: before={before}, now={bottom_y}"
        );
        assert!(
            rt.state.row_drag.as_ref().is_some_and(|d| d.to > d.from),
            "bottom edge hold must advance the drop target"
        );

        // Escape cancels the drag and stops auto-scrolling without reordering.
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.row_drag.is_none());
        assert!(
            !rt.state.track_order.contains_key("p.edge"),
            "cancelled drag must not reorder"
        );
        let cancelled_y = scroll_y(&rt);
        for _ in 0..15 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            (scroll_y(&rt) - cancelled_y).abs() < 0.5,
            "cancelled drag must stop edge auto-scroll"
        );

        // Continued hold in the top edge zone scrolls back up.
        let (top_key, _) = visible_grip(&rt, 80.0, 540.0).expect("visible grip for top hold");
        let grip = rt.presented(&top_key).expect("top-hold grip").0;
        let gx = grip[0] + grip[2] * 0.5;
        let gy = grip[1] + grip[3] * 0.5;
        let before = scroll_y(&rt);
        rt.pointer_down(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_move(gx, 8.0);
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let top_y = scroll_y(&rt);
        assert!(
            top_y < before - 30.0,
            "holding armed drag at top edge must scroll up: before={before}, now={top_y}"
        );
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.0);
        assert!(rt.state.row_drag.is_none());

        // Touch drags the same grip handle and edge-scrolls; OS touch cancellation delivers a
        // cancelled drag end, clears the drag state, and stops scrolling without reordering.
        rt.update(|_, tx| tx.scroll_to_instant_f64("scroll", 0.0, 700.0));
        for _ in 0..4 {
            rt.frame(0.016);
        }
        let (touch_key, touch_rect) = visible_grip(&rt, 100.0, 540.0).expect("touch grip");
        let touch_current = scroll_y(&rt);
        let touch_target_y = 540.0;
        let touch_cy = touch_rect[1] + touch_rect[3] * 0.5;
        rt.update(|_, tx| {
            tx.scroll_to_instant_f64(
                "scroll",
                0.0,
                (touch_current - f64::from(touch_target_y - touch_cy)).max(0.0),
            );
        });
        for _ in 0..4 {
            rt.frame(0.016);
        }
        let grip = rt.presented(&touch_key).expect("aligned touch grip").0;
        let tx_x = grip[0] + grip[2] * 0.5;
        let tx_y = grip[1] + grip[3] * 0.5;
        let touch_before = scroll_y(&rt);
        rt.touch(1, rune::TouchPhase::Started, tx_x, tx_y, 0.0);
        rt.frame(1.0 / 60.0);
        rt.touch(1, rune::TouchPhase::Moved, tx_x, 620.0, 0.05);
        for _ in 0..35 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            scroll_y(&rt) > touch_before + 20.0,
            "touch hold at bottom edge must auto-scroll: before={touch_before}, now={}",
            scroll_y(&rt)
        );
        assert!(
            rt.state.row_drag.as_ref().is_some_and(|d| d.armed),
            "touch drag must arm the row reorder"
        );
        let touch_cancelled_y = scroll_y(&rt);
        rt.touch(1, rune::TouchPhase::Cancelled, tx_x, 620.0, 0.75);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.row_drag.is_none(), "cancelled touch ends the drag");
        assert!(
            !rt.state.track_order.contains_key("p.edge"),
            "cancelled touch drag must not reorder"
        );
        for _ in 0..12 {
            rt.frame(1.0 / 60.0);
        }
        assert!(
            (scroll_y(&rt) - touch_cancelled_y).abs() < 0.5,
            "cancelled touch drag must stop auto-scrolling"
        );
    }

    #[test]
    fn shelves_and_grids_deduplicate_blank_and_repeated_ids_and_match_only_first_non_blank() {
        use lyra_core::Playlist;
        use rune::{Cx, Env, Runtime};

        let items = vec![
            Item::Album(Album {
                id: String::new(),
                title: "Blank Empty".into(),
                ..Album::default()
            }),
            Item::Album(Album {
                id: "   ".into(),
                title: "Blank Space".into(),
                ..Album::default()
            }),
            Item::Album(Album {
                id: "dup-1".into(),
                title: "First Dup Album".into(),
                ..Album::default()
            }),
            Item::Playlist(Playlist {
                id: "dup-1".into(),
                title: "Second Dup Playlist".into(),
                ..Playlist::default()
            }),
            Item::Album(Album {
                id: "unique-2".into(),
                title: "Unique Album".into(),
                ..Album::default()
            }),
            Item::Album(Album {
                id: "dup-1".into(),
                title: "Third Dup Album".into(),
                ..Album::default()
            }),
        ];

        struct State {
            lyra: Lyra,
            items: Vec<Item>,
        }
        fn render(st: &State, _: &mut Cx<State>) -> El {
            let t = Theme::resolve(true, 1.0, st.lyra.accent);
            col()
                .key("dedup-root")
                .w_full()
                .gap(20.0)
                .child(shelf_iter(
                    &st.lyra,
                    "dup-shelf",
                    "Dup Shelf",
                    st.items.iter().map(ItemRef::from),
                    152.0,
                    1040.0,
                    false,
                    true,
                    0,
                    t,
                ))
                .child(grid_iter(
                    &st.lyra,
                    "dup-grid",
                    st.items.iter().map(ItemRef::from),
                    1040.0,
                    t,
                ))
        }

        let mut lyra = Lyra::new(crate::backend::Backend::mock(), Default::default());
        lyra.sync = true;
        let mut rt = Runtime::new(
            State { lyra, items },
            render,
            (1100.0, 900.0),
            Env::default(),
        );
        for _ in 0..30 {
            rt.frame(0.02);
        }

        assert!(
            rt.duplicate_keys().is_empty(),
            "shelf & grid with blank/repeated IDs must have unique keys, got {:?}",
            rt.duplicate_keys()
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for title in [
            "Blank Empty",
            "Blank Space",
            "First Dup Album",
            "Second Dup Playlist",
            "Unique Album",
            "Third Dup Album",
        ] {
            assert!(
                texts.iter().filter(|t| t.as_str() == title).count() == 2,
                "expected {title:?} once in shelf and once in grid, texts={texts:?}"
            );
        }

        // Expand the shelf: ONLY the first non-blank "dup-1" and "unique-2" must hand over;
        // blank and repeated cards must NOT produce matched flights or duplicate keys.
        rt.update(|st, _| st.lyra.expanded_shelf = Some("dup-shelf".into()));
        rt.frame(0.0);
        assert!(
            rt.duplicate_keys().is_empty(),
            "expanded shelf must keep unique keys, got {:?}",
            rt.duplicate_keys()
        );
        let handovers = rt.matched_handovers();
        let matched_targets: Vec<&str> = handovers.iter().map(|h| h.to.as_str()).collect();
        assert_eq!(
            matched_targets.len(),
            2,
            "only first non-blank dup-1 and unique-2 should hand over, got {matched_targets:?}"
        );
        assert!(
            matched_targets
                .iter()
                .any(|p| p.contains("card-dup-shelf-dup-1/")),
            "first dup-1 should hand over: {matched_targets:?}"
        );
        assert!(
            matched_targets
                .iter()
                .any(|p| p.contains("card-dup-shelf-unique-2/")),
            "unique-2 should hand over: {matched_targets:?}"
        );
        assert!(
            !matched_targets.iter().any(|p| p.contains('#')),
            "repeated/blank cards must never hand over: {matched_targets:?}"
        );
    }

    #[test]
    fn home_shelves_window_long_strips_and_scroll_horizontally_without_view_rebuilds() {
        let mut rt = nav_runtime((1280.0, 720.0), false);
        rt.check_live_only(false);
        let items = |prefix: &str, count: usize| -> Vec<Item> {
            (0..count)
                .map(|i| {
                    let mut album = lyra_core::mock::album(i % 12);
                    album.id = format!("{prefix}-{i:03}");
                    album.title = format!("Album {prefix} {i:03}");
                    Item::Album(album)
                })
                .collect()
        };
        rt.update(|s, _| {
            s.home = Load::Ready(vec![
                lyra_core::Shelf {
                    id: "one".into(),
                    title: "First Long Shelf".into(),
                    items: items("one", 160),
                },
                lyra_core::Shelf {
                    id: "two".into(),
                    title: "Second Long Shelf".into(),
                    items: items("two", 160),
                },
            ]);
        });
        settle_nav(&mut rt);

        let mounted_cards = |rt: &rune::Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .filter(|e| {
                    !e.exiting
                        && e.key.as_deref().is_some_and(|key| {
                            key == "featured"
                                || key.starts_with("card-shelf-one-")
                                || key.starts_with("card-shelf-two-")
                        })
                })
                .count()
        };
        let initial = mounted_cards(&rt);
        assert!(
            initial > 0 && initial < 80,
            "Home must mount only cards near each strip viewport, got {initial} of 320"
        );

        let first = card_art_rect(&rt, "featured");
        let second = card_art_rect(&rt, "card-shelf-one-one-001");
        assert!(
            (second[0] - first[0] - 194.0).abs() < 1.5,
            "windowed cards must keep the 176pt card + 18pt gap slot: first={first:?}, second={second:?}"
        );

        let strip_path = rt
            .elements()
            .into_iter()
            .find(|e| {
                !e.exiting
                    && e.key.as_deref() == Some("strip-scroll")
                    && e.path.contains("shelf-one")
            })
            .expect("first shelf strip")
            .path;
        let strip = rt.presented(&strip_path).expect("strip rect").0;
        let at = (strip[0] + strip[2] * 0.5, strip[1] + 60.0);
        let rebuilds0 = rt.stats.rebuilds;
        let remounts0 = rt.stats.remounts;
        for _ in 0..240 {
            rt.wheel_event(
                rune::WheelEvent::new(-80.0, 0.0)
                    .at(at.0, at.1)
                    .precise(true),
            );
            rt.frame(1.0 / 60.0);
            if rt
                .scroll_offset_f64(&strip_path)
                .is_some_and(|(x, _)| x > 3200.0)
            {
                break;
            }
        }
        for _ in 0..120 {
            if !rt.frame(0.02) {
                break;
            }
        }
        let scrolled = rt.scroll_offset_f64(&strip_path).expect("scrolled strip").0;
        assert!(
            scrolled > 2400.0,
            "expected the shelf to scroll past its first window, got {scrolled}"
        );
        assert_eq!(
            rt.stats.rebuilds, rebuilds0,
            "horizontal shelf scrolling must not rebuild the Home view"
        );
        assert!(
            rt.stats.remounts > remounts0,
            "horizontal shelf scrolling should remount only its window"
        );
        assert!(
            rt.find("card-shelf-one-one-001").is_none(),
            "cards left behind the visible window must unmount"
        );
        let far_key = rt
            .elements()
            .into_iter()
            .find_map(|e| {
                if e.exiting {
                    return None;
                }
                let key = e.key?;
                let rect = rt.presented(&e.path)?.0;
                (key.starts_with("card-shelf-one-one-")
                    && rect[0] >= strip[0]
                    && rect[0] + rect[2] <= strip[0] + strip[2])
                    .then_some(key)
            })
            .expect("a far card must be mounted");
        let expected_id = far_key
            .strip_prefix("card-shelf-one-")
            .expect("card key prefix")
            .to_owned();
        rt.click(&far_key);
        rt.frame(0.05);
        assert_eq!(
            rt.state.page,
            Page::Album(expected_id),
            "clicking a lazily mounted shelf card must open its own album"
        );
    }

    #[test]
    fn home_vertical_scroll_with_long_shelves_stays_bounded_and_rebuild_free() {
        let mut rt = nav_runtime((1280.0, 720.0), false);
        rt.check_live_only(false);
        let shelves: Vec<lyra_core::Shelf> = (0..4usize)
            .map(|shelf| {
                let items = (0..120usize)
                    .map(|i| {
                        let mut album = lyra_core::mock::album((shelf + i) % 12);
                        album.id = format!("shelf-{shelf}-item-{i:03}");
                        album.title = format!("Shelf {shelf} Item {i:03}");
                        Item::Album(album)
                    })
                    .collect();
                lyra_core::Shelf {
                    id: format!("long-{shelf}"),
                    title: format!("Long Shelf {shelf}"),
                    items,
                }
            })
            .collect();
        rt.update(|s, _| s.home = Load::Ready(shelves));
        settle_nav(&mut rt);
        let count_cards = |rt: &rune::Runtime<Lyra>| {
            rt.elements()
                .into_iter()
                .filter(|e| {
                    !e.exiting
                        && e.key.as_deref().is_some_and(|key| {
                            key == "featured"
                                || (key.starts_with("card-shelf-long-") && key.contains("-item-"))
                        })
                })
                .count()
        };
        let before = count_cards(&rt);
        assert!(
            before > 0 && before < 160,
            "Home must window each shelf instead of mounting all 480 cards, got {before}"
        );
        let y0 = rt.scroll_offset_f64("scroll").expect("home scroll").1;
        let rebuilds0 = rt.stats.rebuilds;
        for _ in 0..90 {
            rt.wheel_event(
                rune::WheelEvent::new(0.0, -72.0)
                    .at(760.0, 360.0)
                    .precise(true),
            );
            rt.frame(1.0 / 120.0);
        }
        for _ in 0..120 {
            if !rt.frame(0.02) {
                break;
            }
        }
        let y1 = rt.scroll_offset_f64("scroll").expect("scrolled home").1;
        assert!(
            y1 > y0 + 200.0,
            "expected Home to scroll vertically, got {y0} -> {y1}"
        );
        assert_eq!(
            rt.stats.rebuilds, rebuilds0,
            "vertical Home scrolling must not rebuild the view"
        );
        let after = count_cards(&rt);
        assert!(
            after > 0 && after < 160,
            "vertical Home scrolling must keep each shelf windowed, got {after} of 480"
        );
    }

    #[test]
    fn home_windowed_shelves_preserve_featured_and_deduplicated_card_keys() {
        use lyra_core::Playlist;
        let mut rt = nav_runtime((1800.0, 800.0), false);
        rt.update(|s, _| {
            s.home = Load::Ready(vec![lyra_core::Shelf {
                id: "dedup".into(),
                title: "Dedup Home Shelf".into(),
                items: vec![
                    Item::Album(Album {
                        id: "hero".into(),
                        title: "Featured Home Album".into(),
                        ..Album::default()
                    }),
                    Item::Album(Album {
                        id: String::new(),
                        title: "Blank Empty".into(),
                        ..Album::default()
                    }),
                    Item::Album(Album {
                        id: "   ".into(),
                        title: "Blank Space".into(),
                        ..Album::default()
                    }),
                    Item::Album(Album {
                        id: "dup".into(),
                        title: "First Dup Album".into(),
                        ..Album::default()
                    }),
                    Item::Playlist(Playlist {
                        id: "dup".into(),
                        title: "Second Dup Playlist".into(),
                        ..Playlist::default()
                    }),
                    Item::Album(Album {
                        id: "unique".into(),
                        title: "Unique Home Album".into(),
                        ..Album::default()
                    }),
                    Item::Album(Album {
                        id: "dup".into(),
                        title: "Third Dup Album".into(),
                        ..Album::default()
                    }),
                ],
            }]);
        });
        settle_nav(&mut rt);
        assert!(
            rt.duplicate_keys().is_empty(),
            "Home virtual shelf produced duplicate keys: {:?}",
            rt.duplicate_keys()
        );
        assert!(
            rt.find("featured").is_some(),
            "first album must keep its featured flight key"
        );
        assert!(
            rt.find("card-shelf-dedup-dup#4").is_some(),
            "duplicate card key must include its index"
        );
        assert!(
            rt.find("card-shelf-dedup-dup#6").is_some(),
            "later duplicate card key must include its index"
        );
        let texts: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| !e.exiting)
            .filter_map(|e| e.text)
            .collect();
        for title in [
            "Featured Home Album",
            "Blank Empty",
            "Blank Space",
            "First Dup Album",
            "Second Dup Playlist",
            "Unique Home Album",
            "Third Dup Album",
        ] {
            assert_eq!(
                texts.iter().filter(|t| t.as_str() == title).count(),
                1,
                "expected {title:?} once, texts={texts:?}"
            );
        }
    }

    #[test]
    fn large_non_home_shelf_and_expanded_grid_window_without_losing_keys() {
        use lyra_core::Album;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        let mut album = lyra_core::mock::album(0);
        album.tracks.clear();
        album.more_by.clear();
        album.other_versions.clear();
        album.related = (0..120)
            .map(|i| Album {
                id: format!("rel-{i:03}"),
                title: format!("Related {i:03}"),
                artist: "Neon Tides".into(),
                ..Album::default()
            })
            .collect();
        let album_id = album.id.clone();
        let shelf_key = format!("related-albums-{album_id}");
        app.albums.insert(album_id.clone(), Load::Ready(album));
        app.go(Page::Album(album_id.clone()));
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 640.0), Env::default());
        settle_nav(&mut rt);

        let shelf_cards = |rt: &Runtime<Lyra>| {
            let prefix = format!("card-{shelf_key}-");
            rt.elements()
                .into_iter()
                .filter(|e| {
                    !e.exiting && e.key.as_deref().is_some_and(|key| key.starts_with(&prefix))
                })
                .count()
        };
        let strip_cards = shelf_cards(&rt);
        assert!(
            strip_cards > 0 && strip_cards < 80,
            "large related shelf must mount only its window, got {strip_cards} of 120"
        );

        rt.update(|s, _| s.expanded_shelf = Some(shelf_key.clone()));
        settle_nav(&mut rt);
        assert!(rt.find("expanded-grid").is_some());
        let grid_prefix = format!("card-{shelf_key}-");
        let grid_cards = rt
            .elements()
            .into_iter()
            .filter(|e| {
                if e.exiting {
                    return false;
                }
                let Some(key) = e.key.as_deref() else {
                    return false;
                };
                key.starts_with(&grid_prefix) || key.starts_with("card-expanded-grid-")
            })
            .count();
        assert!(
            grid_cards < 80,
            "expanded grid must mount only its window, got {grid_cards} of 120"
        );
        assert!(
            rt.elements().iter().any(|e| {
                !e.exiting
                    && e.key
                        .as_deref()
                        .is_some_and(|key| key.starts_with(&grid_prefix))
            }),
            "expanded first row must keep the shelf card keys for continuations"
        );
        assert!(rt.duplicate_keys().is_empty());
    }

    #[test]
    fn search_video_cards_are_discoverable_explicit_and_leave_playback_alone() {
        use rune::{Env, Runtime, TextEdit};

        let mut app = Lyra::new(crate::backend::Backend::mock(), Default::default());
        app.sync = true;
        app.boot();
        app.play_album("album-0", Start::Play);
        let playing = app.queue.current().map(|track| track.id.clone());
        let now = app.now.as_ref().map(|track| track.id.clone());
        let video = Track {
            id: "1445892385".into(),
            title: "Signal (Video)".into(),
            artist: "Neon Tides".into(),
            artwork: lyra_core::mock::album(0).artwork,
            is_music_video: true,
            ..Default::default()
        };
        app.page = Page::Search;
        app.query = TextEdit::new("neon");
        app.results_for = "neon".into();
        app.results = Load::Ready(lyra_core::SearchResults {
            top: vec![Item::Track(video.clone())],
            music_videos: vec![video],
            ..Default::default()
        });
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("res-videos").is_some());
        assert!(rt.find("search-filter-videos").is_some());
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for expected in ["Signal (Video)", "Neon Tides", "Watch on Apple Music"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?}: {texts:?}"
            );
        }

        rt.click("search-filter-videos");
        for _ in 0..40 {
            if !rt.frame(0.02) {
                break;
            }
        }
        assert_eq!(rt.state.search_filter, SearchFilter::Videos);
        assert!(rt.find("search-all-videos").is_some());
        rt.click("video-1445892385");
        rt.frame(0.1);
        assert_eq!(
            rt.state.queue.current().map(|track| track.id.clone()),
            playing
        );
        assert_eq!(rt.state.now.as_ref().map(|track| track.id.clone()), now);
        let link = rt.state.open_link.as_deref().expect("validated video link");
        assert_eq!(
            link,
            "https://music.apple.com/us/music-video/signal-video/1445892385"
        );
        assert!(crate::share::validate_music_video_url(link).is_ok());
    }
}
