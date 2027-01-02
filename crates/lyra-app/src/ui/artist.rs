//! Artist page, laid out like the Music app: a wide artwork hero, Top Songs beside
//! the latest release, then the discography shelves. Empty shelves are omitted.

use std::collections::HashSet;
use std::rc::Rc;

use lyra_core::{Album, Artist, Track};
use rune::tok::TextStyle;
use rune::{Color, Cursor, El, ScrollSpec, col, el, row, text};

use crate::app::{Load, Lyra, Page};
use crate::icons;
use crate::queue::Start;
use crate::theme::{self, Theme};
use crate::ui::kit::{self, ChildOpt, ItemRef, artwork, ic, rise, section_title};
use crate::ui::pages::{self, failed};
use crate::ui::{BOTTOM_CLEAR, TOP};

const HERO_NAME: TextStyle = TextStyle::new(48.0, 730.0).tracking(-1.4).lh(50.0);
const HERO_NAME_NARROW: TextStyle = TextStyle::new(40.0, 730.0).tracking(-1.2).lh(42.0);
const PORTRAIT_NAME: TextStyle = TextStyle::new(56.0, 720.0).tracking(-1.7).lh(58.0);
const CAPTION_COVERAGE: f32 = 0.87;
/// Source top fraction shown for a square-only photo, so hair keeps headroom.
const SQUARE_TOP: f32 = 0.085;
/// Keep a square-only photo from becoming an extreme letterbox strip.
const SQUARE_STAGE_ASPECT: f32 = 3.0;
const SQUARE_EDGE_FADE: f32 = 0.22;
const PLAY_HOVER_ALPHA: f32 = 0.08;
const PLAY_PRESS_ALPHA: f32 = 0.12;
const LATEST_W: f32 = 208.0;
const TOP_SONGS_SHELF: &str = "artist-top-songs";

/// Section titles that the page will actually draw, in order.
#[cfg(test)]
pub(crate) fn visible_sections(artist: &Artist) -> Vec<&'static str> {
    let mut sections = Vec::new();
    if !artist.top_songs.is_empty() {
        sections.push(tr!("artist.top_songs"));
    }
    if artist.latest_release.is_some() {
        sections.push(tr!("artist.latest_release"));
    }
    if !studio_albums(artist).is_empty() {
        sections.push(tr!("label.albums"));
    }
    if !artist.singles.is_empty() {
        sections.push(tr!("artist.singles"));
    }
    if !artist.compilations.is_empty() {
        sections.push(tr!("artist.compilations"));
    }
    if !artist.appears_on.is_empty() {
        sections.push(tr!("artist.appears_on"));
    }
    if !artist.playlists.is_empty() {
        sections.push(tr!("artist.artist_playlists"));
    }
    if !artist.music_videos.is_empty() {
        sections.push(tr!("label.music_videos"));
    }
    if !artist.similar_artists.is_empty() {
        sections.push(tr!("artist.similar"));
    }
    if about_text(&artist.bio).is_some() || !about_facts(artist).is_empty() {
        sections.push(tr!("artist.about_section"));
    }
    sections
}

/// These bindings change paint and hit testing without a view commit. Each
/// navigation starts fresh bindings so the outgoing hero keeps its last pose.
#[derive(Clone)]
pub(crate) struct ArtistScroll {
    offset: rune::Live<[f32; 2]>,
    scale: rune::Live<f32>,
    photo: rune::Live<f32>,
    caption: rune::Live<f32>,
    pill: rune::Live<f32>,
}

impl Default for ArtistScroll {
    fn default() -> Self {
        Self {
            offset: rune::Live::new([0.0, 0.0]),
            scale: rune::Live::new(1.0),
            photo: rune::Live::new(1.0),
            caption: rune::Live::new(1.0),
            pill: rune::Live::new(0.0),
        }
    }
}

impl ArtistScroll {
    fn update(&self, y: f32, height: f32, reduced: bool) {
        let y = y.clamp(0.0, height);
        let switch = (height - 140.0).max(88.0);
        let progress = if reduced { 0.0 } else { y / height };
        self.offset.set([0.0, progress * height * 0.36]);
        self.scale.set(1.0 + progress * 0.045);
        self.photo.set(1.0 - 0.9 * progress);
        let end = switch.min(330.0);
        self.caption
            .set(((end - y) / end.min(210.0)).clamp(0.0, 1.0));
        self.pill.set(((y - switch + 24.0) / 48.0).clamp(0.0, 1.0));
    }
}

pub(super) fn pill(s: &Lyra, room: f32, t: Theme) -> Option<El> {
    let Page::Artist(id) = &s.page else {
        return None;
    };
    let artist = s.artists.get(id)?.ready()?;
    if room < 100.0 {
        return None;
    }
    let mut pill = row()
        .key("artist-pill")
        .h(34.0)
        .w(room.min(192.0))
        .px(5.0)
        .gap(7.0)
        .center_y()
        .live_opacity(&s.artist_scroll.pill);
    if let Some(art) = artist.artwork.as_ref().filter(|_| room >= 158.0) {
        pill = pill.child(artwork(s, Some(art), 24.0, 24.0, 12.0, t));
    }
    pill = pill.child(col().w(0.0).min_w(0.0).grow(1.0).child(kit::label_trunc(
        artist.name.as_str(),
        theme::SMALL_STRONG,
        t.text,
    )));
    if !artist.top_songs.is_empty() {
        let id = artist.id.clone();
        let (fill, ink) = play_colors(t.accent);
        pill = pill.child(
            kit::icon_btn(
                "artist-pill-play",
                &icons::PLAY,
                11.0,
                ink,
                tr!("action.play"),
                t,
            )
            .size(24.0, 24.0)
            .radius(12.0)
            .fill(fill)
            .hover(Color::BLACK.alpha(PLAY_HOVER_ALPHA))
            .press(Color::BLACK.alpha(PLAY_PRESS_ALPHA))
            .on_press(move |s: &mut Lyra| s.play_artist_top_songs(&id, false, Start::Play)),
        );
    }
    Some(kit::glass(
        pill.child(more(artist, "artist-pill-more", t.text, t)),
        17.0,
        kit::Tint::Button,
        t,
    ))
}

pub(crate) fn page(s: &Lyra, id: &str, pad: f32, trail: f32, w: f32, t: Theme) -> El {
    let mut follow = None;
    let body = match s.artists.get(id) {
        Some(Load::Ready(artist)) => {
            let header = Header::new(s, artist, pad, trail, w, t);
            let motion = s.artist_scroll.clone();
            let reduced = t.reduced_motion || s.reduce_motion;
            follow = Some(move |pos: rune::ScrollPos| {
                motion.update(pos.offset[1], header.height, reduced)
            });
            ready(s, artist, header, w, t)
        }
        Some(Load::Failed(err)) => failed("artist-failed", err, t).pt(TOP).pl(pad),
        _ => loading(s, id, pad, trail, w, t),
    };
    let inner = pages::attach_scroll_restore_body(
        s,
        col()
            .key("scroll-body")
            .w_full()
            .pb(BOTTOM_CLEAR)
            .motion(rune::Spring::NONE)
            .child(body),
        false,
    );
    let viewport = col()
        .key("scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(inner);
    let viewport = if let Some(follow) = follow {
        viewport.chain_scroll_offset(follow)
    } else {
        viewport
    };
    pages::attach_scroll_restore_viewport(s, viewport, false)
}

fn ready(s: &Lyra, artist: &Artist, header: Header<'_>, w: f32, t: Theme) -> El {
    let (pad, trail) = (header.left, header.right);
    let mut sections = col()
        .key("artist")
        .w_full()
        .pl(pad)
        .pr(trail)
        .pt(30.0)
        .gap(34.0);
    let mut n = 0usize;
    let mut push = |sections: &mut El, block: El| {
        let prev = std::mem::replace(sections, el());
        *sections = prev.child(rise(block, n));
        n += 1;
    };

    let show_songs = !artist.top_songs.is_empty();
    let show_latest = artist.latest_release.is_some();
    if show_songs || show_latest {
        push(
            &mut sections,
            top_block(s, artist, w, show_songs, show_latest, t),
        );
    }
    let details_failed = s.artist_details_failed(&artist.id);
    if details_failed {
        let retry_id = artist.id.clone();
        let missing = tr!("artist.details_partial");
        push(
            &mut sections,
            row()
                .key("artist-details-partial")
                .w_full()
                .flex_wrap()
                .gaps(12.0, 8.0)
                .items_center()
                .child(kit::label(missing, theme::BODY, t.text2))
                .child(
                    kit::secondary_btn(
                        "artist-details-partial-retry",
                        None,
                        tr!("action.try_again_button"),
                        t,
                    )
                    .on_press(move |s: &mut Lyra| s.retry_artist_details(&retry_id)),
                ),
        );
    }

    let shelf_prefix = format!("artist-{}", artist.id);
    let albums_idx = studio_album_indices(artist);
    if !albums_idx.is_empty() {
        let key = format!("{shelf_prefix}-albums");
        let artist_id: Rc<str> = Rc::from(artist.id.as_str());
        let order: Rc<[usize]> = Rc::from(albums_idx);
        push(
            &mut sections,
            pages::shelf_row_at(
                s,
                &key,
                tr!("label.albums"),
                order.len(),
                move |s: &Lyra, idx| {
                    let artist = s.artists.get(artist_id.as_ref()).and_then(Load::ready)?;
                    let album = artist.albums.get(*order.get(idx)?)?;
                    Some(ItemRef::Album(album))
                },
                168.0,
                w,
                0,
                t,
            ),
        );
    }
    for (suffix, title, list) in [
        ("singles", tr!("artist.singles"), &artist.singles),
        (
            "compilations",
            tr!("artist.compilations"),
            &artist.compilations,
        ),
        ("appears", tr!("artist.appears_on"), &artist.appears_on),
    ] {
        if !list.is_empty() {
            let key = format!("{shelf_prefix}-{suffix}");
            let artist_id: Rc<str> = Rc::from(artist.id.as_str());
            let list_kind = match suffix {
                "singles" => 0u8,
                "compilations" => 1,
                _ => 2,
            };
            let count = list.len();
            push(
                &mut sections,
                pages::shelf_row_at(
                    s,
                    &key,
                    title,
                    count,
                    move |s: &Lyra, idx| {
                        let artist = s.artists.get(artist_id.as_ref()).and_then(Load::ready)?;
                        let list = match list_kind {
                            0 => &artist.singles,
                            1 => &artist.compilations,
                            _ => &artist.appears_on,
                        };
                        list.get(idx).map(ItemRef::Album)
                    },
                    168.0,
                    w,
                    0,
                    t,
                ),
            );
        }
    }
    if !artist.playlists.is_empty() {
        let key = format!("{shelf_prefix}-playlists");
        let artist_id: Rc<str> = Rc::from(artist.id.as_str());
        let count = artist.playlists.len();
        push(
            &mut sections,
            pages::shelf_row_at(
                s,
                &key,
                tr!("artist.artist_playlists"),
                count,
                move |s: &Lyra, idx| {
                    let artist = s.artists.get(artist_id.as_ref()).and_then(Load::ready)?;
                    artist.playlists.get(idx).map(ItemRef::Playlist)
                },
                168.0,
                w,
                0,
                t,
            ),
        );
    }
    if !artist.music_videos.is_empty() {
        push(&mut sections, videos(s, artist, w, t));
    }
    if !artist.similar_artists.is_empty() {
        let key = format!("{shelf_prefix}-similar");
        let artist_id: Rc<str> = Rc::from(artist.id.as_str());
        let count = artist.similar_artists.len();
        push(
            &mut sections,
            pages::shelf_row_at(
                s,
                &key,
                tr!("artist.similar"),
                count,
                move |s: &Lyra, idx| {
                    let artist = s.artists.get(artist_id.as_ref()).and_then(Load::ready)?;
                    artist.similar_artists.get(idx).map(ItemRef::Artist)
                },
                132.0,
                w,
                0,
                t,
            ),
        );
    }
    let facts = about_facts(artist);
    if (!artist.partial || details_failed)
        && (about_text(&artist.bio).is_some() || !facts.is_empty())
    {
        push(&mut sections, about(artist, &facts, t));
    }

    with_hero(header, hero(s, artist, header, t), sections, t)
}

// Keep the matched photo on the same path when metadata replaces the skeleton.
fn with_hero(header: Header<'_>, hero: El, sections: El, t: Theme) -> El {
    col()
        .w_full()
        .child(
            el().key("artist-hero-feather")
                .pin(Some(0.0), Some(header.height), Some(0.0), None)
                .h(990.0)
                .a11y_hidden()
                .linear_gradient(std::f32::consts::PI, [(0.0, header.tint), (1.0, t.bg)]),
        )
        .child(hero)
        .child(sections)
}

#[derive(Clone, Copy)]
struct Header<'a> {
    picture: Option<&'a crate::art::Art>,
    request: Option<u32>,
    pending: bool,
    width: f32,
    left: f32,
    right: f32,
    height: f32,
    stacked: bool,
    square: bool,
    square_only: bool,
    wash: bool,
    tint: Color,
}

fn page_tint(bg: Color, dark: bool) -> Color {
    // Hold lightness steady so pale photos cannot wash out the white caption.
    let [_, chroma, hue] = theme::to_oklch(bg);
    let lightness = if dark { 0.21 } else { 0.97 };
    theme::oklch_gamut(lightness, (chroma * 0.6).min(0.035), hue)
}

fn picture_height(width: f32) -> f32 {
    (width * 0.255 + 189.0).clamp(358.0, 556.0)
}

fn hero_display_px(art: &lyra_core::Artwork, width: f32, hair: f32) -> f32 {
    // A wide photo fills the height and crops at the sides; a square photo fills the width.
    let aspect = if art.height > 0 {
        art.width as f32 / art.height as f32
    } else {
        1.0
    };
    width.max(picture_height(width) * aspect) / hair
}

impl<'a> Header<'a> {
    fn new(s: &'a Lyra, artist: &Artist, left: f32, right: f32, w: f32, t: Theme) -> Self {
        let width = left + w + right;
        let banner = artist
            .banner
            .as_ref()
            .filter(|a| !a.url_template.is_empty());
        let avatar = artist
            .artwork
            .as_ref()
            .filter(|a| !a.url_template.is_empty());
        let square_only = banner.is_none() && avatar.is_some();
        let picture = if let Some(art) = banner {
            s.art
                .artist_picture(art, hero_display_px(art, width, t.hair))
        } else if let Some(art) = avatar {
            s.art
                .artist_avatar_picture(art, hero_display_px(art, width, t.hair))
        } else {
            Default::default()
        };
        let square =
            !square_only && !picture.pending && picture.image.is_none() && avatar.is_some();
        let stacked = w < 555.0 || square;
        let height = if square {
            picture_height(width).min(524.0)
        } else if square_only || picture.pending || picture.image.is_some() {
            picture_height(width)
        } else if stacked {
            216.0
        } else {
            166.0
        };
        let image = if square_only {
            picture.image
        } else {
            picture.image.or_else(|| s.art.get(avatar)).or_else(|| {
                if picture.pending {
                    s.art.get(s.artist_preview.as_ref())
                } else {
                    None
                }
            })
        };
        let wash = square_only
            && picture.request.is_some()
            && image.is_some_and(|a| a.px.size().0 <= crate::art::SMALL);
        let palette = image
            .and_then(|a| {
                if square_only {
                    a.computed_palette()
                } else {
                    Some(a.palette)
                }
            })
            .unwrap_or_else(|| s.art.palette(banner.or(avatar)));
        Self {
            picture: image,
            request: picture.request,
            pending: picture.pending,
            width,
            left,
            right,
            height,
            stacked,
            square,
            square_only,
            wash,
            tint: page_tint(palette.bg, t.dark),
        }
    }
}

fn square_stage(max_width: f32, height: f32) -> f32 {
    max_width.min(height * SQUARE_STAGE_ASPECT).max(1.0)
}

fn crop_lift(scaled_h: f32, height: f32, square: bool) -> f32 {
    let excess = (scaled_h - height).max(0.0);
    if square {
        // A square-only photo shows the same upper band at every width, with hair
        // headroom and faces above the caption. The stage cap keeps the band tall.
        (scaled_h * SQUARE_TOP).min(excess)
    } else {
        // Wide banners keep the 0.8.1 5 to 6% top anchor.
        let base = if height <= 444.0 { 0.05 } else { 0.06 };
        excess * base
    }
}

fn crop(px: &rune::Pixels, width: f32, height: f32, square: bool) -> El {
    let (w, h) = px.size();
    let scaled_h = width * h as f32 / w as f32;
    let lift = crop_lift(scaled_h, height, square);
    el().pin(Some(0.0), Some(-lift), None, None)
        .size(width, height + lift)
        .pixels_fit(px, rune::SurfaceFit::Fill)
        .surface_anchor(rune::Align::Center, rune::Align::Start)
}

pub(crate) fn portrait_surface_id(id: &str) -> String {
    format!("artist-{id}-portrait")
}

fn motion_target(artist: &Artist) -> Option<lyra_core::MotionTarget> {
    let id = artist
        .catalog_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .unwrap_or(artist.id.as_str());
    (!id.is_empty() && !id.starts_with("r."))
        .then(|| lyra_core::MotionTarget::Artist(id.to_string()))
}

fn media(s: &Lyra, artist: &Artist, header: Header<'_>, t: Theme) -> El {
    let Header {
        width,
        height,
        left,
        right,
        square,
        square_only,
        ..
    } = header;
    let panel_open = s.panel != crate::app::Panel::None && right > 64.0;
    let (inset, full_stage) = if square_only && panel_open {
        let edge = width - right + 16.0;
        let sidebar_bleed = ((edge - left) * 0.25).clamp(0.0, 112.0);
        let inset = (left - sidebar_bleed).max(0.0);
        (inset, edge - inset)
    } else if square && s.panel != crate::app::Panel::None {
        // Keep the sharp portrait inside the caption column. The blurred copy still
        // fills the whole window behind both glass panels.
        let right = width - header.right;
        let side = height.min(right - left);
        (right - side, side)
    } else if square {
        let margin = if width > 1120.0 { 64.0 } else { 16.0 };
        let right = width - margin;
        let side = height.min(right);
        (right - side, side)
    } else {
        let inset = (left - 112.0).max(0.0);
        (inset, width - inset)
    };
    let stage = if square_only {
        square_stage(full_stage, height)
    } else {
        full_stage
    };
    let stage_left = inset + (full_stage - stage) * 0.5;
    let photo_h = if square { stage } else { height };
    let top = (height - photo_h).min(TOP);
    s.note_hero_bottom(top + photo_h);
    let mut media = el().key("artist-media").size(width, height).a11y_hidden();
    let mut image = el()
        .key("artist-hero-art")
        .pin(Some(stage_left), Some(top), None, None)
        .size(stage, photo_h)
        .clip_rounded(0.0);
    if square_only || square {
        image = image.frame_motion(theme::GLIDE);
        if top > 0.0 {
            image = image.mask_fade_y(0.12, 0.18);
        }
    }
    let art = if square_only {
        &artist.artwork
    } else {
        &artist.banner
    };
    if let (Some(art), Some(side)) = (art, header.request) {
        let art = art.clone();
        media = media.child(
            kit::pin_fill(el().key(format!("artist-load-{side}-{}", art.url_template))).on_visible(
                move |s: &mut Lyra, visible, tx| {
                    if visible {
                        s.want_artist_picture(&art, side);
                    }
                    if !s.sync {
                        tx.live_only();
                    }
                },
            ),
        );
    }
    if square
        && let Some(art) = &artist.artwork
        && let Some(side) = crate::art::fullscreen_side(
            art,
            height / t.hair,
            header.picture.map_or(0, |a| a.px.size().0),
        )
    {
        image = image.child(kit::artwork_loader(art, side));
    }
    if header.pending || header.wash {
        if let Some(a) = header.picture {
            // The matched card, or a small cached thumbnail, fades into a wash
            // of its own colours instead of stretching over the hero.
            if !t.glass.solid {
                media = media.child(
                    kit::pin_fill(el().key("artist-preview"))
                        .clip_soft(0.0)
                        .child(crop(&a.px, width, height, square_only).blur(36.0))
                        .child(kit::pin_fill(el()).fill(header.tint.alpha(0.55))),
                );
            }
            image = image
                .pixels_fit(&a.px, rune::SurfaceFit::Fill)
                .surface_anchor(rune::Align::Center, rune::Align::Start)
                .opacity(0.0);
        }
    } else if let Some(a) = header.picture {
        let moving = |el: El| {
            el.live_offset(&s.artist_scroll.offset)
                .live_scale(&s.artist_scroll.scale)
                .live_opacity(&s.artist_scroll.photo)
        };
        if !t.glass.solid && (square_only || inset > 0.0) {
            let bleed = moving(el().size(width, height))
                .child(crop(&a.px, width, height, square_only).blur(36.0))
                .child(kit::pin_fill(el()).fill(header.tint.alpha(if square {
                    0.8
                } else {
                    0.14
                })));
            let bleed_w = if square_only || square {
                width
            } else {
                inset + 84.0
            };
            media = media.child(
                el().key("artist-bleed")
                    .pin(Some(0.0), Some(0.0), None, None)
                    .size(bleed_w, height)
                    .clip_soft(0.0)
                    .child(bleed),
            );
        }
        let (left_feather, right_feather) = if square_only {
            if stage < full_stage - 0.5 {
                (SQUARE_EDGE_FADE, SQUARE_EDGE_FADE)
            } else {
                let lf = if stage_left > 0.0 {
                    ((left - inset).min(84.0) / stage).min(0.28)
                } else {
                    0.0
                };
                let rf = if panel_open && !t.glass.solid {
                    (32.0 / stage).min(0.12)
                } else {
                    0.0
                };
                (lf, rf)
            }
        } else if square {
            (0.32, 0.16)
        } else if inset > 0.0 {
            (84.0 / stage, 0.0)
        } else {
            (0.0, 0.0)
        };
        let mut photo = moving(
            el().key("artist-photo")
                .size(stage, photo_h)
                .frame_motion(theme::GLIDE),
        )
        .mask_fade_x(left_feather, right_feather)
        .child(
            crop(&a.px, stage, photo_h, square_only)
                .key("artist-crop")
                .frame_motion(theme::GLIDE),
        );
        if (square_only || square)
            && let (Some(art), Some(target)) = (artist.artwork.as_ref(), motion_target(artist))
        {
            let surface = portrait_surface_id(&artist.id);
            photo = photo.child_opt(kit::motion_cover(s, Some(art), &target, &surface, 0.0, t));
        }
        image = image.child(photo);
    }
    if !artist.id.is_empty() {
        let mid = s
            .hero_match
            .clone()
            .unwrap_or_else(|| kit::matched_id("hero", &artist.id));
        let suppressed = s.is_match_suppressed(&mid);
        image = kit::apply_flight_match(image, s, mid);
        if !suppressed {
            image = image.matched_in_place();
        }
    }
    media.child(image)
}

fn play_colors(accent: Color) -> (Color, Color) {
    let ink = Color::WHITE;
    if theme::contrast_ratio(ink, accent) >= 4.5 {
        return (accent, ink);
    }
    // Mixing toward black in linear light gives the minimum darkening at the target ratio.
    let target_luminance = (ink.luminance() + 0.05) / 4.53 - 0.05;
    let darkening = 1.0 - target_luminance / accent.luminance();
    (accent.mix(Color::BLACK, darkening), ink)
}

fn more(artist: &Artist, key: &'static str, ink: Color, t: Theme) -> El {
    let id = artist.id.clone();
    kit::icon_btn(key, &icons::MORE, 16.0, ink, tr!("label.more"), t).on_press(
        move |s: &mut Lyra, tx: &mut rune::Tx| {
            super::menu::open(
                s,
                tx,
                super::menu::MenuTarget::Artist(id.clone()),
                key.into(),
            );
        },
    )
}

fn actions(s: &Lyra, artist: &Artist, ink: Color, t: Theme) -> El {
    let fill = if t.glass.solid {
        t.glass.opaque
    } else if t.dark {
        Color::BLACK.alpha(0.26)
    } else {
        Color::WHITE.alpha(0.8)
    };
    let rim = ink.alpha(0.23);
    let mut actions = row().key("artist-actions").gap(10.0).center_y();
    if !artist.top_songs.is_empty() {
        let id = artist.id.clone();
        let shuffle_id = id.clone();
        let (play_fill, play_ink) = play_colors(t.accent);
        actions = actions
            .child(
                kit::pill_btn(
                    "artist-play",
                    Some(&icons::PLAY),
                    tr!("action.play"),
                    20.0,
                    play_fill,
                    play_ink,
                    Color::BLACK.alpha(PLAY_HOVER_ALPHA),
                    Color::BLACK.alpha(PLAY_PRESS_ALPHA),
                    None,
                )
                .h(36.0)
                .radius(18.0)
                .on_press(move |s: &mut Lyra| s.play_artist_top_songs(&id, false, Start::Play)),
            )
            .child(
                kit::pill_btn(
                    "artist-shuffle",
                    Some(&icons::SHUFFLE),
                    tr!("action.shuffle"),
                    18.0,
                    fill,
                    ink,
                    t.hover,
                    t.press,
                    Some((t.hair, rim)),
                )
                .h(36.0)
                .radius(18.0)
                .on_press(move |s: &mut Lyra| {
                    s.play_artist_top_songs(&shuffle_id, false, Start::Shuffle)
                }),
            );
    }
    if s.artist_favorite_available(&artist.id) {
        let favorite = s.artist_favorite_state(&artist.id) == lyra_core::FavoriteState::Favorite;
        let pending = s.is_artist_favorite_pending(&artist.id);
        let id = artist.id.clone();
        let (icon, color, label) = if favorite {
            (&icons::STAR, t.accent, tr!("action.unfavourite_artist"))
        } else {
            (&icons::STAR_OUTLINE, ink, tr!("action.favourite_artist"))
        };
        actions = actions.child(
            kit::icon_btn("artist-favorite", icon, 17.0, color, label, t)
                .size(36.0, 36.0)
                .radius(18.0)
                .fill(fill)
                .border(t.hair, rim)
                .checked(favorite)
                .opacity(if pending { 0.6 } else { 1.0 })
                .on_press(move |s: &mut Lyra| s.toggle_artist_favorite(&id)),
        );
    }
    actions.child(
        more(artist, "artist-more", ink, t)
            .size(36.0, 36.0)
            .radius(18.0)
            .fill(fill)
            .border(t.hair, rim),
    )
}

fn hero(s: &Lyra, artist: &Artist, header: Header<'_>, t: Theme) -> El {
    let Header {
        width,
        left,
        right,
        height,
        stacked,
        tint,
        ..
    } = header;

    let ink = if t.dark {
        Color::WHITE
    } else {
        Color::srgb(0x1d1d1f)
    };
    let (name, bottom) = match (header.square, width > 1120.0) {
        (true, true) => (PORTRAIT_NAME, 34.0),
        (true, false) => (HERO_NAME_NARROW, 26.0),
        (false, true) => (HERO_NAME, 24.0),
        (false, false) => (HERO_NAME_NARROW, 20.0),
    };
    let mut identity = col()
        .key("artist-identity")
        .gap(5.0)
        .child(kit::label_wrap(artist.name.as_str(), name, ink).max_lines(2));
    let genre = genre_line(artist);
    let meta = [genre.as_deref(), about_text(&artist.origin)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    if !meta.is_empty() {
        identity = identity.child(kit::label_trunc(meta, theme::BODY, ink));
    }
    let caption = if stacked {
        col().items_start().gap(8.0).child(identity.w_full())
    } else {
        row()
            .items_end()
            .gap(24.0)
            .child(identity.w(0.0).min_w(0.0).grow(1.0))
    }
    .key("artist-caption")
    .live_opacity(&s.artist_scroll.caption)
    .child(actions(s, artist, ink, t));

    // Anchor the fade to the top of the actual caption. Wrapping the name
    // adds another protected line without changing the crop or moving the buttons.
    let blend = (height * 0.48 - bottom - if stacked { 132.0 } else { 78.0 }).max(0.0);
    let shade = tint.alpha(CAPTION_COVERAGE);
    let footer = col()
        .w_full()
        .child(
            el().key("artist-hero-scrim")
                .w_full()
                .h(blend)
                .a11y_hidden()
                .linear_gradient(
                    std::f32::consts::PI,
                    [
                        (0.0, tint.alpha(0.0)),
                        (0.55, tint.alpha(if t.dark { 0.4 } else { 0.25 })),
                        (1.0, shade),
                    ],
                ),
        )
        .child(
            col()
                .w_full()
                .pl(left)
                .pr(right)
                .pb(bottom)
                .linear_gradient(
                    std::f32::consts::PI,
                    [(0.0, shade), (0.8, tint), (1.0, tint)],
                )
                .child(caption),
        );
    hero_frame(s, artist, header, t).child(footer)
}

fn hero_frame(s: &Lyra, artist: &Artist, header: Header<'_>, t: Theme) -> El {
    // With no picture, let a wrapped name make room below navigation.
    col()
        .key("artist-hero")
        .w_full()
        .min_h(header.height)
        .pt(TOP)
        .justify_end()
        .fill(header.tint)
        .child(media(s, artist, header, t).pin(Some(0.0), Some(0.0), None, None))
}

fn top_block(
    s: &Lyra,
    artist: &Artist,
    w: f32,
    show_songs: bool,
    show_latest: bool,
    t: Theme,
) -> El {
    let expanded = s.expanded_shelf.as_deref() == Some(TOP_SONGS_SHELF);
    let beside = !expanded && show_songs && show_latest && w >= 860.0;
    let songs = show_songs.then(|| {
        let width = if beside {
            (w - LATEST_W - 28.0).max(200.0)
        } else {
            w
        };
        song_list(s, artist, width, !beside, expanded, t)
    });
    let latest = artist
        .latest_release
        .as_deref()
        .filter(|_| show_latest)
        .map(|album| latest_card(s, &artist.id, album, beside, t));
    match (songs, latest, beside) {
        (Some(songs), Some(latest), true) => row()
            .key("artist-top")
            .w_full()
            .gap(28.0)
            .items_start()
            .child(songs)
            .child(latest),
        (Some(songs), Some(latest), false) => col()
            .key("artist-top")
            .w_full()
            .gap(22.0)
            .child(songs)
            .child(latest),
        (Some(songs), None, _) => songs,
        (None, Some(latest), _) => latest,
        (None, None, _) => el(),
    }
}

fn song_list(s: &Lyra, artist: &Artist, width: f32, two_col: bool, expanded: bool, t: Theme) -> El {
    let two = !expanded && two_col && width >= 620.0;
    let artist_id: Rc<str> = Rc::from(artist.id.as_str());
    let collapsed_limit = if two {
        8
    } else if width < 520.0 {
        5
    } else {
        6
    };
    let is_catalog_artist = !artist.id.trim().is_empty() && !artist.id.starts_with("r.");
    let show_toggle = expanded
        || artist.top_songs.len() > collapsed_limit
        || (artist.top_songs.len() >= collapsed_limit && is_catalog_artist);
    let limit = if expanded {
        artist.top_songs.len()
    } else {
        collapsed_limit
    };
    let album_col_w = expanded.then(|| pages::album_col_width(width)).flatten();
    let build_row = |track: &Track, i: usize| {
        let aid = Rc::clone(&artist_id);
        pages::song_row(
            s,
            track,
            i,
            true,
            album_col_w,
            expanded,
            None,
            t,
            move |s: &mut Lyra| s.play_artist_top_songs(&aid, false, Start::Track(i)),
        )
    };
    let list = if two {
        let half = ((width - 24.0) / 2.0).floor();
        let mut left = col().key("col-left").w(half).min_w(0.0).gap(0.0);
        let mut right = col().key("col-right").w(half).min_w(0.0).gap(0.0);
        for (i, track) in artist.top_songs.iter().take(limit).enumerate() {
            let row = build_row(track, i);
            if i.is_multiple_of(2) {
                left = left.child(row);
            } else {
                right = right.child(row);
            }
        }
        row()
            .key("artist-songs-preview-two")
            .w_full()
            .gap(24.0)
            .child(left)
            .child(right)
    } else {
        let mut single = col()
            .key(if expanded {
                "artist-songs-expanded"
            } else {
                "artist-songs-preview"
            })
            .w_full()
            .min_w(0.0)
            .gap(0.0);
        if expanded && album_col_w.is_some() {
            single = single.child(pages::tracklist_head(album_col_w, false, t));
        }
        for (i, track) in artist.top_songs.iter().take(limit).enumerate() {
            single = single.child(build_row(track, i));
        }
        single
    };
    let mut hdr = row()
        .key("artist-songs-head")
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(
            section_title(tr!("artist.top_songs"), t)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    if show_toggle {
        let toggle_id = Rc::clone(&artist_id);
        let label = if expanded {
            tr!("action.show_less")
        } else {
            tr!("action.see_all")
        };
        let mut btn = row()
            .key("artist-top-songs-toggle")
            .gap(3.0)
            .center_y()
            .px(6.0)
            .py(3.0)
            .radius(5.0)
            .cursor(Cursor::Pointer)
            .hover(t.hover)
            .press(t.press)
            .role("button")
            .label(label)
            .focusable(true)
            .on_press(move |s: &mut Lyra| s.toggle_artist_top_songs(&toggle_id))
            .child(text(label).font(theme::SMALL).color(t.text2));
        if !expanded {
            btn = btn.child(ic(&icons::CHEVRON_RIGHT, 12.0, t.text3));
        }
        hdr = hdr.child(btn);
    }
    col()
        .key("artist-songs")
        .w(width)
        .min_w(0.0)
        .gap(10.0)
        .motion(theme::GLIDE)
        .child(hdr)
        .child(list)
}

fn latest_card(s: &Lyra, artist_id: &str, album: &Album, vertical: bool, t: Theme) -> El {
    let id = album.id.clone();
    let mid = (!album.id.is_empty())
        .then(|| kit::matched_id(&format!("artist-{artist_id}-latest"), &album.id));
    let mid_press = mid.clone();
    let open = move |s: &mut Lyra| match &mid_press {
        Some(mid) => s.go_from(Page::Album(id.clone()), mid.clone()),
        None => s.go(Page::Album(id.clone())),
    };
    let meta = release_line(album);
    let side = if vertical { LATEST_W } else { 96.0 };
    let mut cover = artwork(s, album.artwork.as_ref(), side, side, 8.0, t).key("art");
    if let Some(mid) = mid {
        cover = kit::apply_flight_match(cover, s, mid);
    }
    let art = el()
        .key("latest-art")
        .size(side, side)
        .radius(8.0)
        .shadow(3.0, 12.0, t.shadow_soft)
        .child(cover);
    let heading = section_title(tr!("artist.latest_release"), t)
        .w_full()
        .truncate();
    if vertical {
        col()
            .key("latest-release")
            .w(side)
            .gap(10.0)
            .child(heading)
            .child(
                col()
                    .key("latest-vertical")
                    .w(side)
                    .gap(8.0)
                    .role("button")
                    .label(kit::album_card_label(album))
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .on_press(open)
                    .child(art)
                    .child(kit::card_meta_with_explicit(
                        &album.title,
                        &meta,
                        side,
                        t.text2,
                        album.explicit,
                        t,
                    )),
            )
    } else {
        col()
            .key("latest-release")
            .w_full()
            .gap(10.0)
            .child(heading)
            .child(
                row()
                    .key("latest-horizontal")
                    .w_full()
                    .gap(14.0)
                    .center_y()
                    .role("button")
                    .label(kit::album_card_label(album))
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .on_press(open)
                    .child(art)
                    .child(
                        col()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .gap(3.0)
                            .child(kit::title_with_explicit(
                                album.title.as_str(),
                                theme::H3,
                                t.text,
                                6.0,
                                album.explicit,
                                false,
                                t,
                            ))
                            .child(kit::label_trunc(meta, theme::SMALL, t.text2))
                            .child(kit::label_trunc(
                                album.artist.as_str(),
                                theme::SMALL,
                                t.text3,
                            )),
                    ),
            )
    }
}

fn release_line(album: &Album) -> String {
    match (crate::i18n::album_release(album), album.genre.as_deref()) {
        (Some(when), Some(genre)) => format!("{when} · {genre}"),
        (Some(when), None) => when,
        (None, Some(genre)) => genre.to_string(),
        (None, None) => album.artist.clone(),
    }
}

fn studio_album_indices(artist: &Artist) -> Vec<usize> {
    let skip: HashSet<&str> = artist
        .singles
        .iter()
        .chain(&artist.compilations)
        .map(|album| album.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    artist
        .albums
        .iter()
        .enumerate()
        .filter(|(_, album)| !album.title.is_empty() && !skip.contains(album.id.as_str()))
        .map(|(idx, _)| idx)
        .collect()
}

#[cfg(test)]
fn studio_albums(artist: &Artist) -> Vec<&Album> {
    studio_album_indices(artist)
        .into_iter()
        .filter_map(|idx| artist.albums.get(idx))
        .collect()
}

fn videos(s: &Lyra, artist: &Artist, w: f32, t: Theme) -> El {
    let tile: f32 = if w < 560.0 { 210.0 } else { 248.0 };
    let mut strip = row().key("strip").gap(16.0).pt(4.0).pb(8.0).pr(8.0);
    let mut seen = HashSet::with_capacity(artist.music_videos.len());
    for (index, track) in artist.music_videos.iter().enumerate() {
        let key = if !track.id.is_empty() && seen.insert(track.id.as_str()) {
            format!("video-{}", track.id)
        } else {
            format!("video-{}-{index}", track.id)
        };
        strip = strip.child(crate::ui::videos::card(s, track, key, tile, t));
    }
    col()
        .key("artist-videos")
        .w_full()
        .gap(10.0)
        .child(section_title(tr!("label.music_videos"), t))
        .child(kit::horizontal_strip("strip-scroll", strip, 20.0))
}

fn about(artist: &Artist, facts: &[(&'static str, String)], t: Theme) -> El {
    let mut card = kit::surface_card("about", t).child(
        text(tr!("artist.about", artist = artist.name))
            .font(theme::SECTION)
            .color(t.text)
            .w_full()
            .wrap(),
    );
    if !facts.is_empty() {
        let mut list = col().key("about-facts").w_full().gap(6.0);
        for (label, value) in facts {
            list = list.child(
                row()
                    .w_full()
                    .gap(12.0)
                    .child(text(*label).font(theme::SMALL).color(t.text3).w(64.0))
                    .child(
                        text(value.as_str())
                            .font(theme::BODY)
                            .color(t.text)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .wrap(),
                    ),
            );
        }
        card = card.child(list);
    }
    if let Some(bio) = about_text(&artist.bio) {
        card = card.child(text(bio).font(theme::BODY).color(t.text2).w_full().wrap());
    }
    card
}

fn about_text(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn about_facts(artist: &Artist) -> Vec<(&'static str, String)> {
    let mut facts = Vec::with_capacity(3);
    if let Some(born) = about_text(&artist.born_or_formed) {
        let label = if artist.is_group {
            tr!("artist.formed")
        } else {
            tr!("artist.born")
        };
        facts.push((label, born.to_string()));
    }
    if let Some(origin) = about_text(&artist.origin) {
        facts.push((tr!("artist.from"), origin.to_string()));
    }
    if let Some(genre) = genre_line(artist) {
        facts.push((tr!("label.genre"), genre));
    }
    facts
}

fn genre_line(artist: &Artist) -> Option<String> {
    let preferred: Vec<&str> = if artist.genres.is_empty() {
        artist.genre.as_deref().into_iter().collect()
    } else {
        artist
            .genres
            .iter()
            .map(String::as_str)
            .filter(|genre| *genre != "Music")
            .collect()
    };
    let names = if preferred.is_empty() {
        artist.genres.iter().map(String::as_str).collect()
    } else {
        preferred
    };
    (!names.is_empty()).then(|| names.join(", "))
}

fn loading(s: &Lyra, id: &str, pad: f32, trail: f32, w: f32, t: Theme) -> El {
    let h = picture_height(w + pad + trail);
    let column_w = w + pad + trail;

    let mut song_rows = col().key("sk-songs").w_full().gap(8.0);
    for (i, (tw, sw)) in [
        (220.0_f32, 140.0_f32),
        (180.0, 120.0),
        (240.0, 150.0),
        (195.0, 110.0),
    ]
    .into_iter()
    .enumerate()
    {
        let max_bar = (w - 64.0).max(80.0);
        song_rows = song_rows.child(
            row()
                .key(format!("sk-song-{i}"))
                .w_full()
                .h(46.0)
                .px(8.0)
                .gap(12.0)
                .center_y()
                .child(kit::skeleton(
                    &format!("sk-song-art-{i}"),
                    34.0,
                    34.0,
                    6.0,
                    t,
                ))
                .child(
                    col()
                        .gap(6.0)
                        .child(kit::skeleton(
                            &format!("sk-song-t-{i}"),
                            tw.min(max_bar),
                            13.0,
                            5.0,
                            t,
                        ))
                        .child(kit::skeleton(
                            &format!("sk-song-s-{i}"),
                            sw.min(max_bar),
                            10.0,
                            4.0,
                            t,
                        )),
                ),
        );
    }

    let gap = 16.0;
    let count = if w < 460.0 {
        2
    } else if w < 720.0 {
        3
    } else {
        4
    };
    let card_side = ((w - gap * (count as f32 - 1.0)) / count as f32)
        .floor()
        .clamp(110.0, 168.0);
    let mut album_cards = row().key("sk-albums").w_full().gap(gap);
    for i in 0..count {
        album_cards = album_cards.child(
            col()
                .key(format!("sk-alb-{i}"))
                .w(card_side)
                .gap(8.0)
                .child(kit::skeleton(
                    &format!("sk-alb-art-{i}"),
                    card_side,
                    card_side,
                    8.0,
                    t,
                ))
                .child(kit::skeleton(
                    &format!("sk-alb-t-{i}"),
                    (card_side * 0.78).max(60.0),
                    13.0,
                    4.0,
                    t,
                ))
                .child(kit::skeleton(
                    &format!("sk-alb-s-{i}"),
                    (card_side * 0.52).max(48.0),
                    10.0,
                    4.0,
                    t,
                )),
        );
    }

    let art = s.artist_preview.as_ref();
    let header = Header {
        picture: s.art.get(art),
        request: None,
        pending: true,
        width: column_w,
        left: pad,
        right: trail,
        height: h,
        stacked: false,
        square: false,
        square_only: false,
        wash: false,
        tint: page_tint(s.art.palette(art).bg, t.dark),
    };
    let artist = Artist {
        id: id.into(),
        ..Artist::default()
    };
    let mut hero = hero_frame(s, &artist, header, t);
    if header.picture.is_none() {
        hero = hero.child(kit::pin_fill(kit::skeleton("sk-hero", column_w, h, 0.0, t)));
    }
    let sections = col()
        .key("artist-loading")
        .w_full()
        .pt(26.0)
        .pl(pad)
        .pr(trail)
        .gap(28.0)
        .child(
            col()
                .w_full()
                .gap(12.0)
                .child(kit::skeleton("sk-songs-hd", 140.0, 22.0, 6.0, t))
                .child(song_rows),
        )
        .child(
            col()
                .w_full()
                .gap(12.0)
                .child(kit::skeleton("sk-albums-hd", 120.0, 22.0, 6.0, t))
                .child(album_cards),
        );
    with_hero(header, hero, sections, t)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn motion_target_prefers_catalog_id_and_skips_library_only_ids() {
        let library = Artist {
            id: "r.42".into(),
            catalog_id: Some("5468295".into()),
            ..Artist::default()
        };
        assert_eq!(
            motion_target(&library),
            Some(lyra_core::MotionTarget::Artist("5468295".into()))
        );
        let catalog = Artist {
            id: "5468295".into(),
            ..Artist::default()
        };
        assert_eq!(
            motion_target(&catalog),
            Some(lyra_core::MotionTarget::Artist("5468295".into()))
        );
        let library_only = Artist {
            id: "r.42".into(),
            ..Artist::default()
        };
        assert_eq!(motion_target(&library_only), None);
    }

    fn sample_artist() -> Lyra {
        let mut app = Lyra::new(
            crate::backend::Backend::mock(),
            crate::app::Saved::default(),
        );
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));
        app
    }

    #[test]
    fn banner_resolution_covers_the_height_at_both_scales() {
        let mut app = sample_artist();
        let mut artist = app.artists["artist-2"].ready().unwrap().clone();
        let banner = artist.banner.as_mut().unwrap();
        banner.width = 4320;
        banner.height = 1080;
        let banner = banner.clone();
        for scale in [1.0, 2.0] {
            let t = Theme::resolve(true, scale, Default::default());
            let header = Header::new(&app, &artist, 270.0, 32.0, 1138.0, t);
            let side = header.request.expect("upgrade the preview");
            let (w, h) = crate::art::artist_size(&banner, side);
            assert_eq!(w, 4 * h);
            assert!(
                h >= (header.height * scale).min(1080.0) as u32,
                "{scale}x: {w}x{h}"
            );
            if scale == 1.0 {
                app.want_artist_picture(&banner, side);
            }
        }
    }

    #[test]
    fn long_artist_names_wrap_above_the_metadata() {
        for (width, name) in [
            (1000.0, "The Smashing Pumpkins"),
            (640.0, "The Smashing Pumpkins"),
        ] {
            let mut app = sample_artist();
            let Some(Load::Ready(artist)) = app.artists.get_mut("artist-2") else {
                unreachable!()
            };
            artist.name = name.into();
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, 800.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let [_, y, _, h] = rt.presented("artist-identity").unwrap().0;
            let hero = rt.presented("artist-hero").unwrap().0;
            assert!(h >= 2.0 * HERO_NAME_NARROW.line_height, "{width}: {h}");
            assert!(y > hero[3] * 0.6 && y + h < hero[3]);
            let fade = rt.presented("artist-hero-scrim").unwrap().0;
            assert!((fade[1] + fade[3] - y).abs() < 1.0);
        }
    }

    fn pending_banner(app: &mut Lyra) -> Artist {
        let Some(Load::Ready(mut artist)) = app.artists.insert("artist-2".into(), Load::Loading)
        else {
            panic!("expected mock artist");
        };
        let banner = artist.banner.as_mut().unwrap();
        banner.url_template = "mock://art/902/{w}x{h}".into();
        artist
    }

    fn finish_banner(app: &mut Lyra, banner: &lyra_core::Artwork) {
        use crate::art::{LARGE, artist_key};
        let key = artist_key(banner);
        let decoded = crate::art::fetch(
            &app.be,
            &key,
            &banner.url_for_size(600, 300),
            LARGE,
            false,
            false,
        );
        app.art.finish(key, LARGE, decoded);
    }

    #[test]
    fn first_banner_keeps_the_loading_height_and_inline_actions() {
        let mut app = sample_artist();
        let artist = pending_banner(&mut app);
        let banner = artist.banner.clone().unwrap();
        app.want_art(artist.artwork.as_ref(), crate::art::LARGE);
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        settle_artist_nav(&mut rt);
        let loading_height = rt.presented("sk-hero").unwrap().0[3];
        rt.update(|s, _| {
            assert!(
                s.art
                    .claim(&crate::art::artist_key(&banner), crate::art::LARGE)
            );
            s.artists.insert(artist.id.clone(), Load::Ready(artist));
        });
        settle_artist_nav(&mut rt);
        let hero = rt.presented("artist-hero").unwrap().0;
        let play = rt.presented("artist-play").unwrap().0;
        assert_eq!(hero[3], loading_height);
        assert!(play[0] > 1000.0);
        assert!(rt.find("artist-photo").is_none());
        assert!(rt.find("artist-preview").is_some(), "cached avatar wash");
        rt.update(|s, _| finish_banner(s, &banner));
        settle_artist_nav(&mut rt);
        assert!(rt.find("artist-photo").is_some());
        assert_eq!(rt.presented("artist-hero").unwrap().0, hero);
        assert_eq!(rt.presented("artist-play").unwrap().0, play);

        for panel in [crate::app::Panel::Lyrics, crate::app::Panel::None] {
            rt.update(|s, tx| {
                s.panel = panel;
                tx.animated();
            });
            for _ in 0..8 {
                rt.frame(0.06);
                assert_eq!(
                    rt.presented("artist-hero-art").unwrap().0,
                    [158.0, 0.0, 1282.0, 556.0]
                );
                assert_eq!(
                    rt.presented("artist-bleed").unwrap().0,
                    [0.0, 0.0, 242.0, 556.0]
                );
            }
        }
    }

    #[test]
    fn banner_retry_keeps_the_portrait_until_the_image_arrives() {
        use crate::art::{LARGE, artist_key};
        let mut app = sample_artist();
        let artist = pending_banner(&mut app);
        let banner = artist.banner.as_ref().unwrap();
        let key = artist_key(banner);
        fn header<'a>(app: &'a Lyra, artist: &Artist) -> Header<'a> {
            let t = Theme::resolve(true, 1.0, Default::default());
            Header::new(app, artist, 270.0, 32.0, 1138.0, t)
        }
        assert!(!header(&app, &artist).square);
        assert!(app.art.claim(&key, LARGE));
        assert!(!header(&app, &artist).square);
        for _ in 0..2 {
            app.art.finish(key.clone(), LARGE, None);
            let portrait = header(&app, &artist);
            assert!(portrait.square && portrait.request.is_none());
            let height = portrait.height;
            assert_eq!(height, 524.0);
            assert!(portrait.stacked);
            app.art.expire_missing(&key, LARGE);
            assert_eq!(header(&app, &artist).request, Some(LARGE));
            assert!(app.art.claim(&key, LARGE));
            assert!(header(&app, &artist).square);
            assert_eq!(header(&app, &artist).height, height);
        }
        finish_banner(&mut app, banner);
        assert!(!header(&app, &artist).square);
        assert_eq!(header(&app, &artist).picture.unwrap().px.size(), (600, 300));
        assert!(!app.art.claim(&key, LARGE));
    }

    fn artist_scene(name: &str) -> Lyra {
        let mut app = Lyra::new(
            crate::backend::Backend::mock(),
            crate::app::Saved::default(),
        );
        app.sync = true;
        crate::scenes::SCENES
            .iter()
            .find(|(scene, _)| *scene == name)
            .unwrap()
            .1(&mut app);
        app
    }

    #[test]
    fn portrait_tracks_the_inspector_and_reverses_from_its_visible_frame() {
        use crate::app::{Panel, PlaybarStyle};
        for (width, panel, reduced) in [
            (560.0, Panel::Lyrics, false),
            (640.0, Panel::Queue, false),
            (760.0, Panel::Lyrics, false),
            (1000.0, Panel::Queue, true),
            (1440.0, Panel::Lyrics, false),
        ] {
            let mut app = artist_scene("artist-square");
            app.reduce_motion = reduced;
            app.playbar_style = PlaybarStyle::MacOs;
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, 800.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let photo = |rt: &rune::Runtime<Lyra>| rt.presented("artist-hero-art").unwrap().0;
            let closed = photo(&rt);
            let change = |rt: &mut rune::Runtime<Lyra>, panel| {
                rt.update(|s, tx| {
                    tx.animated();
                    s.panel = panel;
                });
                rt.frame(0.0);
            };
            change(&mut rt, panel);
            if !reduced {
                rt.frame(0.09);
                let mid = photo(&rt);
                let closed_right = closed[0] + closed[2];
                let mid_right = mid[0] + mid[2];
                assert!(
                    mid_right < closed_right - 1.0,
                    "hero did not contract beside inspector at {width}: {mid:?} vs {closed:?}"
                );
                let panel_x = rt.presented("inspector").unwrap().0[0];
                assert!(
                    mid_right <= panel_x + 1.0,
                    "hero crossed inspector at {width}: {mid:?} vs {panel_x}"
                );
                change(&mut rt, Panel::None);
                let rev = photo(&rt);
                assert!(
                    (rev[0] - mid[0]).abs() < 1.0 && ((rev[0] + rev[2]) - mid_right).abs() < 1.0,
                    "jump on reversal at {width}: {mid:?} -> {rev:?}"
                );
                rt.frame(0.06);
                let returning = photo(&rt);
                if let Some((inspector, _)) = rt.presented("inspector") {
                    assert!(
                        returning[0] + returning[2] <= inspector[0] + 1.0,
                        "hero crossed closing inspector at {width}: {returning:?} vs {inspector:?}"
                    );
                }
                change(&mut rt, panel);
            }
            let start = photo(&rt);
            settle_artist_nav(&mut rt);
            let open = photo(&rt);
            let inspector = rt.presented("inspector").unwrap().0;
            let open_right = open[0] + open[2];
            let open_center = open[0] + open[2] * 0.5;
            assert!(
                open_right <= inspector[0] + 0.5 && open[2] >= 250.0,
                "hero overlapped inspector at {width}: {open:?}, {inspector:?}"
            );
            assert!(
                open_center < inspector[0] - 80.0,
                "hero focal center too close to inspector at {width}: center={open_center}, inspector={inspector:?}"
            );
            assert_eq!(rt.presented("artist-media").unwrap().0[2], width);
            if reduced {
                assert_eq!(start, open);
            } else {
                assert!(start[0] + start[2] > open_right + 1.0);
            }
            change(&mut rt, Panel::None);
            if reduced {
                rt.frame(0.04);
                assert_eq!(photo(&rt), closed);
                assert!(
                    rt.presented("inspector")
                        .is_none_or(|(_, opacity)| opacity < 0.01),
                    "departing inspector obscures the restored portrait"
                );
            }
            settle_artist_nav(&mut rt);
            assert_eq!(photo(&rt), closed);
        }
    }

    #[test]
    fn closing_a_panel_keeps_the_blurred_backdrop_full_width() {
        use crate::app::Panel;
        for (width, height, panel) in [
            (1440.0, 900.0, Panel::Lyrics),
            (1440.0, 900.0, Panel::Queue),
            (640.0, 700.0, Panel::Lyrics),
            (640.0, 700.0, Panel::Queue),
        ] {
            let mut app = artist_scene("artist-square");
            app.panel = panel;
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, height), rune::Env::default());
            settle_artist_nav(&mut rt);
            let hero_h = rt.presented("artist-hero").unwrap().0[3];
            rt.update(|s, tx| {
                tx.animated();
                s.panel = Panel::None;
            });
            rt.frame(0.0);
            for step in 0..6 {
                rt.frame(0.06);
                let bleed = rt
                    .presented("artist-bleed")
                    .unwrap_or_else(|| panic!("bleed missing mid-close at {width} step {step}"))
                    .0;
                assert_eq!(
                    bleed,
                    [0.0, 0.0, width, hero_h],
                    "backdrop narrowed mid-close at {width} panel {panel:?} step {step}"
                );
            }
        }
    }

    #[test]
    fn artist_back_flies_only_when_the_card_matches_the_displayed_banner() {
        let card = "card-artist-peers-similar-artist-2";
        for (mut app, different) in [
            (artist_scene("artist-card"), true),
            (artist_scene("artist-card"), false),
            (failed_banner_card(), false),
        ] {
            if different {
                let artist = pending_banner(&mut app);
                finish_banner(&mut app, artist.banner.as_ref().unwrap());
                app.artists.insert(artist.id.clone(), Load::Ready(artist));
            }
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let rest = artist_card_art_rect(&rt, card);
            rt.click(card);
            settle_artist_nav(&mut rt);
            assert!(rt.find("artist-photo").is_some());
            rt.click("back");
            assert_eq!(
                rt.matched_handovers().is_empty(),
                different,
                "different={different}"
            );
            rt.frame(0.06);
            let width = artist_card_art_rect(&rt, card)[2];
            if different {
                assert!((width - rest[2]).abs() < 1.0, "enlarged avatar: {width}");
            } else {
                assert!(width > rest[2] + 20.0, "same artwork should fly: {width}");
            }
            settle_artist_nav(&mut rt);
            assert_eq!(artist_card_art_rect(&rt, card), rest);
        }
    }

    #[test]
    fn portrait_return_uses_clean_fade_while_the_header_still_scrolls() {
        let card = "card-artist-peers-similar-artist-2";
        for (scroll, visible) in [(250.0, true), (358.0, false), (370.0, false)] {
            let mut app = portrait_card();
            app.panel = crate::app::Panel::Lyrics;
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (560.0, 520.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let rest = artist_card_art_rect(&rt, card);
            rt.click(card);
            settle_artist_nav(&mut rt);
            let bottom = |key: &str, rt: &rune::Runtime<Lyra>| {
                let [_, y, _, h] = rt.presented(key).unwrap().0;
                y + h
            };
            assert_eq!(bottom("artist-hero-art", &rt), 358.0);
            assert_eq!(bottom("artist-hero", &rt), 358.0);
            scroll_artist_wheel(&mut rt, (200.0, 300.0), -scroll / 4.0, 4);
            assert!((rt.state.current_scroll_y() - f64::from(scroll)).abs() < 0.01);
            assert_eq!(bottom("artist-hero-art", &rt) > 0.0, visible);
            assert!(bottom("artist-photo", &rt) > 0.0);
            assert_eq!(rt.state.artist_scroll.pill.get(), 1.0);
            rt.click("back");
            assert!(
                !rt.matched_handovers().iter().any(|h| h.to.contains(card)),
                "square-only return must use the clean fade (scroll={scroll})"
            );
            rt.frame(0.05);
            let moving = artist_card_art_rect(&rt, card);
            assert!(
                (moving[2] - rest[2]).abs() < 1.0,
                "returning square card jumped at scroll={scroll}: {moving:?}"
            );
            settle_artist_nav(&mut rt);
            assert_eq!(artist_card_art_rect(&rt, card), rest);
        }
    }

    fn portrait_card() -> Lyra {
        let mut app = artist_scene("artist-card");
        let Some(Load::Ready(artist)) = app.artists.get_mut("artist-2") else {
            panic!("missing artist")
        };
        artist.banner = None;
        app
    }

    fn failed_banner_card() -> Lyra {
        let mut app = artist_scene("artist-card");
        let artist = pending_banner(&mut app);
        let key = crate::art::artist_key(artist.banner.as_ref().unwrap());
        app.art.finish(key, crate::art::LARGE, None);
        app.artists.insert(artist.id.clone(), Load::Ready(artist));
        app
    }

    #[test]
    fn portrait_return_fades_a_stale_card_without_a_banner() {
        check_card_history(portrait_card(), true);
    }

    #[test]
    fn portrait_return_fades_a_stale_card_after_banner_failure() {
        check_card_history(failed_banner_card(), true);
    }

    #[test]
    fn portrait_return_uses_clean_fade_through_back_and_forward() {
        check_card_history(portrait_card(), false);
    }

    #[test]
    fn artist_return_remembers_the_original_card_after_visiting_an_album() {
        check_card_history(artist_scene("artist-card"), true);
    }

    fn check_card_history(mut app: Lyra, stale: bool) {
        let Some(Load::Ready(peers)) = app.artists.get_mut("peers") else {
            panic!("missing artist shelf")
        };
        let origin = &mut peers.similar_artists[1].artwork;
        if stale {
            *origin = lyra_core::mock::album(3).artwork;
        }
        let original = origin.clone();
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        settle_artist_nav(&mut rt);
        let card = "card-artist-peers-similar-artist-2";
        let rest = artist_card_art_rect(&rt, card);
        rt.click(card);
        settle_artist_nav(&mut rt);
        rt.click("latest-vertical");
        settle_artist_nav(&mut rt);
        assert!(matches!(rt.state.page, Page::Album(_)));
        rt.click("back");
        settle_artist_nav(&mut rt);
        for visit in 0..2 {
            assert_eq!(rt.state.artist_preview, original);
            assert!(rt.find("artist-photo").is_some());
            rt.click("back");
            assert!(rt.matched_handovers().iter().all(|h| !h.to.contains(card)));
            rt.frame(0.05);
            let width = artist_card_art_rect(&rt, card)[2];
            assert!((width - rest[2]).abs() < 1.0, "return width {width}");
            settle_artist_nav(&mut rt);
            assert_eq!(artist_card_art_rect(&rt, card), rest);
            if visit == 0 {
                rt.click("forward");
                settle_artist_nav(&mut rt);
            }
        }
    }

    #[test]
    fn square_only_return_fades_cleanly_at_1440_and_2000() {
        let card = "card-artist-peers-similar-artist-2";
        for width in [1440.0, 2000.0] {
            let app = portrait_card();
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, 1000.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let rest = artist_card_art_rect(&rt, card);
            rt.click(card);
            settle_artist_nav(&mut rt);
            rt.click("back");
            assert!(
                rt.matched_handovers().is_empty(),
                "square-only Back must fade cleanly at {width}"
            );
            for _ in 0..4 {
                rt.frame(0.05);
                let moving = artist_card_art_rect(&rt, card);
                assert!(
                    (moving[2] - rest[2]).abs() < 1.0,
                    "square-only card jumped at {width}: {moving:?} vs {rest:?}"
                );
            }
            settle_artist_nav(&mut rt);
            assert_eq!(artist_card_art_rect(&rt, card), rest);
        }
    }

    #[test]
    fn card_flight_keeps_one_target_while_the_banner_loads() {
        let mut app = artist_scene("artist-card");
        let artist = pending_banner(&mut app);
        let banner = artist.banner.clone().unwrap();
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        settle_artist_nav(&mut rt);
        let card = "card-artist-peers-similar-artist-2";
        let start = artist_card_art_rect(&rt, card);
        rt.click(card);
        rt.frame(0.05);
        let flying = rt
            .presented("artist-hero-art")
            .expect("flight before metadata")
            .0;
        assert!(flying[2] > start[2] && flying[2] < 1282.0);
        rt.update(|s, _| {
            assert!(
                s.art
                    .claim(&crate::art::artist_key(&banner), crate::art::LARGE)
            );
            s.artists.insert(artist.id.clone(), Load::Ready(artist));
        });
        rt.frame(0.0);
        let continued = rt.presented("artist-hero-art").unwrap().0;
        assert!(
            (continued[2] - flying[2]).abs() < 1.0,
            "{flying:?} -> {continued:?}"
        );
        settle_artist_nav(&mut rt);
        let landed = rt.presented("artist-hero-art").unwrap().0;
        assert_eq!(landed, [158.0, 0.0, 1282.0, 556.0]);
        rt.update(|s, _| finish_banner(s, &banner));
        settle_artist_nav(&mut rt);
        assert_eq!(rt.presented("artist-hero-art").unwrap().0, landed);
    }

    #[test]
    fn back_from_latest_release_fades_in_the_artist() {
        let app = artist_scene("artist-card");
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        settle_artist_nav(&mut rt);
        rt.click("card-artist-peers-similar-artist-2");
        settle_artist_nav(&mut rt);
        rt.click("latest-vertical");
        settle_artist_nav(&mut rt);
        assert!(matches!(rt.state.page, Page::Album(_)));
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.04);
        assert_eq!(rt.state.page, Page::Artist("artist-2".into()));
        assert!(rt.presented("artist-hero").unwrap().1 < 0.99);
        settle_artist_nav(&mut rt);
        assert_eq!(rt.presented("artist-hero").unwrap().1, 1.0);
    }

    #[test]
    fn artist_pill_stays_beside_the_inspector() {
        use crate::app::Panel;
        for width in [640.0, 560.0] {
            for panel in [Panel::Lyrics, Panel::Queue] {
                let mut app = sample_artist();
                app.panel = panel;
                let mut rt =
                    rune::Runtime::new(app, crate::ui::view, (width, 700.0), rune::Env::default());
                settle_artist_nav(&mut rt);
                scroll_artist_wheel(&mut rt, (215.0, 300.0), -25.0, 20);
                let (pill, opacity) = rt.presented("artist-pill").expect("visible artist pill");
                let inspector = rt.presented("inspector").unwrap().0;
                assert!(opacity > 0.99);
                assert!(
                    pill[0] + pill[2] < inspector[0],
                    "{width}: {pill:?} {inspector:?}"
                );
            }
        }
    }

    #[test]
    fn caption_contrast_holds_for_the_brightest_and_darkest_photos() {
        for dark in [true, false] {
            let ink = if dark {
                Color::WHITE
            } else {
                Color::srgb(0x1d1d1f)
            };
            for bg in [Color::WHITE, Color::BLACK] {
                let tint = page_tint(bg, dark);
                for photo in [Color::WHITE, Color::BLACK] {
                    let under_caption = photo.mix(tint, CAPTION_COVERAGE);
                    assert!(theme::contrast_ratio(ink, under_caption) >= 4.5);
                }
            }
        }
    }

    #[test]
    fn artist_play_labels_clear_aa_contrast_at_rest_and_on_hover_in_both_themes() {
        use crate::theme::Accent;

        let mut accents = Accent::OPTIONS
            .iter()
            .map(|(accent, _)| *accent)
            .collect::<Vec<_>>();
        accents.extend([
            Accent::Custom(0xFFFF00),
            Accent::Custom(0x00FFFF),
            Accent::Custom(0xFFFFFF),
            Accent::Custom(0x000000),
            Accent::Custom(0x22C55E),
            Accent::Custom(0x707070),
            Accent::Custom(0xFF2D55),
        ]);
        for dark in [true, false] {
            for accent in &accents {
                let t = Theme::resolve(dark, 1.0, *accent);
                let (fill, ink) = play_colors(t.accent);
                assert_eq!(ink, Color::WHITE);
                if *accent != Accent::Red {
                    assert_eq!(fill, t.accent, "{accent:?} dark={dark}");
                }
                for (state, alpha) in [
                    ("rest", 0.0),
                    ("hover", PLAY_HOVER_ALPHA),
                    ("press", PLAY_PRESS_ALPHA),
                ] {
                    let ratio = theme::contrast_ratio(ink, fill.mix(Color::BLACK, alpha));
                    assert!(ratio >= 4.5, "{accent:?} dark={dark} {state}: {ratio:.2}");
                }
                if *accent == Accent::Red {
                    assert!(theme::contrast_ratio(ink, fill) <= 4.55);
                }
            }
        }
    }

    #[test]
    fn square_only_artist_hero_frames_all_widths_and_requests_high_res_avatar() {
        // The real Akon (2048 square) and Florence (1200 square) photos keep
        // Florence's hair below the top edge and Akon's face in frame at every
        // width. Wide banners keep the 0.8.1 anchor at the same widths.
        let fl_hair_top = 0.105;
        let akon_face_top = 0.27;
        let akon_face_bottom = 0.35;
        for (full_width, hero_h) in [
            (1440.0, 556.0),
            (1920.0, 556.0),
            (2560.0, 556.0),
            (3440.0, 556.0),
        ] {
            let scaled_h = full_width - 158.0;
            let stage_w = square_stage(full_width - 158.0, hero_h);
            let lift = crop_lift(stage_w, hero_h, true);
            let start = lift / stage_w;
            let end = start + hero_h / stage_w;
            assert!(
                start <= 0.095,
                "{full_width}: Florence's hair clips (start {start:.3})"
            );
            assert!(
                end >= akon_face_bottom,
                "{full_width}: Akon's face clips (end {end:.3})"
            );
            assert!(
                (akon_face_top - start) * stage_w <= hero_h * 0.60,
                "{full_width}: Akon's face sits under the caption"
            );
            assert!(
                (fl_hair_top - start) * stage_w >= 12.0,
                "{full_width}: Florence's hair headroom is too tight"
            );
            let banner_excess = scaled_h - hero_h;
            assert!(
                (crop_lift(scaled_h, hero_h, false) - banner_excess * 0.06).abs() < 0.01,
                "{full_width}: banner lift changed from 0.8.1"
            );
        }

        let mut app = artist_scene("artist-square");
        let Some(Load::Ready(artist)) = app.artists.get_mut("artist-2") else {
            panic!("missing square artist");
        };
        let avatar = artist.artwork.as_mut().expect("avatar");
        avatar.width = 2048;
        avatar.height = 2048;
        let avatar = avatar.clone();
        let preview = crate::art::fetch(
            &app.be,
            &avatar.url_template,
            &avatar.url(crate::art::LARGE),
            crate::art::LARGE,
            false,
            false,
        );
        app.art
            .finish(avatar.url_template.clone(), crate::art::LARGE, preview);

        for (width, height, hero_h, solid) in [
            (1440.0, 900.0, 556.0, false),
            (1920.0, 1080.0, 556.0, false),
            (2000.0, 1200.0, 556.0, false),
            (2560.0, 1440.0, 556.0, false),
            (3440.0, 1440.0, 556.0, false),
            (3440.0, 1440.0, 556.0, true),
            (640.0, 700.0, 358.0, false),
        ] {
            let mut scene = artist_scene("artist-square");
            scene.reduce_transparency = solid;
            let mut rt = rune::Runtime::new(
                scene,
                crate::ui::view,
                (width, height),
                rune::Env::default(),
            );
            settle_artist_nav(&mut rt);
            let hero = rt.presented("artist-hero").unwrap().0;
            let media = rt.presented("artist-media").unwrap().0;
            let bleed = rt.presented("artist-bleed").map(|(rect, _)| rect);
            let stage = rt.presented("artist-hero-art").unwrap().0;
            let crop = rt.presented("artist-crop").unwrap().0;
            let full_stage = width - if width > 740.0 { 158.0 } else { 0.0 };
            let expected_stage = square_stage(full_stage, hero_h);
            assert_eq!(hero, [0.0, 0.0, width, hero_h], "hero at {width}");
            assert_eq!(media, [0.0, 0.0, width, hero_h], "media at {width}");
            assert_eq!(
                bleed,
                (!solid).then_some([0.0, 0.0, width, hero_h]),
                "bleed at {width}"
            );
            assert!(
                (stage[2] - expected_stage).abs() < 0.6,
                "stage width at {width}: {stage:?} expected {expected_stage}"
            );
            let expected_x = if width > 740.0 {
                158.0 + (full_stage - expected_stage) * 0.5
            } else {
                (width - expected_stage) * 0.5
            };
            assert!(
                (stage[0] - expected_x).abs() < 0.6,
                "stage x at {width}: {stage:?} expected {expected_x}"
            );
            assert_eq!(crop[2], stage[2], "crop width must match stage at {width}");
            let lift = -crop[1];
            assert!(
                (lift / stage[2] - SQUARE_TOP).abs() < 0.002,
                "square top band at {width}: crop {crop:?}"
            );
            assert!((crop[1] + crop[3] - hero_h).abs() < 0.6);
            if width == 3440.0 {
                let mask = rt
                    .layer_masks()
                    .iter()
                    .find(|mask| mask.box_rect == stage)
                    .expect("square stage edge fade");
                assert!(
                    mask.stop_count == 4
                        && mask.stops[1][0] >= 0.2
                        && (mask.stops[1][0] + mask.stops[2][0] - 1.0).abs() < 0.001,
                    "solid={solid}: {:?}",
                    mask.stops
                );
            }
            if width >= 1000.0 {
                let identity = rt.presented("artist-identity").unwrap().0;
                let play = rt.presented("artist-play").unwrap().0;
                assert!(
                    play[0] > identity[0] + identity[2],
                    "desktop square hero keeps inline Play beside title at {width}: id={identity:?} play={play:?}"
                );
            }
        }

        // High-res upgrade request: 2048x2048 square avatar on 2000px@1x must not stay stuck at 600px.
        let t = Theme::resolve(true, 1.0, Default::default());
        let artist = app.artists["artist-2"].ready().unwrap();
        let header = Header::new(&app, artist, 270.0, 32.0, 1698.0, t);
        let req_side = header
            .request
            .expect("square-only hero at 2000px must request higher resolution than 600px");
        let (req_w, req_h) = crate::art::artist_size(&avatar, req_side);
        assert_eq!((req_w, req_h), (2048, 2048));
    }

    #[test]
    fn small_cached_square_thumbnail_shows_the_wash_while_upgrading() {
        let mut app = artist_scene("artist-square");
        app.art = crate::art::ArtCache::default();
        let Some(Load::Ready(artist)) = app.artists.get_mut("artist-2") else {
            panic!("missing square artist");
        };
        let avatar = artist.artwork.clone().expect("avatar");
        let thumb = crate::art::fetch(
            &app.be,
            &avatar.url_template,
            &avatar.url(crate::art::SMALL),
            crate::art::SMALL,
            false,
            false,
        );
        app.art
            .finish(avatar.url_template.clone(), crate::art::SMALL, thumb);
        let t = Theme::resolve(true, 1.0, Default::default());
        let mut artist = app.artists["artist-2"].ready().unwrap().clone();
        let header = Header::new(&app, &artist, 0.0, 32.0, 608.0, t);
        assert!(header.wash, "small preview must use the wash");
        let side = header.request.expect("larger photo requested");

        app.art.finish(crate::art::artist_key(&avatar), side, None);
        let header = Header::new(&app, &artist, 0.0, 32.0, 608.0, t);
        assert!(
            !header.wash,
            "show the best available photo after a failure"
        );

        app.art.clear_missing();
        let native = artist.artwork.as_mut().unwrap();
        native.width = crate::art::SMALL;
        native.height = crate::art::SMALL;
        let header = Header::new(&app, &artist, 0.0, 32.0, 608.0, t);
        assert!(header.picture.is_some() && header.request.is_none());
        assert!(!header.wash, "a native 360px photo is the finished hero");
    }

    #[test]
    fn artist_play_buttons_follow_active_theme_accent_across_modes_and_colors() {
        use crate::app::Appearance;
        use crate::theme::Accent;

        fn to_srgb_u8(c: Color) -> [u8; 3] {
            let enc = |v: f32| {
                let v = v.clamp(0.0, 1.0);
                let s = if v <= 0.003_130_8 {
                    12.92 * v
                } else {
                    1.055 * v.powf(1.0 / 2.4) - 0.055
                };
                (s.clamp(0.0, 1.0) * 255.0).round() as u8
            };
            [enc(c.r), enc(c.g), enc(c.b)]
        }

        fn assert_fill(rt: &mut rune::Runtime<Lyra>, key: &str, expected: [u8; 3]) {
            let px = rt.capture_subtree_pixels(key).expect(key);
            let (_, _, rgba) = px.to_rgba().expect("Play pixels");
            let close = |rgb: [u8; 3], target: [u8; 3]| {
                rgb[0].abs_diff(target[0]) <= 4
                    && rgb[1].abs_diff(target[1]) <= 4
                    && rgb[2].abs_diff(target[2]) <= 4
            };
            let mut opaque = 0usize;
            let mut matched = 0usize;
            let mut hardcoded_red = 0usize;
            let mut white_ink = false;
            for chunk in rgba.as_chunks::<4>().0 {
                if chunk[3] < 240 {
                    continue;
                }
                opaque += 1;
                let rgb = [chunk[0], chunk[1], chunk[2]];
                white_ink |= close(rgb, [255; 3]);
                if close(rgb, expected) {
                    matched += 1;
                }
                if close(rgb, [0xd8, 0x18, 0x3c]) {
                    hardcoded_red += 1;
                }
            }
            assert!(
                opaque > 100 && matched * 100 / opaque >= 40,
                "{key} should render {expected:?} (matched {matched}/{opaque})"
            );
            assert_eq!(hardcoded_red, 0, "{key} painted hardcoded #D8183C");
            assert!(white_ink, "{key} should render white ink");
        }

        for (appearance, accent) in [
            (Appearance::Dark, Accent::Purple),
            (Appearance::Light, Accent::Purple),
            (Appearance::Dark, Accent::Green),
            (Appearance::Light, Accent::Custom(0xFFFF00)),
            (Appearance::Dark, Accent::Red),
            (Appearance::Light, Accent::Red),
            (Appearance::Dark, Accent::Orange),
        ] {
            let dark = appearance == Appearance::Dark;
            let expected = match (accent, dark) {
                (Accent::Red, true) => [0xe3, 0x28, 0x40],
                (Accent::Red, false) => [0xe5, 0x23, 0x3d],
                _ => to_srgb_u8(Theme::resolve(dark, 1.0, accent).accent),
            };
            let mut app = artist_scene("artist-square");
            app.appearance = appearance;
            app.accent = accent;
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
            settle_artist_nav(&mut rt);

            assert_fill(&mut rt, "artist-play", expected);
            scroll_artist_wheel(&mut rt, (800.0, 320.0), -25.0, 28);
            assert!(rt.state.artist_scroll.pill.get() > 0.99);
            assert_fill(&mut rt, "artist-pill-play", expected);
        }
    }

    #[test]
    fn artist_scroll_moves_only_paint_and_the_pill_can_play() {
        let mut app = Lyra::new(
            crate::backend::Backend::mock(),
            crate::app::Saved::default(),
        );
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        rt.check_live_only(false);
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.artist_scroll.pill.get(), 0.0);
        let before = rt.present_view_commits();
        let rebuilds = rt.stats.rebuilds;
        for _ in 0..120 {
            rt.wheel_event(
                rune::WheelEvent::new(0.0, -4.0)
                    .at(800.0, 320.0)
                    .precise(true),
            );
            rt.frame(1.0 / 120.0);
        }
        assert_eq!(rt.present_view_commits(), before);
        assert_eq!(rt.stats.rebuilds, rebuilds);
        assert!(rt.state.artist_scroll.offset.get()[1] > 100.0);
        assert_eq!(rt.state.artist_scroll.caption.get(), 0.0);
        assert_eq!(rt.state.artist_scroll.pill.get(), 1.0);
        settle_artist_nav(&mut rt);
        assert!(!rt.frame(1.0 / 120.0));
        rt.click("artist-pill-play");
        assert!(rt.state.now.is_some());
    }

    #[test]
    fn artist_crop_and_caption_fit_the_window() {
        // The mock banner is 2:1. At desktop size it needs a small upward
        // shift. Narrower stages must crop horizontally inside their bounds.
        for (width, height, stage_x, hero_h, lift) in [
            (1440.0, 900.0, 158.0, 556.0, 5.1),
            (1000.0, 800.0, 158.0, 444.0, 0.0),
            (640.0, 700.0, 0.0, 358.0, 0.0),
        ] {
            let mut app = Lyra::new(
                crate::backend::Backend::mock(),
                crate::app::Saved::default(),
            );
            app.sync = true;
            app.boot();
            app.go(Page::Artist("artist-2".into()));
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, height), rune::Env::default());
            settle_artist_nav(&mut rt);
            let rect = |key: &str| rt.presented(key).unwrap().0;
            let hero = rect("artist-hero");
            let stage = rect("artist-hero-art");
            let crop = rect("artist-crop");
            assert_eq!(hero, [0.0, 0.0, width, hero_h]);
            assert_eq!(stage, [stage_x, 0.0, width - stage_x, hero_h]);
            assert_eq!(crop[2], stage[2]);
            assert!((crop[1] + lift).abs() < 0.6, "crop at {width}: {crop:?}");
            assert!((crop[1] + crop[3] - hero_h).abs() < 0.6);
            let [x, y, w, h] = rect("artist-identity");
            let play = rect("artist-play");
            let more = rect("artist-more");
            assert!(x >= stage_x && y > hero_h * 0.65 && y + h < hero_h);
            assert!(x + w < play[0] && play[1] >= y && play[1] < y + h);
            assert!(more[0] + more[2] <= width && more[1] == play[1]);
        }
    }

    #[test]
    fn compact_header_and_portrait_keep_actions_in_bounds() {
        for (scene, width) in [
            ("artist-square", 1440.0),
            ("artist-square", 640.0),
            ("artist-missing", 560.0),
            ("artist-missing", 640.0),
        ] {
            let mut app = artist_scene(scene);
            if scene == "artist-missing"
                && let Some(Load::Ready(artist)) = app.artists.get_mut("artist-2")
            {
                artist.name = "The Smashing Pumpkins".into();
            }
            let mut rt =
                rune::Runtime::new(app, crate::ui::view, (width, 700.0), rune::Env::default());
            settle_artist_nav(&mut rt);
            let hero = rt.presented("artist-hero").unwrap().0;
            assert_eq!(hero[2], width);
            if scene == "artist-missing" {
                assert!(hero[3] < 220.0 && rt.find("artist-photo").is_none());
                assert!(rt.presented("artist-identity").unwrap().0[1] >= TOP);
            } else {
                let stage_x = if width > 1120.0 { 158.0 } else { 0.0 };
                let [x, y, w, h] = rt.presented("artist-hero-art").unwrap().0;
                assert_eq!([x, y, w, h], [stage_x, 0.0, width - stage_x, hero[3]]);
            }
            for key in ["artist-play", "artist-shuffle", "artist-more"] {
                let [x, y, w, h] = rt.presented(key).unwrap().0;
                assert!(
                    x >= 0.0 && x + w <= width && y > TOP && y + h <= hero[3],
                    "{scene} {key}"
                );
            }
        }
    }

    #[test]
    fn reduced_motion_fades_the_caption_without_moving_the_photo() {
        let mut app = Lyra::new(
            crate::backend::Backend::mock(),
            crate::app::Saved::default(),
        );
        app.sync = true;
        app.boot();
        app.reduce_motion = true;
        app.go(Page::Artist("artist-2".into()));
        let mut rt =
            rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), rune::Env::default());
        settle_artist_nav(&mut rt);
        scroll_artist_wheel(&mut rt, (800.0, 320.0), -20.0, 10);
        let scroll = &rt.state.artist_scroll;
        assert!(scroll.caption.get() > 0.0 && scroll.caption.get() < 1.0);
        assert_eq!(scroll.offset.get(), [0.0, 0.0]);
        assert_eq!(scroll.scale.get(), 1.0);
        assert_eq!(scroll.photo.get(), 1.0);
        scroll_artist_wheel(&mut rt, (800.0, 320.0), -20.0, 15);
        assert_eq!(rt.state.artist_scroll.pill.get(), 1.0);
    }

    fn named(title: &str) -> Album {
        Album {
            id: title.into(),
            title: title.into(),
            ..Album::default()
        }
    }

    #[test]
    fn empty_sections_stay_hidden() {
        let artist = Artist {
            id: "1".into(),
            name: "N".into(),
            ..Artist::default()
        };
        assert!(visible_sections(&artist).is_empty());

        let singles = Artist {
            singles: vec![named("Robot Rock - Single")],
            ..artist.clone()
        };
        assert_eq!(visible_sections(&singles), ["Singles & EPs"]);

        let with_bio = Artist {
            bio: Some("A short note.".into()),
            ..singles
        };
        assert_eq!(visible_sections(&with_bio), ["Singles & EPs", "About"]);
    }

    #[test]
    fn studio_albums_skip_singles_and_compilations() {
        let artist = Artist {
            albums: vec![named("Discovery"), named("Single"), named("Hits")],
            singles: vec![named("Single")],
            compilations: vec![named("Hits")],
            ..Artist::default()
        };
        assert_eq!(
            studio_albums(&artist)
                .into_iter()
                .map(|album| album.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Discovery".to_string()]
        );
        assert_eq!(
            visible_sections(&artist),
            ["Albums", "Singles & EPs", "Compilations"]
        );
    }

    #[test]
    fn about_uses_formed_for_a_group_and_hides_a_blank_hometown() {
        let artist = Artist {
            name: "The Satellites".into(),
            is_group: true,
            born_or_formed: Some("2014".into()),
            origin: Some("  ".into()),
            genres: vec!["Pop".into(), "Music".into()],
            ..Artist::default()
        };
        assert_eq!(
            about_facts(&artist),
            vec![("Formed", "2014".into()), ("Genre", "Pop".into())]
        );
    }

    #[test]
    fn the_rich_mock_artist_shows_every_shelf() {
        use lyra_core::Catalog;
        let artist = lyra_core::mock::MockCatalog::default()
            .artist("artist-2")
            .unwrap();
        assert_eq!(
            visible_sections(&artist),
            [
                "Top Songs",
                "Latest Release",
                "Albums",
                "Singles & EPs",
                "Compilations",
                "Appears On",
                "Artist Playlists",
                "Music Videos",
                "Similar Artists",
                "About",
            ]
        );
    }

    #[test]
    fn artist_hero_places_more_button_inline_with_play_and_shuffle_and_feathers_banner() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("artist-hero-feather").is_some());
        let play_rect = rt.presented("artist-play").expect("artist-play").0;
        let shuffle_rect = rt.presented("artist-shuffle").expect("artist-shuffle").0;
        let more_rect = rt.presented("artist-more").expect("artist-more").0;
        assert!(
            (play_rect[1] - more_rect[1]).abs() < 1.0,
            "artist-more must sit inline beside Play/Shuffle, not on its own line: play={play_rect:?}, more={more_rect:?}"
        );
        assert!(
            more_rect[0] > shuffle_rect[0] + shuffle_rect[2],
            "artist-more should sit to the right of Shuffle: shuffle={shuffle_rect:?}, more={more_rect:?}"
        );
    }

    #[test]
    fn switching_top_songs_keeps_both_thumbnails_square() {
        use rune::{Env, Runtime};

        let mut rt = Runtime::new(
            sample_artist(),
            crate::ui::view,
            (1440.0, 1600.0),
            Env::default(),
        );
        rt.settle_all();
        rt.frame(0.0);
        let songs = &rt.state.artists["artist-2"].ready().unwrap().top_songs;
        let rows = [0, 1].map(|i| format!("row-{}-{i}", songs[i].id));
        let elements = rt.elements();
        let covers = rows.each_ref().map(|key| {
            let row = elements
                .iter()
                .find(|e| e.key.as_ref() == Some(key))
                .unwrap();
            elements
                .iter()
                .find(|e| {
                    e.path
                        .rsplit_once('/')
                        .is_some_and(|(parent, _)| parent == row.path)
                        && e.rect[2..] == [34.0, 34.0]
                })
                .expect("row thumbnail")
                .path
                .clone()
        });

        for i in [0, 1, 0] {
            rt.click(&rows[i]);
            for _ in 0..18 {
                rt.frame(1.0 / 60.0);
                for path in &covers {
                    let ([_, _, w, h], _) = rt.presented(path).expect("thumbnail stays mounted");
                    assert!(
                        (w - 34.0).abs() < 0.5 && (h - 34.0).abs() < 0.5,
                        "{path} stretched to {w}x{h}"
                    );
                }
            }
            assert_eq!(
                rt.state.now.as_ref().unwrap().id,
                rt.state.artists["artist-2"].ready().unwrap().top_songs[i].id
            );
        }
    }

    #[test]
    fn artist_top_songs_expands_fetches_more_plays_expanded_track_and_collapses() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 1600.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        // Collapsed preview shows compact 6-row slice beside Latest Release, with See All toggle.
        let initial_tracks = rt
            .state
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .clone();
        assert_eq!(initial_tracks.len(), 9);
        for (i, tr) in initial_tracks.iter().take(6).enumerate() {
            assert!(
                rt.find(&format!("row-{}-{i}", tr.id)).is_some(),
                "expected collapsed row {i}"
            );
        }
        assert!(
            rt.find(&format!("row-{}-6", initial_tracks[6].id))
                .is_none(),
            "collapsed view must cap at 6 rows on wide screen beside Latest Release"
        );
        assert!(rt.find("artist-top-songs-toggle").is_some());

        // Click "See All" toggle -> expands and fetches full 15 top songs via artist_top_songs.
        rt.click("artist-top-songs-toggle");
        rt.frame(0.2);

        assert_eq!(rt.state.expanded_shelf.as_deref(), Some(TOP_SONGS_SHELF));
        let expanded_tracks = rt
            .state
            .artists
            .get("artist-2")
            .and_then(Load::ready)
            .unwrap()
            .top_songs
            .clone();
        assert_eq!(expanded_tracks.len(), 15);
        for (i, tr) in expanded_tracks.iter().enumerate() {
            assert!(
                rt.find(&format!("row-{}-{i}", tr.id)).is_some(),
                "expected expanded row {i}"
            );
        }

        // Playing a newly fetched expanded track (index 12) plays and queues the full list.
        let target_idx = 12;
        let target_track = expanded_tracks[target_idx].clone();
        rt.click(&format!("row-{}-{target_idx}", target_track.id));
        rt.frame(0.3);
        assert_eq!(
            rt.state.now.as_ref().map(|t| t.id.as_str()),
            Some(target_track.id.as_str())
        );

        // Click "Show Less" -> collapses back cleanly to the compact preview.
        rt.click("artist-top-songs-toggle");
        rt.frame(0.4);
        assert_eq!(rt.state.expanded_shelf, None);
        assert!(
            rt.find(&format!("row-{}-5", expanded_tracks[5].id))
                .is_some()
        );
        assert!(
            rt.find(&format!("row-{}-6", expanded_tracks[6].id))
                .is_none()
        );
    }

    #[test]
    fn tiny_artist_hides_top_songs_expand_toggle() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.artists.insert(
            "artist-tiny".into(),
            Load::Ready(Artist {
                id: "artist-tiny".into(),
                name: "Tiny Duo".into(),
                top_songs: vec![
                    Track {
                        id: "t1".into(),
                        title: "First".into(),
                        artist: "Tiny Duo".into(),
                        ..Track::default()
                    },
                    Track {
                        id: "t2".into(),
                        title: "Second".into(),
                        artist: "Tiny Duo".into(),
                        ..Track::default()
                    },
                ],
                ..Artist::default()
            }),
        );
        app.go(Page::Artist("artist-tiny".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);

        assert!(rt.find("row-t1-0").is_some());
        assert!(rt.find("row-t2-1").is_some());
        assert!(
            rt.find("artist-top-songs-toggle").is_none(),
            "artists with fewer tracks than the collapsed preview must not show See All"
        );
    }

    #[test]
    fn latest_release_marks_an_explicit_album_in_both_layouts() {
        use rune::{Cx, Env, Runtime};

        fn cards(s: &Lyra, vertical: bool) -> El {
            let t = Theme::resolve(true, 1.0, s.accent);
            let clean = named("Discovery");
            let explicit = Album {
                explicit: true,
                ..clean.clone()
            };
            row()
                .gap(20.0)
                .items_start()
                .child(col().key("clean").w(400.0).child(latest_card(
                    s,
                    "artist-test",
                    &clean,
                    vertical,
                    t,
                )))
                .child(col().key("explicit").w(400.0).child(latest_card(
                    s,
                    "artist-test",
                    &explicit,
                    vertical,
                    t,
                )))
        }
        fn beside(s: &Lyra, _: &mut Cx<Lyra>) -> El {
            cards(s, true)
        }
        fn stacked(s: &Lyra, _: &mut Cx<Lyra>) -> El {
            cards(s, false)
        }

        let views: [fn(&Lyra, &mut Cx<Lyra>) -> El; 2] = [beside, stacked];
        for view in views {
            let app = Lyra::new(crate::backend::Backend::mock(), Default::default());
            let mut rt = Runtime::new(app, view, (900.0, 520.0), Env::default());
            rt.frame(0.0);
            let elements = rt.elements();
            let names: Vec<_> = elements
                .iter()
                .filter(|e| e.role == "button")
                .map(|e| e.accessible_name.as_deref().unwrap_or_default())
                .collect();
            let rated = format!("Discovery · {}", tr!("label.explicit"));
            assert_eq!(names, ["Discovery", rated.as_str()]);

            let badges: Vec<_> = elements
                .iter()
                .filter(|e| e.label.as_deref() == Some(tr!("label.explicit")))
                .map(|e| e.rect)
                .collect();
            assert_eq!(badges.len(), 1, "only the explicit album has a badge");
            let card = rt.presented("explicit").unwrap().0;
            assert!(badges[0][0] >= card[0] && badges[0][0] + badges[0][2] <= card[0] + card[2]);
        }
    }

    #[test]
    fn latest_release_artwork_flies_on_top_songs_expand_collapse_and_respects_reduced_motion() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 1600.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let latest_art_path = |rt: &Runtime<Lyra>, mode_key: &str| -> String {
            rt.elements()
                .into_iter()
                .find(|e| {
                    e.key.as_deref() == Some("art") && e.path.contains(mode_key) && !e.exiting
                })
                .unwrap_or_else(|| panic!("missing latest release artwork in {mode_key}"))
                .path
        };

        let vertical_rest = rt
            .presented(&latest_art_path(&rt, "latest-vertical"))
            .unwrap()
            .0;
        assert!((vertical_rest[2] - LATEST_W).abs() < 1.0);

        // Expand Top Songs: Latest Release cover flies from 208pt spotlight to 96pt card.
        rt.click("artist-top-songs-toggle");
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let horiz_mid = rt
            .presented(&latest_art_path(&rt, "latest-horizontal"))
            .unwrap()
            .0;
        assert!(
            horiz_mid[2] > 98.0 && horiz_mid[2] < LATEST_W - 2.0,
            "expected mid-flight latest release resize 208->96, got {horiz_mid:?}"
        );
        for _ in 0..50 {
            rt.frame(0.02);
        }
        let horiz_rest = rt
            .presented(&latest_art_path(&rt, "latest-horizontal"))
            .unwrap()
            .0;
        assert!((horiz_rest[2] - 96.0).abs() < 1.0);

        // Collapse Top Songs: cover flies back from 96pt to 208pt.
        rt.click("artist-top-songs-toggle");
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let vert_mid = rt
            .presented(&latest_art_path(&rt, "latest-vertical"))
            .unwrap()
            .0;
        assert!(
            vert_mid[2] > 98.0 && vert_mid[2] < LATEST_W - 2.0,
            "expected mid-flight latest release return 96->208, got {vert_mid:?}"
        );

        // Reduced motion skips the Latest Release flight.
        rt.update(|s, _| s.reduce_motion = true);
        for _ in 0..50 {
            rt.frame(0.02);
        }
        rt.click("artist-top-songs-toggle");
        rt.frame(0.02);
        let rm_horiz = rt
            .presented(&latest_art_path(&rt, "latest-horizontal"))
            .unwrap()
            .0;
        assert!(
            (rm_horiz[2] - 96.0).abs() < 1.0,
            "reduced motion must skip latest release flight: {rm_horiz:?}"
        );

        // Loading hero skeleton mounts cleanly with matched identity when artist is still loading.
        rt.update(|s, _| {
            s.reduce_motion = false;
            s.artists.insert("artist-pending".into(), Load::Loading);
            s.go_from(
                Page::Artist("artist-pending".into()),
                kit::matched_id("shelf-test", "artist-pending"),
            );
        });
        rt.frame(0.02);
        assert!(rt.find("sk-hero").is_some());
    }

    #[test]
    fn artist_hero_flight_keeps_scrim_text_and_buttons_above_art_and_play_works_mid_flight() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use lyra_core::{Item, SearchSuggestions};
        use rune::{Env, Runtime, TextEdit};

        // 1. Open the first visible Similar Artists card after scrolling down.
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let card_key = rt
            .elements()
            .into_iter()
            .find_map(|e| {
                let k = e.key?;
                (k.starts_with("card-artist-artist-2-similar-") && !e.exiting).then_some(k)
            })
            .expect("similar artist card on artist-2");
        let target_id = card_key
            .strip_prefix("card-artist-artist-2-similar-")
            .unwrap()
            .to_string();
        assert!(rt.state.now.is_none());
        let hero_width = rt.presented("artist-hero-art").unwrap().0[2];
        let top = rt.presented(&card_key).unwrap().0[1];
        scroll_artist_wheel(&mut rt, (820.0, 400.0), (540.0 - top) / 20.0, 20);
        rt.click(&card_key);
        assert_eq!(rt.state.page, Page::Artist(target_id.clone()));
        let target_name = rt
            .state
            .artists
            .get(&target_id)
            .and_then(Load::ready)
            .expect("target artist loaded")
            .name
            .clone();

        let rects_overlap = |a: [f32; 4], b: [f32; 4]| {
            a[0] < b[0] + b[2] && a[0] + a[2] > b[0] && a[1] < b[1] + b[3] && a[1] + a[3] > b[1]
        };

        let mut saw_mid_flight = false;
        let mut saw_mid_flight_overlap = false;
        let mut clicked_play_mid_flight = false;
        let mut elapsed = 0.0f64;
        while elapsed < 0.70 {
            rt.frame(0.02);
            elapsed += 0.02;
            let (art_rect, opacity) = rt.presented("artist-hero-art").expect("hero art");
            assert!(opacity > 0.99, "card dimmed at {elapsed}s to {opacity}");
            let mid_flight = art_rect[2] > 140.0 && art_rect[2] < hero_width - 2.0;
            if mid_flight {
                saw_mid_flight = true;
            }
            if elapsed >= 0.08 {
                let name_path = rt
                    .elements()
                    .into_iter()
                    .find(|e| {
                        e.path.contains("artist-caption")
                            && !e.exiting
                            && e.text.as_deref() == Some(target_name.as_str())
                    })
                    .expect("artist hero name")
                    .path;
                for target in [name_path.as_str(), "artist-play", "artist-shuffle"] {
                    let above = rt.drawn_above(target);
                    assert!(
                        above.is_empty(),
                        "t={elapsed:.2}s forward (card): artist-hero-art ({art_rect:?}) must not paint above {target}, drawn_above={above:?}",
                    );
                }
                let play_rect = rt.presented("artist-play").expect("artist-play").0;
                if mid_flight && rects_overlap(art_rect, play_rect) {
                    saw_mid_flight_overlap = true;
                    let above_art = rt.drawn_above("artist-hero-art");
                    assert!(
                        !above_art.is_empty(),
                        "t={elapsed:.2}s forward (card): scrim/buttons must paint above overlapping artist-hero-art ({art_rect:?})",
                    );
                }
            }
            // Click Play mid-flight using raw pointer events (NOT Runtime::click, which settles!).
            if !clicked_play_mid_flight && elapsed >= 0.16 && mid_flight {
                let play_rect = rt.presented("artist-play").expect("artist-play").0;
                let (cx, cy) = (
                    play_rect[0] + play_rect[2] * 0.5,
                    play_rect[1] + play_rect[3] * 0.5,
                );
                rt.pointer_move(cx, cy);
                rt.pointer_down(cx, cy);
                rt.pointer_up(cx, cy);
                rt.frame(1.0 / 60.0);
                clicked_play_mid_flight = true;
                assert!(
                    rt.state.now.is_some(),
                    "clicking Play mid-flight at t={elapsed:.2}s (art={art_rect:?}) must start playback",
                );
            }
        }
        assert!(
            saw_mid_flight,
            "expected artist-hero-art to fly from similar-artist card"
        );
        assert!(
            saw_mid_flight_overlap,
            "expected mid-flight artist-hero-art to overlap artist-play while staying underneath it"
        );
        assert!(
            clicked_play_mid_flight,
            "expected to click Play while artist-hero-art was mid-flight"
        );

        // 2. Open Artist page from a Search suggestion hit (36pt avatar -> full hero banner).
        let mut sug_app = Lyra::new(Backend::mock(), Saved::default());
        sug_app.sync = true;
        sug_app.boot();
        sug_app.sidebar_open = false;
        sug_app.search_suggestions_popup = true;
        sug_app.go(Page::Search);
        sug_app.query = TextEdit::new("sa");
        sug_app.search_focused = true;
        sug_app.suggestions_dismissed = false;
        sug_app.suggestions = SearchSuggestions {
            terms: vec![],
            top: vec![Item::Artist(Artist {
                id: "artist-5".into(),
                name: "Sable".into(),
                ..Artist::default()
            })],
        };
        let mut srt = Runtime::new(sug_app, crate::ui::view, (1280.0, 800.0), Env::default());
        srt.frame(0.0);
        for _ in 0..45 {
            srt.frame(0.02);
        }
        srt.click("sug-hit-0");
        assert_eq!(srt.state.page, Page::Artist("artist-5".into()));
        let mut saw_sug_flight = false;
        let mut sug_elapsed = 0.0f64;
        while sug_elapsed < 0.60 {
            srt.frame(0.02);
            sug_elapsed += 0.02;
            let art_rect = srt.presented("artist-hero-art").expect("sug hero art").0;
            if art_rect[2] > 50.0 && art_rect[2] < 950.0 {
                saw_sug_flight = true;
            }
            if sug_elapsed >= 0.08 {
                for target in ["artist-play", "artist-shuffle"] {
                    let above = srt.drawn_above(target);
                    assert!(
                        above.is_empty(),
                        "t={sug_elapsed:.2}s forward (suggest): artist-hero-art must not paint above {target}, drawn_above={above:?}",
                    );
                }
            }
        }
        assert!(
            saw_sug_flight,
            "expected suggestion->artist hero flight from 36pt avatar"
        );
    }

    #[test]
    fn artist_to_artist_with_shared_similar_artists_flies_only_clicked_card() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let shared_artist = Artist {
            id: "artist-shared".into(),
            name: "Shared Peer".into(),
            ..Artist::default()
        };
        let shared_album = named("shared-album");
        let shared_latest = named("shared-latest");

        let artist_b = Artist {
            id: "artist-b".into(),
            name: "Beta Wave".into(),
            latest_release: Some(Box::new(shared_latest.clone())),
            albums: vec![shared_album.clone()],
            similar_artists: vec![
                shared_artist.clone(),
                Artist {
                    id: "artist-a".into(),
                    name: "Alpha Echo".into(),
                    ..Artist::default()
                },
            ],
            ..Artist::default()
        };
        let artist_a = Artist {
            id: "artist-a".into(),
            name: "Alpha Echo".into(),
            latest_release: Some(Box::new(shared_latest)),
            albums: vec![shared_album],
            similar_artists: vec![
                shared_artist,
                Artist {
                    id: "artist-b".into(),
                    name: "Beta Wave".into(),
                    ..Artist::default()
                },
            ],
            ..Artist::default()
        };

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.artists.insert("artist-a".into(), Load::Ready(artist_a));
        app.artists.insert("artist-b".into(), Load::Ready(artist_b));
        app.go(Page::Artist("artist-a".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default());
        rt.frame(0.0);
        for _ in 0..45 {
            rt.frame(0.02);
        }

        let card_key = "card-artist-artist-a-similar-artist-b";
        assert!(rt.find(card_key).is_some(), "expected {card_key}");
        rt.click(card_key);
        assert_eq!(rt.state.page, Page::Artist("artist-b".into()));

        let handovers = rt.matched_handovers();
        assert_eq!(
            handovers.len(),
            1,
            "Artist -> Artist must fly ONLY the clicked similar-artist card into hero, got {handovers:?}"
        );
        assert!(
            handovers[0].to.ends_with("/artist-hero-art"),
            "unexpected handover target: {:?}",
            handovers[0]
        );
        assert!(
            handovers[0].from.contains(card_key),
            "expected handover from {card_key}, got {:?}",
            handovers[0]
        );

        // Also confirm opening from a card keeps hero caption above artist-hero-art mid-flight.
        for _ in 0..5 {
            rt.frame(0.02);
        }
        let name_path = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.path.contains("artist-caption")
                    && !e.exiting
                    && e.text.as_deref() == Some("Beta Wave")
            })
            .expect("Beta Wave hero name")
            .path;
        assert!(
            rt.drawn_above(&name_path).is_empty(),
            "card-opened artist hero must keep artist name above artist-hero-art"
        );

        for _ in 0..50 {
            rt.frame(0.02);
        }

        // Back: Artist B -> Artist A flies ONLY artist-hero-art back to the clicked card.
        rt.click("back");
        assert_eq!(rt.state.page, Page::Artist("artist-a".into()));
        let back_handovers = rt.matched_handovers();
        assert_eq!(
            back_handovers.len(),
            1,
            "Back from Artist B -> Artist A must fly ONLY the clicked card, got {back_handovers:?}"
        );
        assert!(
            back_handovers[0].to.contains(card_key),
            "expected Back handover into {card_key}, got {:?}",
            back_handovers[0]
        );
    }

    #[test]
    fn artist_shelves_keep_blank_and_repeated_items() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use lyra_core::Playlist;
        use rune::{Env, Runtime};

        let artist = Artist {
            id: "artist-dup".into(),
            name: "Dup Test".into(),
            albums: vec![
                Album {
                    id: String::new(),
                    title: "Blank Studio A".into(),
                    ..Album::default()
                },
                Album {
                    id: String::new(),
                    title: "Blank Studio B".into(),
                    ..Album::default()
                },
            ],
            singles: vec![
                Album {
                    id: String::new(),
                    title: "Blank Single A".into(),
                    ..Album::default()
                },
                Album {
                    id: String::new(),
                    title: "Blank Single B".into(),
                    ..Album::default()
                },
            ],
            playlists: vec![
                Playlist {
                    id: "p1".into(),
                    title: "Mix First".into(),
                    ..Playlist::default()
                },
                Playlist {
                    id: "p1".into(),
                    title: "Mix Second".into(),
                    ..Playlist::default()
                },
            ],
            similar_artists: vec![
                Artist {
                    id: String::new(),
                    name: "Peer Blank 1".into(),
                    ..Artist::default()
                },
                Artist {
                    id: String::new(),
                    name: "Peer Blank 2".into(),
                    ..Artist::default()
                },
            ],
            music_videos: vec![
                Track {
                    id: String::new(),
                    title: "Video Blank 1".into(),
                    ..Track::default()
                },
                Track {
                    id: String::new(),
                    title: "Video Blank 2".into(),
                    ..Track::default()
                },
            ],
            ..Artist::default()
        };

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.artists.insert("artist-dup".into(), Load::Ready(artist));
        app.go(Page::Artist("artist-dup".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 2600.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for expected in [
            "Blank Studio A",
            "Blank Studio B",
            "Blank Single A",
            "Blank Single B",
            "Mix First",
            "Mix Second",
            "Peer Blank 1",
            "Peer Blank 2",
            "Video Blank 1",
            "Video Blank 2",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "artist page dropped {expected:?}; rendered texts={texts:?}"
            );
        }
    }

    fn settle_artist_nav(rt: &mut rune::Runtime<Lyra>) {
        rt.frame(0.0);
        for _ in 0..140 {
            if !rt.frame(0.02) {
                break;
            }
        }
    }

    fn scroll_artist_wheel(rt: &mut rune::Runtime<Lyra>, at: (f32, f32), dy: f32, steps: usize) {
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

    fn tall_test_artist(id: &str, name: &str, similar: Vec<Artist>) -> Artist {
        let top_songs: Vec<Track> = (0..8)
            .map(|i| {
                let mut tr = lyra_core::mock::album(i % 4).tracks.remove(0);
                tr.id = format!("{id}-song-{i}");
                tr.title = format!("{name} Track {i}");
                tr
            })
            .collect();
        let mk_album = |prefix: &str, n: usize| -> Vec<Album> {
            (0..n)
                .map(|i| Album {
                    id: format!("{id}-{prefix}-{i}"),
                    title: format!("{name} {prefix} {i}"),
                    artist: name.into(),
                    ..Album::default()
                })
                .collect()
        };
        Artist {
            id: id.into(),
            name: name.into(),
            bio: Some(format!("{name} long biography for scroll height testing.")),
            top_songs,
            latest_release: Some(Box::new(Album {
                id: format!("{id}-latest"),
                title: format!("{name} Latest"),
                artist: name.into(),
                ..Album::default()
            })),
            albums: mk_album("alb", 6),
            singles: mk_album("sng", 6),
            compilations: mk_album("cmp", 4),
            appears_on: mk_album("app", 4),
            similar_artists: similar,
            ..Artist::default()
        }
    }

    fn artist_card_art_rect(rt: &rune::Runtime<Lyra>, card_key: &str) -> [f32; 4] {
        let prefix = format!("/{card_key}/");
        let path = rt
            .elements()
            .into_iter()
            .find(|e| !e.exiting && e.key.as_deref() == Some("art") && e.path.contains(&prefix))
            .unwrap_or_else(|| panic!("art inside {card_key}"))
            .path;
        rt.presented(&path).expect("presented card art").0
    }

    #[test]
    fn artist_back_and_forward_restore_scroll_including_async_load_and_respect_user_scroll() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let tall = tall_test_artist("artist-scroll", "Tall Artist", vec![]);
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.artists
            .insert("artist-scroll".into(), Load::Ready(tall.clone()));
        app.go(Page::Artist("artist-scroll".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 640.0), Env::default());
        settle_artist_nav(&mut rt);

        // Scroll deeply down the Artist page past the hero banner and beyond skeleton overflow.
        scroll_artist_wheel(&mut rt, (760.0, 320.0), -110.0, 10);
        let saved_y = rt.scroll_offset_f64("scroll").expect("artist scroll").1;
        assert!(
            saved_y > 700.0,
            "expected deep scroll on tall Artist page, got {saved_y}"
        );

        // Navigate away to Home: fresh navigation starts at top.
        rt.update(|s, _| s.go(Page::Home));
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Home);
        assert!(
            rt.scroll_offset_f64("scroll")
                .is_some_and(|p| p.1.abs() < 1.0),
            "fresh Home navigation must start at top"
        );

        // Back restores the Artist page's scroll offset immediately.
        rt.click("back");
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Artist("artist-scroll".into()));
        assert_eq!(rt.state.artist_scroll.pill.get(), 1.0);
        assert_eq!(rt.state.artist_scroll.caption.get(), 0.0);
        let restored_back_y = rt
            .scroll_offset_f64("scroll")
            .expect("restored artist scroll on Back")
            .1;
        assert!(
            (restored_back_y - saved_y).abs() < 2.0,
            "Back to Artist must restore scroll {saved_y}, got {restored_back_y}"
        );
        settle_artist_nav(&mut rt);

        // Back to initial Home, then Forward to Artist also restores scroll.
        rt.click("back");
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Home);
        rt.click("forward");
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Artist("artist-scroll".into()));
        let restored_fwd_y = rt
            .scroll_offset_f64("scroll")
            .expect("restored artist scroll on Forward")
            .1;
        assert!(
            (restored_fwd_y - saved_y).abs() < 2.0,
            "Forward to Artist must restore scroll {saved_y}, got {restored_fwd_y}"
        );

        // Async reload: navigating Back while Artist is Load::Loading restores once Load::Ready arrives.
        rt.update(|s, _| s.go(Page::Home));
        settle_artist_nav(&mut rt);
        rt.update(|s, _| {
            s.sync = false;
            s.artists.insert("artist-scroll".into(), Load::Loading);
        });
        rt.click("back");
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Artist("artist-scroll".into()));
        assert!(
            rt.state.active_pending_scroll().is_some(),
            "pending scroll restore must stay armed while Artist is still loading"
        );

        rt.update(|s, _| {
            s.artists
                .insert("artist-scroll".into(), Load::Ready(tall.clone()));
        });
        settle_artist_nav(&mut rt);
        let async_y = rt
            .scroll_offset_f64("scroll")
            .expect("async restored artist scroll")
            .1;
        assert!(
            (async_y - saved_y).abs() < 2.0,
            "Artist async Load::Ready must restore scroll {saved_y}, got {async_y}"
        );
        assert!(rt.state.active_pending_scroll().is_none());

        // User scrolling while Artist is still loading cancels pending restore (never fights user).
        rt.update(|s, _| s.go(Page::Home));
        settle_artist_nav(&mut rt);
        rt.update(|s, _| {
            s.artists.insert("artist-scroll".into(), Load::Loading);
        });
        rt.click("back");
        settle_artist_nav(&mut rt);
        assert!(rt.state.active_pending_scroll().is_some());

        rt.wheel_event(
            rune::WheelEvent::new(0.0, -40.0)
                .at(760.0, 320.0)
                .precise(true),
        );
        rt.frame(0.02);

        rt.update(|s, _| {
            s.artists.insert("artist-scroll".into(), Load::Ready(tall));
        });
        settle_artist_nav(&mut rt);
        let user_y = rt
            .scroll_offset_f64("scroll")
            .expect("user scrolled artist")
            .1;
        assert!(
            user_y < 140.0,
            "pending async restore must not yank Artist scroll back to {saved_y} after user scrolled, got {user_y}"
        );
        assert!(rt.state.active_pending_scroll().is_none());

        // 120 Hz scrolling on Page::Artist must not trigger view rebuilds.
        rt.check_live_only(false);
        let mut clean_burst = false;
        let mut last_rebuilds = 0;
        for _attempt in 0..3 {
            let y0 = rt
                .scroll_offset_f64("scroll")
                .expect("scroll before 120hz")
                .1;
            let rebuilds0 = rt.stats.rebuilds;
            let dy = if y0 > 200.0 { 18.0 } else { -18.0 };
            for _ in 0..30 {
                rt.wheel_event(
                    rune::WheelEvent::new(0.0, dy)
                        .at(760.0, 320.0)
                        .precise(true),
                );
                rt.frame(1.0 / 120.0);
            }
            let y1 = rt
                .scroll_offset_f64("scroll")
                .expect("scroll after 120hz")
                .1;
            assert!(
                (y1 - y0).abs() > 150.0,
                "expected real 120 Hz Artist scroll movement, got {y0} -> {y1}"
            );
            last_rebuilds = rt.stats.rebuilds - rebuilds0;
            if last_rebuilds == 0 {
                clean_burst = true;
                break;
            }
        }
        assert!(
            clean_burst,
            "120 Hz scrolling on Artist page must trigger zero view rebuilds (got {last_rebuilds})"
        );
    }

    #[test]
    fn artist_scrolled_past_hero_suppresses_offscreen_flight_on_back_and_forward() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let artist_b = tall_test_artist("artist-b", "Beta Echo", vec![]);
        let artist_a = Artist {
            id: "artist-a".into(),
            name: "Alpha Echo".into(),
            similar_artists: vec![Artist {
                id: "artist-b".into(),
                name: "Beta Echo".into(),
                ..Artist::default()
            }],
            ..Artist::default()
        };

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.artists.insert("artist-a".into(), Load::Ready(artist_a));
        app.artists.insert("artist-b".into(), Load::Ready(artist_b));
        app.go(Page::Artist("artist-a".into()));

        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 900.0), Env::default());
        settle_artist_nav(&mut rt);

        let card_key = "card-artist-artist-a-similar-artist-b";
        let card_before = artist_card_art_rect(&rt, card_key);
        assert!(
            card_before[1] > rt.presented("artist-hero").unwrap().0[3],
            "similar-artist card should sit below hero: {card_before:?}"
        );

        // Open Artist B from the Similar Artists card.
        rt.click(card_key);
        settle_artist_nav(&mut rt);
        assert_eq!(rt.state.page, Page::Artist("artist-b".into()));

        let hero_height = rt.presented("artist-hero").unwrap().0[3];
        scroll_artist_wheel(&mut rt, (760.0, 400.0), -110.0, 6);
        let artist_b_y = rt.scroll_offset_f64("scroll").expect("artist-b scroll").1;
        assert!(
            artist_b_y > f64::from(hero_height),
            "expected scroll past {hero_height}pt artist hero, got {artist_b_y}"
        );

        // Back must NOT fly artist-hero-art in from off-screen top into Alpha's similar card.
        rt.click("back");
        assert!(
            rt.matched_handovers().is_empty(),
            "Back from scrolled-past artist hero must suppress off-screen flight, got {:?}",
            rt.matched_handovers()
        );
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Artist("artist-a".into()));
        let returning = artist_card_art_rect(&rt, card_key);
        assert!(
            returning[1] >= card_before[1] - 1.0
                && returning[1] <= card_before[1] + 14.0
                && (returning[2] - card_before[2]).abs() < 1.0,
            "scrolled-past artist hero must not fling similar card from off screen: expected ~{card_before:?}, got {returning:?}"
        );
        settle_artist_nav(&mut rt);

        // Forward into scrolled-past Artist B must restore scroll without flying artist-hero-art.
        rt.click("forward");
        assert!(
            rt.matched_handovers().is_empty(),
            "Forward into scrolled-past artist hero must suppress off-screen flight, got {:?}",
            rt.matched_handovers()
        );
        rt.frame(0.0);
        rt.frame(0.03);
        assert_eq!(rt.state.page, Page::Artist("artist-b".into()));
        let restored_b_y = rt
            .scroll_offset_f64("scroll")
            .expect("forward artist-b scroll")
            .1;
        assert!(
            (restored_b_y - artist_b_y).abs() < 2.0,
            "Forward must restore Artist B scroll {artist_b_y}, got {restored_b_y}"
        );
        let fwd_hero = rt
            .presented("artist-hero-art")
            .expect("forward artist-hero-art")
            .0;
        assert!(
            fwd_hero[1] + fwd_hero[3] <= 0.5,
            "Forward into scrolled-past Artist B must keep artist-hero-art off screen: {fwd_hero:?}"
        );
        settle_artist_nav(&mut rt);

        // Fresh click on the card again starts at top and flies artist-hero-art in place.
        rt.click("back");
        settle_artist_nav(&mut rt);
        rt.click(card_key);
        assert_eq!(rt.state.page, Page::Artist("artist-b".into()));
        assert_eq!(
            rt.matched_handovers().len(),
            1,
            "fresh navigation after suppressed Back must still fly artist-hero-art"
        );
        rt.frame(0.16);
        assert!(
            rt.drawn_above("artist-play").is_empty(),
            "fresh artist-hero-art flight must remain in-place underneath hero buttons"
        );
    }
    #[test]
    fn artist_shelves_arriving_after_summary_keep_scroll_expansion_and_actions() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let full = tall_test_artist("artist-split", "Split Artist", vec![]);
        let mut partial = full.clone();
        partial.partial = true;
        partial.albums.clear();
        partial.singles.clear();
        partial.compilations.clear();
        partial.appears_on.clear();
        partial.playlists.clear();
        partial.music_videos.clear();
        partial.similar_artists.clear();
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        // Keep the summary standing without starting the mock full artist request.
        app.sync = false;
        app.artists
            .insert("artist-split".into(), Load::Ready(partial));
        app.go(Page::Artist("artist-split".into()));
        app.expanded_shelf = Some(TOP_SONGS_SHELF.into());
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 640.0), Env::default());
        settle_artist_nav(&mut rt);
        assert!(rt.find("artist-play").is_some());
        assert!(rt.find("artist-shuffle").is_some());
        assert!(
            rt.find("about").is_none(),
            "About must wait for the full answer so the shelves do not push it down"
        );
        scroll_artist_wheel(&mut rt, (760.0, 320.0), -90.0, 3);
        let before = rt.scroll_offset_f64("scroll").expect("artist scroll").1;
        assert!(
            before > 100.0,
            "expected to scroll the expanded summary: {before}"
        );
        let hero_before = rt.presented("artist-hero").expect("artist hero").0;
        let top_before = rt.presented("artist-top").expect("artist top block").0;
        let songs_before = rt.presented("artist-songs").expect("artist songs").0;
        let song_rows_before: Vec<_> = rt.state.artists["artist-split"]
            .ready()
            .unwrap()
            .top_songs
            .iter()
            .take(6)
            .enumerate()
            .map(|(i, track)| {
                rt.presented(&format!("row-{}-{i}", track.id))
                    .expect("visible song row")
                    .0
            })
            .collect();

        let arrived = full.clone();
        rt.update(move |s, _| {
            s.artists
                .insert("artist-split".into(), Load::Ready(arrived));
        });
        settle_artist_nav(&mut rt);
        let after = rt.scroll_offset_f64("scroll").expect("artist scroll").1;
        assert!(
            (after - before).abs() < 2.0,
            "shelves arriving moved the scroll from {before} to {after}"
        );
        assert_eq!(rt.state.expanded_shelf.as_deref(), Some(TOP_SONGS_SHELF));
        assert!(rt.find("artist-play").is_some());
        assert!(rt.find("artist-shuffle").is_some());
        assert_eq!(
            rt.presented("artist-hero").expect("artist hero").0,
            hero_before
        );
        assert_eq!(
            rt.presented("artist-top").expect("artist top block").0,
            top_before
        );
        assert_eq!(
            rt.presented("artist-songs").expect("artist songs").0,
            songs_before
        );
        let song_rows_after: Vec<_> = rt.state.artists["artist-split"]
            .ready()
            .unwrap()
            .top_songs
            .iter()
            .take(6)
            .enumerate()
            .map(|(i, track)| {
                rt.presented(&format!("row-{}-{i}", track.id))
                    .expect("visible song row")
                    .0
            })
            .collect();
        assert_eq!(song_rows_after, song_rows_before);
        let about = rt
            .presented("about")
            .expect("About after the full answer")
            .0;
        assert!(about[1] > songs_before[1], "About sits below the songs");
        assert!(rt.find("artist-artist-split-albums").is_some());
        assert_eq!(
            rt.state.artists["artist-split"]
                .ready()
                .unwrap()
                .albums
                .len(),
            6
        );
    }

    #[test]
    fn artist_favorite_button_toggles_and_hides_when_unknown() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        app.go(Page::Artist("artist-2".into()));
        assert_eq!(
            app.artist_favorite_state("artist-2"),
            lyra_core::FavoriteState::NotFavorite
        );
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.1);
        assert!(rt.find("artist-favorite").is_some());
        let before = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("artist-favorite") && !e.exiting)
            .expect("artist favorite button");
        assert_eq!(before.label.as_deref(), Some("Favourite Artist"));

        rt.click("artist-favorite");
        rt.frame(0.1);
        assert_eq!(
            rt.state.artist_favorite_state("artist-2"),
            lyra_core::FavoriteState::Favorite
        );
        let active = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("artist-favorite") && !e.exiting)
            .expect("active artist favorite button");
        assert_eq!(active.label.as_deref(), Some("Unfavourite Artist"));

        rt.click("artist-favorite");
        rt.frame(0.1);
        assert_eq!(
            rt.state.artist_favorite_state("artist-2"),
            lyra_core::FavoriteState::NotFavorite
        );

        rt.update(|s, _| {
            if let Some(Load::Ready(artist)) = s.artists.get_mut("artist-2") {
                artist.favorite = lyra_core::FavoriteState::Unknown;
            }
        });
        rt.frame(0.1);
        assert!(
            rt.find("artist-favorite").is_none(),
            "unknown state must not be shown as not favourite"
        );
    }

    #[test]
    fn artist_video_card_opens_validated_apple_link_without_interrupting_playback() {
        use crate::app::Saved;
        use crate::backend::Backend;
        use rune::{Env, Runtime};

        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let video = Track {
            id: "1445892385".into(),
            title: "Signal (Video)".into(),
            artist: "Neon Tides".into(),
            artwork: lyra_core::mock::album(0).artwork,
            is_music_video: true,
            ..Default::default()
        };
        app.artists.insert(
            "artist-video".into(),
            Load::Ready(Artist {
                id: "artist-video".into(),
                name: "Neon Tides".into(),
                music_videos: vec![video.clone()],
                ..Artist::default()
            }),
        );
        app.go(Page::Artist("artist-video".into()));
        app.play_album("album-0", Start::Play);
        let playing = app.queue.current().map(|track| track.id.clone());
        let now = app.now.as_ref().map(|track| track.id.clone());
        let mut rt = Runtime::new(app, crate::ui::view, (1440.0, 900.0), Env::default());
        for _ in 0..80 {
            if !rt.frame(0.02) {
                break;
            }
        }
        let key = format!("video-{}", video.id);
        assert!(
            rt.find(&key).is_some(),
            "video card {key} is not discoverable"
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for expected in [
            video.title.as_str(),
            video.artist.as_str(),
            "Watch on Apple Music",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?}: {texts:?}"
            );
        }
        rt.click(&key);
        rt.frame(0.1);
        assert_eq!(
            rt.state.queue.current().map(|track| track.id.clone()),
            playing
        );
        assert_eq!(rt.state.now.as_ref().map(|track| track.id.clone()), now);
        let link = rt.state.open_link.as_deref().expect("validated video link");
        let expected = format!(
            "https://music.apple.com/us/music-video/{}/{}",
            crate::share::slug(&video.title),
            video.id
        );
        assert_eq!(link, expected.as_str());
        assert!(crate::share::validate_music_video_url(link).is_ok());
    }
}
