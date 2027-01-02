//! Sample the renderer between input and rest. Endpoint-only assertions also
//! pass when a shared element disappears and its replacement just fades in.

use super::view;
use crate::app::{Lyra, Page, Panel, PlaybarStyle, Saved};
use crate::backend::Backend;
use crate::queue::Start;
use rune::{Env, Runtime};

fn player(style: PlaybarStyle, reduced: bool) -> Runtime<Lyra> {
    player_at(style, reduced, (1440.0, 900.0))
}

fn player_at(style: PlaybarStyle, reduced: bool, size: (f32, f32)) -> Runtime<Lyra> {
    let mut app = Lyra::new(Backend::mock(), Saved::default());
    app.sync = true;
    app.boot();
    app.playbar_style = style;
    app.reduce_motion = reduced;
    app.load_album("album-0");
    app.play_album("album-0", Start::Track(1));
    let mut rt = Runtime::new(app, view, size, Env::default());
    rt.frame(0.0);
    rt
}

fn rect(rt: &Runtime<Lyra>, key: &str) -> [f32; 4] {
    rt.presented(key)
        .unwrap_or_else(|| panic!("missing {key}"))
        .0
}

fn settled(rt: &mut Runtime<Lyra>) {
    for _ in 0..40 {
        rt.frame(0.02);
    }
}

fn near(a: [f32; 4], b: [f32; 4]) {
    assert!(
        a.into_iter().zip(b).all(|(x, y)| (x - y).abs() < 1.5),
        "discontinuous geometry {a:?} vs {b:?}"
    );
}

#[test]
fn one_highlight_moves_between_lyrics_and_queue_without_moving_the_buttons() {
    let mut rt = player(PlaybarStyle::MacOs, false);
    rt.click("lyrics-toggle");
    settled(&mut rt);
    let lyrics = rect(&rt, "lyrics-toggle");
    let queue = rect(&rt, "queue-toggle");
    rt.click("queue-toggle");
    rt.frame(0.06);
    let pill = rect(&rt, "queue-toggle/pill");
    assert!(lyrics[0] < pill[0] && pill[0] < queue[0], "{pill:?}");
    near(rect(&rt, "lyrics-toggle"), lyrics);
    near(rect(&rt, "queue-toggle"), queue);
    settled(&mut rt);
    near(rect(&rt, "queue-toggle/pill"), queue);
    assert_eq!(rt.state.panel, Panel::Queue);
    rt.click("queue-toggle");
    settled(&mut rt);
    assert!(rt.find("inspector").is_none());
}

#[test]
fn playlist_picker_grows_from_the_open_action_menu() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.update(|s, _| s.go(Page::Album("album-0".into())));
    settled(&mut rt);
    rt.click("hero-more-album-0");
    settled(&mut rt);
    let start = rect(&rt, "menu");
    // Runtime::click also advances the spring by one synthetic frame.
    let [x, y, w, h] = rect(&rt, "menu-add");
    rt.pointer_down(x + w / 2.0, y + h / 2.0);
    rt.pointer_up(x + w / 2.0, y + h / 2.0);
    rt.frame(0.0);
    near(rect(&rt, "add-pl"), start);
    assert!(rt.state.menu.is_none());
    assert!(rt.state.add_playlist.is_some());
    settled(&mut rt);
    assert!(rect(&rt, "add-pl")[2] > start[2]);
    rt.click("add-pl-new");
    assert!(rt.state.new_playlist.is_some());
}

use crate::app::LibTab;
use crate::app::gestures::{Surface, mm};
use rune::{
    GesturePhase::{self, Began, Ended, Moved},
    MagnifyEvent, WheelEvent,
};

fn center(rt: &Runtime<Lyra>, key: &str) -> (f32, f32) {
    let [x, y, w, h] = rect(rt, key);
    (x + w * 0.5, y + h * 0.5)
}

fn wheel(rt: &mut Runtime<Lyra>, at: (f32, f32), dx: f32, dy: f32, phase: GesturePhase) {
    rt.wheel_event(
        WheelEvent::new(dx, dy)
            .at(at.0, at.1)
            .precise(true)
            .phase(phase),
    );
    rt.frame(0.016);
}

fn swipe(rt: &mut Runtime<Lyra>, at: (f32, f32), dx: f32) {
    wheel(rt, at, 0.0, 0.0, Began);
    wheel(rt, at, dx, 0.0, Moved);
    wheel(rt, at, 0.0, 0.0, Ended);
    settled(rt);
}

#[test]
fn fullscreen_keeps_gestures_off_the_departing_library_and_player() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = player(style, false);
        rt.click("nav-albums");
        settled(&mut rt);
        let track = song(&rt);
        let bar = center(&rt, "bar-meta");
        let grid = (340.0, 350.0);
        rt.click("bar-meta");
        rt.frame(0.05);
        assert!(rt.state.fullscreen);
        for (phase, delta) in [(Began, 0.0), (Moved, 0.22), (Ended, 0.0)] {
            rt.magnify_event(MagnifyEvent::new(delta).at(grid.0, grid.1).phase(phase));
            rt.frame(0.016);
        }
        swipe(&mut rt, grid, mm(24.0));
        swipe(&mut rt, bar, -mm(24.0));
        swipe(&mut rt, (92.0, 266.0), -mm(24.0));
        assert!(rt.state.fullscreen && rt.state.sidebar_open);
        assert_eq!(rt.state.page, Page::Library(LibTab::Albums));
        assert_eq!(rt.state.library_sort.grid_zoom, 0);
        assert_eq!(song(&rt), track);
    }
}

#[test]
fn review_pointer_scrub_moves_without_view_commits() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = player(style, false);
        settled(&mut rt);
        let (x, y) = center(&rt, "np-progress");
        rt.pointer_down(x, y);
        rt.frame(0.016);
        let commits = rt.present_view_commits();
        let initial = rt.state.progress.bar().get();
        for dx in [10.0, 20.0, 30.0] {
            rt.pointer_move(x + dx, y);
            rt.frame(0.016);
            assert_eq!(rt.present_view_commits(), commits, "{style:?}");
        }
        assert!(rt.state.progress.bar().get() > initial);
        rt.pointer_up(x + 30.0, y);
        rt.frame(0.016);
        assert!(rt.state.progress.scrub.is_none());
    }
}

#[test]
fn review_cancelled_pointer_scrub_restores_paused_progress() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        for lose_focus in [false, true] {
            let mut rt = player(style, false);
            rt.update(|s, _| {
                s.toggle_play();
                s.seek_ms(24_000.0);
            });
            settled(&mut rt);
            let initial = rt.state.progress.bar().get();
            let (x, y) = center(&rt, "np-progress");
            rt.pointer_down(x, y);
            rt.pointer_move(x + 20.0, y);
            rt.frame(0.016);
            assert!(rt.state.progress.bar().get() > initial);
            if lose_focus {
                rt.window_focus(false);
            } else {
                rt.key(rune::KeyEvent {
                    key: rune::Key::Escape,
                    mods: rune::Mods::NONE,
                });
            }
            settled(&mut rt);
            assert!(rt.state.progress.scrub.is_none());
            assert!((rt.state.progress.bar().get() - initial).abs() < 0.001);
            assert_eq!(rt.state.progress.position_ms(rt.state.clock), 24_000.0);
        }
    }
}

#[test]
fn review_narrow_bar_closes_hidden_quality_popover_and_allows_swipes() {
    let mut rt = player_at(PlaybarStyle::MacOs, false, (860.0, 900.0));
    rt.on_key = Some(crate::keys::on_key);
    rt.update(|s, _| {
        s.sidebar_open = true;
        s.quality = Some(lyra_core::StreamQuality {
            codec: "alac".into(),
            bit_depth: Some(24),
            sample_rate: Some(96_000),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        });
        s.go(Page::Library(LibTab::Albums));
    });
    settled(&mut rt);
    rt.click("bar-quality");
    settled(&mut rt);
    assert!(rt.state.quality_popover_open);
    assert!(rt.find("quality-popover").is_some());
    rt.key(rune::KeyEvent {
        key: rune::Key::Text("l".into()),
        mods: rune::Mods::NONE,
    });
    settled(&mut rt);
    assert_eq!(rt.state.panel, Panel::Lyrics);
    assert!(rt.find("quality-popover").is_none());
    assert!(!rt.state.quality_popover_open);
    let art = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("art") && e.path.contains("lib-albums") && !e.exiting)
        .expect("first library album artwork");
    let at = (art.rect[0] + 32.0, art.rect[1] + 32.0);
    for (phase, delta) in [(Began, 0.0), (Moved, 0.22), (Ended, 0.0)] {
        rt.magnify_event(MagnifyEvent::new(delta).at(at.0, at.1).phase(phase));
        rt.frame(0.016);
    }
    assert_eq!(rt.state.library_sort.grid_zoom, 1);
    swipe(&mut rt, (340.0, 350.0), mm(24.0));
    assert_eq!(rt.state.page, Page::Home);
}

#[test]
fn review_narrow_window_keeps_open_output_and_volume_popovers_anchored() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = player_at(style, false, (800.0, 800.0));
        rt.click("output-toggle");
        settled(&mut rt);
        assert!(rt.state.output_picker_open);
        let width = match style {
            PlaybarStyle::Floating => 580.0,
            PlaybarStyle::MacOs => 385.0,
        };
        rt.set_viewport((width, 800.0), 1.0);
        settled(&mut rt);
        let [x, y, w, h] = rect(&rt, "output-popover");
        let bar = rect(&rt, "player");
        assert!(
            x >= 0.0 && x + w <= width && y + h > bar[1] - 60.0 && y + h <= bar[1],
            "{style:?} popover {x}, {y}, {w}, {h} should stay above the bar {bar:?}"
        );
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::NONE,
        });
        settled(&mut rt);
        assert!(!rt.state.output_picker_open);
    }
}

#[test]
fn review_narrow_apple_bar_keeps_hovered_time_and_rail_inside_the_capsule() {
    let mut rt = player_at(PlaybarStyle::MacOs, false, (385.0, 650.0));
    let (x, y) = center(&rt, "np-progress");
    rt.pointer_move(x, y);
    settled(&mut rt);
    let [bx, by, bw, bh] = rect(&rt, "player");
    assert!(bw < super::player::MACOS_BAR_MIN_W);
    assert!(rt.presented("bar-track-active").unwrap().1 > 0.99);
    assert!(rt.presented("bar-remaining").unwrap().1 > 0.99);
    let radius = bh * 0.5;
    for key in ["bar-track-active", "bar-remaining"] {
        let [x, y, w, h] = rect(&rt, key);
        let dy = (y + h - (by + radius)).abs();
        let round_right = bx + bw - radius + (radius * radius - dy * dy).sqrt();
        assert!(x + w <= round_right, "{key} extends past the capsule");
    }
}

/// Drags row `from` two rows down and releases it after `refresh` has changed the playlist but
/// before the new list is drawn. Titles are each song's row at the press, to tell copies apart.
/// Returns the titles afterwards and whether an order was saved.
fn drop_playlist_row(
    ids: &[&str],
    from: usize,
    refresh: impl FnOnce(&mut Vec<lyra_core::Track>),
) -> (Vec<String>, bool) {
    use crate::app::Load;
    use lyra_core::{Playlist, Track};

    let mut rt = player(PlaybarStyle::Floating, false);
    let tracks: Vec<Track> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| Track {
            id: id.to_string(),
            title: i.to_string(),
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
    rt.update(|s, _| {
        s.load_library_playlists();
        s.playlists.insert(
            id.clone(),
            Load::Ready(Playlist {
                id: id.clone(),
                is_library: true,
                can_edit: true,
                tracks,
                ..Playlist::default()
            }),
        );
        s.go(Page::Playlist(id.clone()));
    });
    settled(&mut rt);
    let (x, y) = center(&rt, &format!("grip-{id}-{from}"));
    rt.pointer_down(x, y);
    rt.pointer_move(x, y + 82.0);
    rt.frame(0.016);
    assert_eq!(rt.state.row_drag.as_ref().unwrap().to, from + 2);

    let Load::Ready(playlist) = rt.state.playlists.get_mut(&id).unwrap() else {
        panic!("missing playlist");
    };
    refresh(&mut playlist.tracks);
    rt.pointer_up(x, y + 82.0);
    rt.frame(0.016);

    assert!(rt.state.row_drag.is_none());
    let tracks = &rt.state.playlists[&id].ready().unwrap().tracks;
    let shown: Vec<String> = tracks.iter().map(|t| t.title.clone()).collect();
    let local_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
    let server_ids: Vec<String> = rt
        .state
        .be
        .catalog
        .playlist(&id)
        .unwrap()
        .tracks
        .iter()
        .map(|t| t.id.clone())
        .collect();
    // Copies of a song share one resource identity, so persistence compares the exact
    // server ID sequence rather than distinct row titles.
    let saved = local_ids == server_ids;
    (shown, saved)
}

#[test]
fn review_playlist_drop_ignores_a_changed_list() {
    let ids = ["a", "b", "c", "d"];
    let (titles, saved) = drop_playlist_row(&ids, 0, |tracks| tracks.swap(0, 1));
    assert_eq!(titles, ["1", "0", "2", "3"]);
    assert!(!saved);

    // The dragged song keeps its row, but the row it was dropped on moved.
    let (titles, saved) = drop_playlist_row(&ids, 0, |tracks| {
        tracks.remove(1);
    });
    assert_eq!(titles, ["0", "2", "3"]);
    assert!(!saved);
}

#[test]
fn playlist_drop_tells_repeated_songs_apart() {
    let ids = ["a", "b", "a", "c", "a"];
    let (titles, saved) = drop_playlist_row(&ids, 2, |_| {});
    assert_eq!(titles, ["0", "1", "3", "4", "2"]);
    assert!(saved);

    let (titles, saved) = drop_playlist_row(&ids, 0, |tracks| {
        tracks.remove(2);
    });
    assert_eq!(titles, ["0", "1", "3", "4"]);
    assert!(!saved);

    let (titles, saved) = drop_playlist_row(&ids, 0, |tracks| {
        tracks.insert(1, tracks[0].clone());
    });
    assert_eq!(titles, ["0", "0", "1", "2", "3", "4"]);
    assert!(!saved);
}

#[test]
fn review_swipes_commit_at_twelve_millimetres_including_touchdown() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    rt.click("lyrics-toggle");
    settled(&mut rt);
    for (at, direction, surface) in [
        ((780.0, 285.0), 1.0, Surface::History),
        (center(&rt, "bar-meta"), -1.0, Surface::Player),
        (center(&rt, "inspector"), -1.0, Surface::Inspector),
        ((92.0, 266.0), -1.0, Surface::Sidebar),
    ] {
        let before = (
            rt.state.page.clone(),
            song(&rt),
            rt.state.panel,
            rt.state.sidebar_open,
        );
        for distance in [10.3, 11.9, 12.0] {
            wheel(&mut rt, at, direction * mm(1.25), 0.0, Began);
            wheel(&mut rt, at, direction * mm(distance - 1.25), 0.0, Moved);
            if distance == 12.0 {
                assert!((rt.state.gestures.pull(surface).abs() - 1.0).abs() < 0.001);
            }
            wheel(&mut rt, at, 0.0, 0.0, Ended);
            settled(&mut rt);
            let changed = match surface {
                Surface::History => rt.state.page != before.0,
                Surface::Player => song(&rt) != before.1,
                Surface::Inspector => rt.state.panel != before.2,
                Surface::Sidebar => rt.state.sidebar_open != before.3,
                _ => unreachable!(),
            };
            assert_eq!(changed, distance == 12.0, "{surface:?} at {distance} mm");
        }
    }
}

#[test]
fn review_reversing_a_swipe_uses_the_same_total_distance() {
    let mut rt = player(PlaybarStyle::Floating, false);
    let at = center(&rt, "bar-meta");
    let first = song(&rt);
    for (distance, should_commit) in [(10.3, false), (12.01, true)] {
        wheel(&mut rt, at, mm(2.0), 0.0, Began);
        wheel(&mut rt, at, -mm(2.0 + distance), 0.0, Moved);
        wheel(&mut rt, at, 0.0, 0.0, Ended);
        settled(&mut rt);
        assert_eq!(song(&rt) != first, should_commit);
    }
}

#[test]
fn precise_history_pan_follows_the_fingers_and_reverses_once_per_contact() {
    for reduced in [false, true] {
        let mut rt = player(PlaybarStyle::Floating, reduced);
        rt.click("nav-albums");
        settled(&mut rt);
        let at = (760.0, 360.0);
        let page = Page::Library(LibTab::Albums);
        wheel(&mut rt, at, 0.0, 0.0, Began);
        wheel(&mut rt, at, mm(22.0), -3.0, Moved);
        assert_eq!(rt.state.page, page);
        let x = rect(&rt, "content")[0];
        if reduced {
            assert!(x.abs() < 0.5)
        } else {
            assert!(x > 30.0, "{x}")
        };
        wheel(&mut rt, at, -mm(15.6), 1.0, Moved);
        wheel(&mut rt, at, 0.0, 0.0, Ended);
        settled(&mut rt);
        assert_eq!(rt.state.page, page, "reversing before lift must cancel");
        assert!(rect(&rt, "content")[0].abs() < 0.5);
        swipe(&mut rt, at, mm(28.0));
        assert_eq!(rt.state.page, Page::Home);
        swipe(&mut rt, (770.0, 84.0), -mm(25.2));
        assert_eq!(rt.state.page, page);
    }
}

#[test]
fn player_swipes_ignore_momentum_and_reach_previous_after_the_restart_threshold() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = player(style, false);
        let id = rt.state.now.as_ref().unwrap().id.clone();
        let next = rt.state.queue.upcoming(1)[0].id.clone();
        let at = center(&rt, "bar-meta");
        wheel(&mut rt, at, -12.0, 0.0, Began);
        wheel(&mut rt, (860.0, 180.0), -mm(28.0), 0.0, Moved);
        assert_eq!(rt.state.now.as_ref().unwrap().id, id);
        wheel(&mut rt, (860.0, 180.0), 0.0, 0.0, Ended);
        for phase in [Began, Moved, Ended] {
            rt.wheel_event(
                WheelEvent::new(-120.0, 0.0)
                    .at(at.0, at.1)
                    .momentum(true)
                    .precise(true)
                    .phase(phase),
            );
            rt.frame(0.016);
        }
        settled(&mut rt);
        assert_eq!(rt.state.now.as_ref().unwrap().id, next);
        rt.update(|s, _| s.seek_ms(65_000.0));
        swipe(&mut rt, at, mm(25.6));
        assert_eq!(rt.state.now.as_ref().unwrap().id, id);
    }
}

#[test]
fn trackpad_scrub_and_volume_own_their_contact_and_can_cancel() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = player(style, false);
        rt.update(|s, _| {
            s.toggle_play();
            s.seek_ms(24_000.0);
        });
        settled(&mut rt);
        let song = rt.state.now.as_ref().unwrap().id.clone();
        let at = center(&rt, "np-progress");
        let volume = center(&rt, "vol-hit");
        let initial = rt.state.progress.bar().get();
        wheel(&mut rt, at, 0.0, 0.0, Began);
        wheel(&mut rt, volume, mm(24.0), 0.0, Moved);
        assert!(rt.state.progress.scrub.is_some());
        assert!(rt.state.progress.bar().get() > initial + 0.15);
        assert_eq!(rt.state.progress.position_ms(0.0), 24_000.0);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(Ended)
                .cancelled(true),
        );
        rt.frame(0.016);
        assert!(rt.state.progress.scrub.is_none());
        assert!((rt.state.progress.bar().get() - initial).abs() < 0.001);
        swipe(&mut rt, at, mm(24.0));
        assert!(rt.state.progress.position_ms(0.0) > 44_000.0);
        let v = rt.state.volume;
        wheel(&mut rt, volume, 0.0, 0.0, Began);
        wheel(&mut rt, at, -mm(19.5), 0.0, Moved);
        assert!((rt.state.volume - (v - 0.3)).abs() < 0.01);
        rt.wheel_event(
            WheelEvent::new(0.0, 0.0)
                .at(at.0, at.1)
                .precise(true)
                .phase(Ended)
                .cancelled(true),
        );
        rt.frame(0.02);
        assert!((rt.state.volume - v).abs() < 0.001);
        assert_eq!(rt.state.now.as_ref().unwrap().id, song);
    }
}

#[test]
fn swipes_switch_and_dismiss_the_inspector_without_navigating() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-songs");
    rt.click("lyrics-toggle");
    settled(&mut rt);
    let at = center(&rt, "inspector");
    for (dx, panel) in [
        (-mm(24.0), Panel::Queue),
        (mm(24.0), Panel::Lyrics),
        (mm(22.0), Panel::None),
    ] {
        swipe(&mut rt, at, dx);
        assert_eq!(rt.state.panel, panel);
    }
    swipe(&mut rt, (92.0, 266.0), -mm(22.4));
    assert!(!rt.state.sidebar_open);
    assert_eq!(rt.state.page, Page::Library(LibTab::Songs));
}

#[test]
fn horizontal_shelves_and_vertical_scroll_keep_their_native_motion() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    rt.click("nav-home");
    settled(&mut rt);
    let at = center(&rt, "featured");
    let start = rect(&rt, "featured");
    swipe(&mut rt, at, -mm(29.0));
    assert!(rect(&rt, "featured")[0] < start[0] - 20.0);
    swipe(&mut rt, at, mm(24.0));
    assert_eq!(rt.state.page, Page::Home);
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, 2.0, -120.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert!(rt.scroll_offset_f64("scroll").is_some_and(|s| s.1 > 0.0));
    assert_eq!(rt.state.page, Page::Home);
}

#[test]
fn library_pinch_reflows_covers_and_can_revert_without_losing_the_filter() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    settled(&mut rt);
    let art = |rt: &Runtime<Lyra>| {
        rt.elements()
            .into_iter()
            .find(|e| {
                e.key.as_deref() == Some("art") && e.path.contains("lib-albums") && !e.exiting
            })
            .unwrap()
    };
    let original = art(&rt);
    let (x, y) = (original.rect[0] + 32.0, original.rect[1] + 32.0);
    for (phase, delta, cancel) in [
        (Began, 0.0, false),
        (Moved, 0.22, false),
        (Ended, 0.0, true),
    ] {
        rt.magnify_event(
            MagnifyEvent::new(delta)
                .at(x, y)
                .phase(phase)
                .cancelled(cancel),
        );
        rt.frame(0.03);
        if phase == Moved {
            assert_eq!(rt.state.library_sort.grid_zoom, 1);
            assert!(art(&rt).rect[2] > original.rect[2]);
        }
    }
    settled(&mut rt);
    assert_eq!(rt.state.library_sort.grid_zoom, 0);
    near(art(&rt).rect, original.rect);
}

/// An X11 touchpad: fractions of a line, no phases, `precise` and `notch` unset.
fn wheel_unphased(rt: &mut Runtime<Lyra>, at: (f32, f32), dx: f32, dy: f32) {
    // libinput's deltas never sit on the 1/120 grid of a mouse wheel.
    let fine = |v: f32| {
        if v == 0.0 {
            0.0
        } else {
            v + 0.05_f32.copysign(v)
        }
    };
    let (dx, dy) = (fine(dx), fine(dy));
    from_known_device(
        rt,
        WheelEvent::new(dx, dy)
            .at(at.0, at.1)
            .ticks(Some(dy / 120.0))
            .ticks_x(Some(dx / 120.0)),
    );
}

/// Whether a contact reports its phases, for each kind of touchpad this platform has. Only X11
/// sends a touchpad's scrolling without them. Elsewhere such events come from a wheel.
fn touchpads() -> &'static [bool] {
    if cfg!(target_os = "linux") {
        &[true, false]
    } else {
        &[true]
    }
}

/// As the window sends it when it knows the device. For any other event Rune
/// guesses from the ones before it whether a wheel sent it.
fn from_known_device(rt: &mut Runtime<Lyra>, e: WheelEvent) {
    rt.core_mut().wheel_event_with_source(e, true, false);
    rt.frame(0.016);
}

fn momentum(rt: &mut Runtime<Lyra>, at: (f32, f32), dx: f32, dy: f32, phase: GesturePhase) {
    rt.wheel_event(
        WheelEvent::new(dx, dy)
            .at(at.0, at.1)
            .momentum(true)
            .precise(true)
            .phase(phase),
    );
    rt.frame(0.016);
}

fn cancel_wheel(rt: &mut Runtime<Lyra>, at: (f32, f32)) {
    rt.wheel_event(
        WheelEvent::new(0.0, 0.0)
            .at(at.0, at.1)
            .precise(true)
            .phase(Ended)
            .cancelled(true),
    );
    rt.frame(0.016);
}

fn scroll_y(rt: &Runtime<Lyra>, key: &str) -> f64 {
    rt.scroll_offset_f64(key).map_or(0.0, |s| s.1)
}

fn mini_runtime(style: crate::ui::mini::MiniStyle, panel: Panel, reduced: bool) -> Runtime<Lyra> {
    let mut app = Lyra::new(Backend::mock(), Saved::default());
    app.sync = true;
    app.boot();
    app.reduce_motion = reduced;
    app.load_album("album-0");
    app.play_album("album-0", Start::Track(0));
    // Pad the queue so `"drawer-scroll"` overflows in both Square and Strip drawers.
    let extra: Vec<_> = (0..30)
        .map(|i| lyra_core::Track {
            id: format!("q-extra-{i}"),
            title: format!("Queue Track {i}"),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            duration_ms: 180_000,
            ..Default::default()
        })
        .collect();
    app.play_tracks(extra, Start::Track(0));
    app.mini.active = true;
    app.mini.style = style;
    app.mini.panel = panel;
    let size = app.mini.target_size();
    let mut rt = Runtime::new(app, view, size, Env::default());
    rt.frame(0.0);
    settled(&mut rt);
    rt
}

fn install_long_lyrics(rt: &mut Runtime<Lyra>, synced: bool) {
    let id = rt.state.now.as_ref().unwrap().id.clone();
    let lines = (0..40)
        .map(|i| lyra_core::LyricLine {
            start_ms: i * 4_000,
            end_ms: i * 4_000 + 3_500,
            text: format!("Line {i} of a long song that definitely overflows the lyric viewport"),
            words: Vec::new(),
            background: false,
            agent: None,
            pronunciation: None,
            translation: None,
        })
        .collect();
    rt.update(|s, _| {
        s.lyrics.insert(
            id,
            crate::app::Load::Ready(lyra_core::Lyrics {
                synced,
                lines,
                ..Default::default()
            }),
        );
    });
    settled(rt);
}

#[test]
fn history_swipe_momentum_does_not_scroll_destination_and_new_touch_works_at_once() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    settled(&mut rt);
    assert_eq!(rt.state.page, Page::Library(LibTab::Albums));
    // `(770.0, 84.0)` sits over `"scroll"` on both Home and Albums with no horizontal shelf.
    let at = (770.0, 84.0);

    // Swipe right back to Home, followed immediately by diagonal OS momentum.
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, mm(24.0), -8.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert_eq!(rt.state.page, Page::Home);
    momentum(&mut rt, at, 60.0, -45.0, Began);
    momentum(&mut rt, at, 35.0, -55.0, Moved);
    momentum(&mut rt, at, 15.0, -30.0, Moved);
    momentum(&mut rt, at, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&rt, "scroll").abs() < 0.01,
        "momentum after history swipe scrolled destination: {}",
        scroll_y(&rt, "scroll")
    );

    // A new vertical touch right after momentum ends must work at once.
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, 0.0, -48.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&rt, "scroll") >= 47.0,
        "new touch after momentum must scroll at once: {}",
        scroll_y(&rt, "scroll")
    );

    // Clear Rune's 50 ms AppKit MOMENTUM_GAP after the vertical scroll's Ended,
    // then start a forward swipe and interrupt its momentum mid-coast with a new touch.
    for _ in 0..4 {
        rt.frame(0.02);
    }
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, -mm(24.0), -6.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert_eq!(rt.state.page, Page::Library(LibTab::Albums));
    momentum(&mut rt, at, -50.0, -40.0, Began);
    momentum(&mut rt, at, -30.0, -40.0, Moved);
    assert!(scroll_y(&rt, "scroll").abs() < 0.01);
    // Interrupt momentum before its Ended with a fresh swipe back to Home (0 ms gap!).
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, mm(24.0), 0.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert_eq!(rt.state.page, Page::Home);

    // Even with no OS momentum after a swipe, a new touch after MOMENTUM_GAP (0.05 s)
    // and still inside MOMENTUM_WINDOW (0.25 s) must scroll immediately.
    for _ in 0..4 {
        rt.frame(0.02);
    }
    let before = scroll_y(&rt, "scroll");
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, 0.0, -32.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&rt, "scroll") >= before + 31.0,
        "new touch after swipe without momentum must work at once: before={before}, after={}",
        scroll_y(&rt, "scroll")
    );
}

/// An unphased swipe committed by the `BURST` timeout must also swallow trailing momentum.
#[cfg(target_os = "linux")]
#[test]
fn x11_history_swipe_momentum_does_not_scroll_destination() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    settled(&mut rt);
    assert_eq!(rt.state.page, Page::Library(LibTab::Albums));
    wheel_unphased(&mut rt, (760.0, 360.0), mm(24.0), -4.0);
    for _ in 0..10 {
        rt.frame(0.02);
    }
    rt.update(|s, tx| {
        let now = tx.clock();
        s.tick_gestures(now, tx);
    });
    rt.frame(0.016);
    assert_eq!(rt.state.page, Page::Home);
    let home_y = scroll_y(&rt, "scroll");
    momentum(&mut rt, (760.0, 84.0), 40.0, -60.0, Moved);
    momentum(&mut rt, (760.0, 84.0), 20.0, -40.0, Moved);
    assert!(
        (scroll_y(&rt, "scroll") - home_y).abs() < 0.01,
        "unphased momentum after BURST-committed swipe scrolled destination: before={home_y}, after={}",
        scroll_y(&rt, "scroll")
    );
}

#[test]
fn dismissed_panel_and_mini_drawer_momentum_do_not_scroll_underlying_views() {
    // 1. Dismiss main Inspector over Home (even with empty back/fwd history!).
    let mut rt = player(PlaybarStyle::Floating, false);
    assert!(rt.state.back.is_empty() && rt.state.fwd.is_empty());
    rt.click("lyrics-toggle");
    settled(&mut rt);
    let insp = center(&rt, "inspector");
    wheel(&mut rt, insp, 0.0, 0.0, Began);
    wheel(&mut rt, insp, mm(24.0), -6.0, Moved);
    wheel(&mut rt, insp, 0.0, 0.0, Ended);
    assert_eq!(rt.state.panel, Panel::None);
    momentum(&mut rt, insp, 55.0, -60.0, Began);
    momentum(&mut rt, insp, 30.0, -50.0, Moved);
    momentum(&mut rt, insp, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&rt, "scroll").abs() < 0.01,
        "dismissed inspector momentum scrolled page behind it: {}",
        scroll_y(&rt, "scroll")
    );

    // 2. Dismiss Sidebar via swipe + diagonal momentum.
    let sb = (92.0, 320.0);
    wheel(&mut rt, sb, 0.0, 0.0, Began);
    wheel(&mut rt, sb, -mm(24.0), -6.0, Moved);
    wheel(&mut rt, sb, 0.0, 0.0, Ended);
    assert!(!rt.state.sidebar_open);
    momentum(&mut rt, sb, -50.0, -60.0, Began);
    momentum(&mut rt, sb, -25.0, -45.0, Moved);
    momentum(&mut rt, sb, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&rt, "scroll").abs() < 0.01,
        "dismissed sidebar momentum scrolled page behind it: {}",
        scroll_y(&rt, "scroll")
    );

    // 3. MiniPlayer Strip drawer switch + diagonal momentum must not scroll Queue.
    let mut mini = mini_runtime(crate::ui::mini::MiniStyle::Strip, Panel::Lyrics, false);
    let dr = center(&mini, "mini-drawer");
    wheel(&mut mini, dr, 0.0, 0.0, Began);
    wheel(&mut mini, dr, -mm(24.0), -6.0, Moved);
    wheel(&mut mini, dr, 0.0, 0.0, Ended);
    assert_eq!(mini.state.mini.panel, Panel::Queue);
    momentum(&mut mini, dr, -40.0, -60.0, Began);
    momentum(&mut mini, dr, -20.0, -40.0, Moved);
    momentum(&mut mini, dr, 0.0, 0.0, Ended);
    assert!(
        scroll_y(&mini, "drawer-scroll").abs() < 0.01,
        "mini drawer swipe momentum scrolled Queue: {}",
        scroll_y(&mini, "drawer-scroll")
    );
}

#[test]
fn cancelled_and_invalidated_pans_return_presented_geometry_to_rest() {
    for reduced in [false, true] {
        let mut rt = player(PlaybarStyle::Floating, reduced);
        rt.click("nav-albums");
        rt.click("queue-toggle");
        settled(&mut rt);

        // 1. History pan cancelled -> presented "content" returns to rest.
        let content_rest = rect(&rt, "content");
        let content_at = (700.0, 360.0);
        wheel(&mut rt, content_at, 0.0, 0.0, Began);
        wheel(&mut rt, content_at, mm(22.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&rt, "content")[0] > content_rest[0] + 20.0);
        }
        cancel_wheel(&mut rt, content_at);
        settled(&mut rt);
        near(rect(&rt, "content"), content_rest);

        // 2. Sidebar pan cancelled -> presented "sidebar" returns to rest.
        let sidebar_rest = rect(&rt, "sidebar");
        let sidebar_at = (92.0, 320.0);
        wheel(&mut rt, sidebar_at, 0.0, 0.0, Began);
        wheel(&mut rt, sidebar_at, -mm(14.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&rt, "sidebar")[0] < sidebar_rest[0] - 10.0);
        }
        cancel_wheel(&mut rt, sidebar_at);
        settled(&mut rt);
        near(rect(&rt, "sidebar"), sidebar_rest);

        // 3. Inspector pan cancelled -> presented "drawer-scroll" returns to rest.
        let drawer_rest = rect(&rt, "drawer-scroll");
        let drawer_at = center(&rt, "drawer-scroll");
        wheel(&mut rt, drawer_at, 0.0, 0.0, Began);
        wheel(&mut rt, drawer_at, mm(14.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&rt, "drawer-scroll")[0] > drawer_rest[0] + 10.0);
        }
        cancel_wheel(&mut rt, drawer_at);
        settled(&mut rt);
        near(rect(&rt, "drawer-scroll"), drawer_rest);

        // 4. Player pan cancelled -> presented "bar-now" returns to rest.
        let player_rest = rect(&rt, "bar-now");
        let player_at = center(&rt, "bar-meta");
        wheel(&mut rt, player_at, 0.0, 0.0, Began);
        wheel(&mut rt, player_at, -mm(14.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&rt, "bar-now")[0] < player_rest[0] - 3.0);
        }
        cancel_wheel(&mut rt, player_at);
        settled(&mut rt);
        near(rect(&rt, "bar-now"), player_rest);

        // 5. Volume pan cancelled -> presented "vol-knob" returns to rest (even in Reduce Motion).
        let knob_rest = rect(&rt, "vol-knob");
        let vol_at = center(&rt, "vol-hit");
        wheel(&mut rt, vol_at, 0.0, 0.0, Began);
        wheel(&mut rt, vol_at, -mm(24.0), 0.0, Moved);
        assert!(
            rect(&rt, "vol-knob")[0] < knob_rest[0] - 5.0,
            "volume knob should preview left before cancel"
        );
        cancel_wheel(&mut rt, vol_at);
        settled(&mut rt);
        near(rect(&rt, "vol-knob"), knob_rest);

        // 6. Player pan invalidated mid-gesture by a track change, then normal Ended.
        wheel(&mut rt, player_at, 0.0, 0.0, Began);
        wheel(&mut rt, player_at, -mm(14.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&rt, "bar-now")[0] < player_rest[0] - 3.0);
        }
        rt.update(|s, _| s.next());
        rt.frame(0.016);
        wheel(&mut rt, player_at, 0.0, 0.0, Ended);
        settled(&mut rt);
        near(rect(&rt, "bar-now"), player_rest);

        // 7. MiniPlayer Square pan cancelled -> presented "mini-song" returns to rest.
        let mut mini = mini_runtime(crate::ui::mini::MiniStyle::Square, Panel::None, reduced);
        let song_rest = rect(&mini, "mini-song");
        let song_at = center(&mini, "mini-song");
        wheel(&mut mini, song_at, 0.0, 0.0, Began);
        wheel(&mut mini, song_at, -mm(14.0), 0.0, Moved);
        if !reduced {
            assert!(rect(&mini, "mini-song")[0] < song_rest[0] - 3.0);
        }
        cancel_wheel(&mut mini, song_at);
        settled(&mut mini);
        near(rect(&mini, "mini-song"), song_rest);
    }
}

fn assert_vertical_scroll_intact(rt: &mut Runtime<Lyra>, at: (f32, f32), viewport: &str) {
    // 1. Phased pure vertical: immediate response on first delta, zero points lost.
    let s0 = scroll_y(rt, viewport);
    wheel(rt, at, 0.0, 0.0, Began);
    wheel(rt, at, 0.0, -3.0, Moved);
    assert!(
        scroll_y(rt, viewport) >= s0 + 2.9,
        "{viewport} phased pure vertical delayed on first delta: before={s0}, after={}",
        scroll_y(rt, viewport)
    );
    wheel(rt, at, 0.0, -17.0, Moved);
    wheel(rt, at, 0.0, 0.0, Ended);
    assert!(
        (scroll_y(rt, viewport) - (s0 + 20.0)).abs() < 0.25,
        "{viewport} phased pure vertical lost points: before={s0}, after={}",
        scroll_y(rt, viewport)
    );

    // 2. Unphased pure vertical: immediate response, zero points lost.
    for _ in 0..8 {
        rt.frame(0.02);
    }
    let s1 = scroll_y(rt, viewport);
    wheel_unphased(rt, at, 0.0, -3.0);
    assert!(
        scroll_y(rt, viewport) >= s1 + 2.9,
        "{viewport} unphased pure vertical delayed: before={s1}, after={}",
        scroll_y(rt, viewport)
    );
    wheel_unphased(rt, at, 0.0, -17.0);
    assert!(
        (scroll_y(rt, viewport) - (s1 + 20.0)).abs() < 0.25,
        "{viewport} unphased pure vertical lost points: before={s1}, after={}",
        scroll_y(rt, viewport)
    );

    // 3. Phased vertical preceded by horizontal-leaning touchdown wobble:
    //    must not lock horizontal AND must preserve every held vertical point.
    for _ in 0..8 {
        rt.frame(0.02);
    }
    let s2 = scroll_y(rt, viewport);
    wheel(rt, at, 0.0, 0.0, Began);
    wheel(rt, at, 1.5, -0.8, Moved);
    wheel(rt, at, 0.0, -12.0, Moved);
    wheel(rt, at, 0.0, -8.0, Moved);
    wheel(rt, at, 0.0, 0.0, Ended);
    assert!(
        (scroll_y(rt, viewport) - (s2 + 20.8)).abs() < 0.25,
        "{viewport} phased wobble vertical lost opening points: before={s2}, after={}",
        scroll_y(rt, viewport)
    );

    // 4. Unphased vertical preceded by horizontal-leaning touchdown wobble:
    //    must not lock horizontal AND must preserve every held vertical point.
    for _ in 0..8 {
        rt.frame(0.02);
    }
    let s3 = scroll_y(rt, viewport);
    wheel_unphased(rt, at, 1.5, -0.8);
    wheel_unphased(rt, at, 0.0, -12.0);
    wheel_unphased(rt, at, 0.0, -8.0);
    assert!(
        (scroll_y(rt, viewport) - (s3 + 20.8)).abs() < 0.25,
        "{viewport} unphased wobble vertical lost opening points: before={s3}, after={}",
        scroll_y(rt, viewport)
    );
}

#[test]
fn vertical_scrolling_never_eaten_or_loses_opening_points_across_surfaces() {
    let mut rt = player(PlaybarStyle::Floating, false);
    // Populate enough playlists, library songs, and queue items so every viewport genuinely scrolls.
    rt.update(|s, _| {
        let playlists: Vec<_> = (0..35)
            .map(|i| lyra_core::Playlist {
                id: format!("p.scroll-{i}"),
                title: format!("Playlist {i}"),
                is_library: true,
                ..Default::default()
            })
            .collect();
        s.lib_playlists = crate::app::Load::Ready(playlists);
        let tracks: Vec<_> = (0..40)
            .map(|i| lyra_core::Track {
                id: format!("t-scroll-{i}"),
                title: format!("Track {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 180_000,
                ..Default::default()
            })
            .collect();
        s.lib_songs = crate::app::Load::Ready(tracks.clone());
        s.play_tracks(tracks, Start::Track(0));
    });
    // Navigate to Library Songs (no horizontal shelves) so Surface::History is active with non-empty back stack.
    rt.click("nav-songs");
    rt.click("queue-toggle");
    settled(&mut rt);

    // Surface::History ("scroll")
    let content_x = rect(&rt, "content")[0];
    assert_vertical_scroll_intact(&mut rt, (600.0, 420.0), "scroll");
    assert_eq!(rt.state.page, Page::Library(LibTab::Songs));
    assert!((rect(&rt, "content")[0] - content_x).abs() < 0.5);

    // Surface::Sidebar ("sidebar-scroll")
    let sidebar_x = rect(&rt, "sidebar")[0];
    let sb_at = center(&rt, "sidebar-scroll");
    assert_vertical_scroll_intact(&mut rt, sb_at, "sidebar-scroll");
    assert!(rt.state.sidebar_open);
    assert!((rect(&rt, "sidebar")[0] - sidebar_x).abs() < 0.5);

    // Surface::Inspector in main window ("drawer-scroll")
    let insp_at = center(&rt, "drawer-scroll");
    assert_vertical_scroll_intact(&mut rt, insp_at, "drawer-scroll");
    assert_eq!(rt.state.panel, Panel::Queue);

    // Surface::Player: vertical scroll (phased or unphased, with or without wobble)
    // must never change track or displace "bar-now".
    let song = rt.state.now.as_ref().unwrap().id.clone();
    let bar_x = rect(&rt, "bar-now")[0];
    let bar_at = center(&rt, "bar-meta");
    wheel(&mut rt, bar_at, 0.0, 0.0, Began);
    wheel(&mut rt, bar_at, 1.5, -0.8, Moved);
    wheel(&mut rt, bar_at, 0.0, -40.0, Moved);
    wheel(&mut rt, bar_at, 0.0, 0.0, Ended);
    wheel_unphased(&mut rt, bar_at, 1.5, -0.8);
    wheel_unphased(&mut rt, bar_at, 0.0, -40.0);
    assert_eq!(rt.state.now.as_ref().unwrap().id, song);
    assert!((rect(&rt, "bar-now")[0] - bar_x).abs() < 0.5);

    // MiniPlayer Square Queue ("drawer-scroll")
    let mut sq_q = mini_runtime(crate::ui::mini::MiniStyle::Square, Panel::Queue, false);
    let sq_q_at = center(&sq_q, "drawer-scroll");
    assert_vertical_scroll_intact(&mut sq_q, sq_q_at, "drawer-scroll");

    // MiniPlayer Square Synced Lyrics ("fs-lyric-scroll")
    let mut sq_sync = mini_runtime(crate::ui::mini::MiniStyle::Square, Panel::Lyrics, false);
    install_long_lyrics(&mut sq_sync, true);
    let sq_sync_at = center(&sq_sync, crate::ui::lyrics::FS_SCROLL);
    assert_vertical_scroll_intact(&mut sq_sync, sq_sync_at, crate::ui::lyrics::FS_SCROLL);

    // MiniPlayer Square Unsynced Lyrics ("fs-lyrics-plain")
    let mut sq_plain = mini_runtime(crate::ui::mini::MiniStyle::Square, Panel::Lyrics, false);
    install_long_lyrics(&mut sq_plain, false);
    let sq_plain_at = center(&sq_plain, "fs-lyrics-plain");
    assert_vertical_scroll_intact(&mut sq_plain, sq_plain_at, "fs-lyrics-plain");

    // MiniPlayer Strip Queue ("drawer-scroll") and Lyrics ("drawer-scroll")
    let mut strip_q = mini_runtime(crate::ui::mini::MiniStyle::Strip, Panel::Queue, false);
    let strip_q_at = center(&strip_q, "drawer-scroll");
    assert_vertical_scroll_intact(&mut strip_q, strip_q_at, "drawer-scroll");

    let mut strip_ly = mini_runtime(crate::ui::mini::MiniStyle::Strip, Panel::Lyrics, false);
    install_long_lyrics(&mut strip_ly, false);
    let strip_ly_at = center(&strip_ly, "drawer-scroll");
    assert_vertical_scroll_intact(&mut strip_ly, strip_ly_at, "drawer-scroll");
}

#[test]
fn axis_stays_locked_across_zero_crossing_on_swipe_seek_and_volume() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.update(|s, _| {
        s.toggle_play();
        s.seek_ms(60_000.0);
        let tracks: Vec<_> = (0..40)
            .map(|i| lyra_core::Track {
                id: format!("t-zc-{i}"),
                title: format!("Track {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 180_000,
                ..Default::default()
            })
            .collect();
        s.lib_songs = crate::app::Load::Ready(tracks);
    });
    rt.click("nav-songs");
    settled(&mut rt);

    // 1. Horizontal swipe reversing back through 0 must keep horizontal axis and not scroll vertically.
    let at = (600.0, 420.0);
    let s0 = scroll_y(&rt, "scroll");
    let content_x = rect(&rt, "content")[0];
    wheel(&mut rt, at, 0.0, 0.0, Began);
    wheel(&mut rt, at, mm(8.0), 0.0, Moved);
    assert!(rect(&rt, "content")[0] > content_x + 10.0);
    wheel(&mut rt, at, -mm(8.0), 0.0, Moved); // distance == 0.0
    wheel(&mut rt, at, -1.0, -24.0, Moved); // vertical wobble after zero crossing
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    settled(&mut rt);
    assert!(
        (scroll_y(&rt, "scroll") - s0).abs() < 0.01,
        "mid-swipe zero-crossing leaked into vertical scroll: {}",
        scroll_y(&rt, "scroll")
    );

    // 2. Volume horizontal lock must survive reversing back through 0.
    let vol_at = center(&rt, "vol-hit");
    let v0 = rt.state.volume;
    wheel(&mut rt, vol_at, 0.0, 0.0, Began);
    wheel(&mut rt, vol_at, -mm(7.5), 0.0, Moved);
    assert!((rt.state.volume - (v0 - 0.1)).abs() < 0.01);
    wheel(&mut rt, vol_at, mm(6.0), 0.0, Moved); // distance == 0.0
    wheel(&mut rt, vol_at, 0.0, -60.0, Moved); // purely vertical delta must be ignored
    assert!(
        (rt.state.volume - v0).abs() < 0.005,
        "volume flipped axis across zero crossing: v0={v0}, now={}",
        rt.state.volume
    );
    wheel(&mut rt, vol_at, -mm(6.0), 0.0, Moved);
    assert!((rt.state.volume - (v0 - 0.1)).abs() < 0.01);
    cancel_wheel(&mut rt, vol_at);
    settled(&mut rt);

    // 3. Seek horizontal lock must survive reversing back through 0.
    let seek_at = center(&rt, "np-progress");
    let f0 = rt.state.progress.bar().get();
    wheel(&mut rt, seek_at, 0.0, 0.0, Began);
    wheel(&mut rt, seek_at, mm(13.5), 0.0, Moved);
    assert!(rt.state.progress.bar().get() > f0 + 0.08);
    wheel(&mut rt, seek_at, -mm(12.0), 0.0, Moved); // distance == 0.0
    wheel(&mut rt, seek_at, 0.0, -120.0, Moved); // purely vertical delta must be ignored
    assert!(
        (rt.state.progress.bar().get() - f0).abs() < 0.005,
        "seek flipped axis across zero crossing: f0={f0}, now={}",
        rt.state.progress.bar().get()
    );
    wheel(&mut rt, seek_at, mm(12.0), 0.0, Moved);
    assert!(rt.state.progress.bar().get() > f0 + 0.08);
    cancel_wheel(&mut rt, seek_at);
}

#[test]
fn sidebar_swipe_does_not_dismiss_while_search_input_is_focused() {
    let mut rt = player(PlaybarStyle::Floating, false);
    settled(&mut rt);
    let rest = rect(&rt, "sidebar");
    rt.click("search-input");
    rt.frame(0.02);
    let sb = (92.0, 320.0);
    swipe(&mut rt, sb, -mm(28.0));
    assert!(
        rt.state.sidebar_open,
        "focused search input must block phased sidebar swipe"
    );
    near(rect(&rt, "sidebar"), rest);
    assert!(rt.find("search-input").is_some());

    // Unphased swipe must also be blocked while focused.
    wheel_unphased(&mut rt, sb, -mm(28.0), 0.0);
    rt.update(|s, tx| {
        s.tick_gestures(1.0, tx);
    });
    rt.frame(0.02);
    assert!(
        rt.state.sidebar_open,
        "focused search input must block unphased sidebar swipe"
    );
}

#[test]
fn volume_pan_restores_initial_volume_when_bit_perfect_turns_on_mid_gesture() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.update(|s, _| s.set_volume(0.8));
    settled(&mut rt);
    let knob_rest = rect(&rt, "vol-knob");
    let vol_at = center(&rt, "vol-hit");

    wheel(&mut rt, vol_at, 0.0, 0.0, Began);
    wheel(&mut rt, vol_at, -mm(24.0), 0.0, Moved);
    assert!(rt.state.volume < 0.5, "volume should preview down");

    // Flip bit-perfect on mid-gesture and end the pan.
    rt.update(|s, _| s.bit_perfect = true);
    rt.frame(0.016);
    wheel(&mut rt, vol_at, 0.0, 0.0, Ended);
    assert!(
        (rt.state.volume - 0.8).abs() < 0.001,
        "volume must revert to initial 0.8 even under bit-perfect, got {}",
        rt.state.volume
    );

    // Turning bit-perfect back off must show the knob back at 0.8.
    rt.update(|s, _| s.bit_perfect = false);
    settled(&mut rt);
    near(rect(&rt, "vol-knob"), knob_rest);

    // Also verify the tick_gestures invalidation path.
    wheel(&mut rt, vol_at, 0.0, 0.0, Began);
    wheel(&mut rt, vol_at, -mm(24.0), 0.0, Moved);
    assert!(rt.state.volume < 0.5);
    rt.update(|s, tx| {
        s.bit_perfect = true;
        s.tick_gestures(0.5, tx);
    });
    assert!(
        (rt.state.volume - 0.8).abs() < 0.001,
        "tick_gestures invalidation must revert volume under bit-perfect, got {}",
        rt.state.volume
    );
}

#[test]
fn unphased_wheel_pinch_survives_immediate_navigation_and_blur() {
    let mut rt = player(PlaybarStyle::Floating, false);
    rt.click("nav-albums");
    settled(&mut rt);
    let art_at = |rt: &Runtime<Lyra>| {
        let e = rt
            .elements()
            .into_iter()
            .find(|e| {
                e.key.as_deref() == Some("art") && e.path.contains("lib-albums") && !e.exiting
            })
            .unwrap();
        (e.rect[0] + 32.0, e.rect[1] + 32.0)
    };
    let (x, y) = art_at(&rt);

    // Discrete Ctrl+Wheel notch: immediately navigate away before BURST (160 ms) elapses.
    rt.magnify_event(MagnifyEvent::new(0.2).wheel(true).ticks(Some(1.0)).at(x, y));
    rt.frame(0.016);
    assert_eq!(rt.state.library_sort.grid_zoom, 1);
    rt.click("nav-home");
    rt.update(|s, tx| {
        s.tick_gestures(0.05, tx);
    });
    settled(&mut rt);
    assert_eq!(
        rt.state.library_sort.grid_zoom, 1,
        "immediate navigation must not revert discrete Ctrl+Wheel zoom"
    );

    // Another Ctrl+Wheel notch followed immediately by window blur (cancel_gestures).
    rt.click("nav-albums");
    settled(&mut rt);
    let (x, y) = art_at(&rt);
    rt.magnify_event(MagnifyEvent::new(0.2).wheel(true).ticks(Some(1.0)).at(x, y));
    rt.frame(0.016);
    assert_eq!(rt.state.library_sort.grid_zoom, 2);
    rt.update(|s, tx| s.cancel_gestures(tx));
    settled(&mut rt);
    assert_eq!(
        rt.state.library_sort.grid_zoom, 2,
        "window blur must not revert discrete Ctrl+Wheel zoom"
    );

    // In contrast, a phased trackpad pinch cancelled on blur still reverts cleanly.
    rt.magnify_event(MagnifyEvent::new(0.0).at(x, y).phase(Began));
    rt.frame(0.016);
    rt.magnify_event(MagnifyEvent::new(-0.22).at(x, y).phase(Moved));
    rt.frame(0.016);
    assert_eq!(rt.state.library_sort.grid_zoom, 1);
    rt.update(|s, tx| s.cancel_gestures(tx));
    settled(&mut rt);
    assert_eq!(
        rt.state.library_sort.grid_zoom, 2,
        "cancelled phased pinch must revert to pre-pinch zoom"
    );
}

fn volume_and_seek(rt: &Runtime<Lyra>) -> (f32, f64) {
    (rt.state.volume, rt.state.progress.position_ms(0.0))
}

/// Paused on a page with songs to scroll and somewhere to go back to.
fn paused_on_songs(style: PlaybarStyle) -> Runtime<Lyra> {
    let mut rt = player(style, false);
    rt.update(|s, _| {
        let tracks: Vec<_> = (0..60)
            .map(|i| lyra_core::Track {
                id: format!("t-{i}"),
                title: format!("Track {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_ms: 180_000,
                ..Default::default()
            })
            .collect();
        s.lib_songs = crate::app::Load::Ready(tracks);
        s.toggle_play();
        s.set_volume(0.5);
        s.seek_ms(60_000.0);
    });
    rt.click("nav-songs");
    settled(&mut rt);
    rt
}

fn song(rt: &Runtime<Lyra>) -> String {
    rt.state.now.as_ref().unwrap().id.clone()
}

/// Lets an unphased contact end, as the window's own wake does.
fn quiet(rt: &mut Runtime<Lyra>) {
    for _ in 0..12 {
        rt.frame(0.02);
        rt.update(|s, tx| {
            let now = tx.clock();
            s.tick_gestures(now, tx);
        });
    }
    settled(rt);
}

#[test]
fn vertical_scroll_over_volume_and_seek_scrolls_as_if_they_had_no_handler() {
    for style in [PlaybarStyle::Floating, PlaybarStyle::MacOs] {
        let mut rt = paused_on_songs(style);
        for key in ["vol-hit", "np-progress"] {
            let Some(at) = rt.presented(key).map(|_| center(&rt, key)) else {
                continue;
            };
            let start = volume_and_seek(&rt);
            // What a mouse wheel moves here is what Rune scrolls without a handler.
            let y = scroll_y(&rt, "scroll");
            from_known_device(
                &mut rt,
                WheelEvent::new(0.0, -120.0)
                    .at(at.0, at.1)
                    .notch(true)
                    .ticks(Some(-1.0)),
            );
            settled(&mut rt);
            let by_wheel = scroll_y(&rt, "scroll") - y;
            assert!((by_wheel - 120.0).abs() < 1.0, "{key}: wheel {by_wheel}");

            let y = scroll_y(&rt, "scroll");
            wheel(&mut rt, at, 0.0, -50.0, Began);
            assert_eq!(volume_and_seek(&rt), start, "{key} moved at touchdown");
            wheel(&mut rt, at, 4.0, -70.0, Moved);
            assert_eq!(volume_and_seek(&rt), start);
            assert!(rt.state.progress.scrub.is_none());
            wheel(&mut rt, at, 0.0, 0.0, Ended);
            settled(&mut rt);
            let by_fingers = scroll_y(&rt, "scroll") - y;
            assert!(
                (by_fingers - by_wheel).abs() < 1.0,
                "{key}: fingers {by_fingers}, wheel {by_wheel}"
            );

            for _ in 0..4 {
                wheel_unphased(&mut rt, at, 0.0, -mm(1.0));
            }
            quiet(&mut rt);
            assert_eq!(volume_and_seek(&rt), start, "{key} followed an X11 scroll");
        }
    }
}

#[test]
fn regression_vertical_scroll_preserves_opening_delta_over_playback_controls() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    for key in ["vol-hit", "np-progress"] {
        let at = center(&rt, key);
        let y = scroll_y(&rt, "scroll");
        wheel(&mut rt, at, 0.0, 0.0, Began);
        // Mostly sideways, but still too short to grab the control.
        wheel(&mut rt, at, mm(1.2), -mm(0.6), Moved);
        wheel(&mut rt, at, 0.0, -mm(3.0), Moved);
        wheel(&mut rt, at, 0.0, 0.0, Ended);
        quiet(&mut rt);
        let travel = scroll_y(&rt, "scroll") - y;
        assert!(
            (travel - f64::from(mm(3.6))).abs() < 0.25,
            "{key} scrolled {travel} points"
        );
    }
}

#[test]
fn a_tiny_sideways_movement_on_volume_and_seek_commits_nothing() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let start = volume_and_seek(&rt);
    for key in ["vol-hit", "np-progress"] {
        let at = center(&rt, key);
        wheel(&mut rt, at, mm(0.3), 0.0, Began);
        wheel(&mut rt, at, mm(1.0), 0.0, Moved);
        assert!(rt.state.progress.scrub.is_none());
        assert_eq!(rt.state.volume, start.0);
        wheel(&mut rt, at, 0.0, 0.0, Ended);
        settled(&mut rt);
        assert_eq!(volume_and_seek(&rt), start);
    }
}

/// A mouse wheel turned sideways by `ticks_x` detents.
fn wheel_line(rt: &mut Runtime<Lyra>, at: (f32, f32), ticks_x: f32, notch: bool, precise: bool) {
    from_known_device(
        rt,
        WheelEvent::new(ticks_x * 120.0, 0.0)
            .at(at.0, at.1)
            .notch(notch)
            .precise(precise)
            .ticks((!precise).then_some(0.0))
            .ticks_x((!precise).then_some(ticks_x)),
    );
}

#[test]
fn no_mouse_wheel_swipes() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let at = center(&rt, "bar-meta");
    let first = song(&rt);
    // Tilt, high-resolution and free-spinning wheels, then a wheel an older
    // compositor sends as precise deltas without a touchdown.
    for (ticks_x, notch, precise) in [
        (-1.0, true, false),
        (-0.25, true, false),
        (-0.125, false, false),
        (-7.0 / 120.0, false, false),
        (-3.075, false, false),
        (-3.01, false, true),
    ] {
        for _ in 0..40 {
            wheel_line(&mut rt, at, ticks_x, notch, precise);
        }
        quiet(&mut rt);
        assert_eq!(song(&rt), first, "wheel {ticks_x} {notch} {precise}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn x11_touchpads_swipe_and_a_mouse_wheel_does_not_help_them() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let at = center(&rt, "bar-meta");
    let first = song(&rt);
    // A wheel used while fingers are still on an X11 touchpad must not
    // add to the pending swipe, even when Rune cannot mark it as a notch.
    wheel_unphased(&mut rt, at, -mm(16.0), 0.0);
    for _ in 0..8 {
        wheel_line(&mut rt, at, -0.25, false, false);
    }
    quiet(&mut rt);
    assert_eq!(song(&rt), first, "a wheel completed a touchpad swipe");

    let next = rt.state.queue.upcoming(1)[0].id.clone();
    for _ in 0..5 {
        wheel_unphased(&mut rt, at, -mm(4.0), 1.0);
    }
    assert_eq!(song(&rt), first, "must wait for the end of the contact");
    quiet(&mut rt);
    assert_eq!(song(&rt), next);
}

/// Windows sends precise, phased events only for a precision touchpad. A free-spinning wheel,
/// and a touchpad whose driver imitates one, send `WM_MOUSEHWHEEL` in 120ths of a detent and
/// Rune does not know which device it was.
#[cfg(windows)]
#[test]
fn windows_wheel_messages_do_not_swipe_and_precision_touchpads_do() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let bar = center(&rt, "bar-meta");
    let page = (600.0, 420.0);
    let first = song(&rt);
    let next = rt.state.queue.upcoming(1)[0].id.clone();
    let message = |rt: &mut Runtime<Lyra>, at: (f32, f32), raw: i16| {
        let ticks_x = f32::from(raw) / 120.0;
        rt.wheel_event(
            WheelEvent::new(ticks_x * 120.0, 0.0)
                .at(at.0, at.1)
                .notch(ticks_x.fract() == 0.0)
                .ticks(Some(0.0))
                .ticks_x(Some(ticks_x)),
        );
        rt.frame(0.016);
    };
    for raw in [7, 30, 120, 369] {
        // Left on the player would play the next song. Right on the page would go back.
        for (at, raw) in [(bar, -raw), (page, raw)] {
            for _ in 0..40 {
                message(&mut rt, at, raw);
            }
            quiet(&mut rt);
            assert_eq!(song(&rt), first, "wheel message {raw}");
            assert_eq!(rt.state.page, Page::Library(LibTab::Songs));
        }
    }

    // A wheel message during a touchpad contact cancels its swipe.
    wheel(&mut rt, bar, -mm(8.0), 0.0, Began);
    wheel(&mut rt, bar, -mm(8.0), 0.0, Moved);
    assert_eq!(rt.state.gestures.pull(Surface::Player), -1.0);
    message(&mut rt, bar, -30);
    assert_eq!(rt.state.gestures.pull(Surface::Player), 0.0);
    wheel(&mut rt, bar, 0.0, 0.0, Ended);
    quiet(&mut rt);
    assert_eq!(song(&rt), first);

    swipe(&mut rt, bar, -mm(24.0));
    assert_eq!(song(&rt), next);
}

#[test]
fn a_contact_that_lost_its_song_does_not_skip_the_next_one() {
    for &phased in touchpads() {
        let mut rt = paused_on_songs(PlaybarStyle::Floating);
        let at = center(&rt, "bar-meta");
        let send = |rt: &mut Runtime<Lyra>, phase| {
            if phased {
                wheel(rt, at, -mm(7.0), 0.0, phase);
            } else {
                wheel_unphased(rt, at, -mm(7.0), 0.0);
            }
        };
        send(&mut rt, Began);
        send(&mut rt, Moved);
        // The song ends on its own while the fingers are down.
        rt.update(|s, _| s.next());
        let current = song(&rt);
        for _ in 0..6 {
            send(&mut rt, Moved);
            assert_eq!(rt.state.gestures.pull(Surface::Player), 0.0);
        }
        if phased {
            wheel(&mut rt, at, 0.0, 0.0, Ended);
        }
        quiet(&mut rt);
        assert_eq!(song(&rt), current, "phased {phased}");
        // The next contact counts again.
        send(&mut rt, Began);
        send(&mut rt, Moved);
        send(&mut rt, Moved);
        if phased {
            wheel(&mut rt, at, 0.0, 0.0, Ended);
        }
        quiet(&mut rt);
        assert_ne!(song(&rt), current, "phased {phased}");
    }
}

#[test]
fn a_contact_that_lost_its_page_or_panel_does_nothing_more() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let at = (600.0, 420.0);
    wheel(&mut rt, at, mm(5.0), 0.0, Began);
    rt.update(|s, _| s.go(Page::Library(LibTab::Albums)));
    for _ in 0..5 {
        wheel(&mut rt, at, mm(8.0), 0.0, Moved);
    }
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    settled(&mut rt);
    assert_eq!(rt.state.page, Page::Library(LibTab::Albums));

    // Closed under the fingers. The page behind must not take the contact.
    rt.click("lyrics-toggle");
    settled(&mut rt);
    let at = center(&rt, "inspector");
    wheel(&mut rt, at, mm(5.0), 0.0, Began);
    rt.update(|s, _| s.panel = Panel::None);
    settled(&mut rt);
    for _ in 0..5 {
        wheel(&mut rt, at, mm(8.0), 0.0, Moved);
    }
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    settled(&mut rt);
    assert_eq!(rt.state.page, Page::Library(LibTab::Albums));
    assert_eq!(rt.state.panel, Panel::None);
}

#[test]
fn a_swipe_on_a_disabled_seek_bar_does_not_reach_the_player() {
    let key = "np-progress";
    let no_duration = |s: &mut Lyra| s.progress.sync(0.0, 0.0, false, 0.0);
    let dragged = |s: &mut Lyra| s.progress.preview(0.4);
    for disable in [no_duration, dragged] {
        let mut rt = paused_on_songs(PlaybarStyle::Floating);
        let at = center(&rt, key);
        let first = song(&rt);
        rt.update(|s, _| disable(s));
        rt.frame(0.016);
        let scrub = rt.state.progress.scrub;
        let volume = rt.state.volume;
        wheel(&mut rt, at, -mm(1.0), 0.0, Began);
        for _ in 0..4 {
            wheel(&mut rt, at, -mm(8.0), 0.0, Moved);
        }
        wheel(&mut rt, at, 0.0, 0.0, Ended);
        settled(&mut rt);
        assert_eq!(song(&rt), first);
        assert_eq!(rt.state.progress.scrub, scrub);
        assert_eq!(rt.state.volume, volume);
        for _ in 0..5 {
            wheel_unphased(&mut rt, at, -mm(8.0), 0.0);
        }
        quiet(&mut rt);
        assert_eq!(song(&rt), first, "on X11");
    }
}

#[test]
fn a_modifier_or_a_mouse_wheel_cancels_the_swipe_for_good() {
    for &phased in touchpads() {
        for notch in [true, false] {
            let mut rt = paused_on_songs(PlaybarStyle::Floating);
            let at = center(&rt, "bar-meta");
            let rest = rect(&rt, "bar-now");
            let first = song(&rt);
            for i in 0..4 {
                if phased {
                    let phase = if i == 0 { Began } else { Moved };
                    wheel(&mut rt, at, -mm(8.0), 0.0, phase);
                } else {
                    wheel_unphased(&mut rt, at, -mm(8.0), 0.0);
                }
            }
            assert_eq!(rt.state.gestures.pull(Surface::Player), -1.0);
            let e = if notch {
                WheelEvent::new(0.0, -120.0)
                    .notch(true)
                    .ticks(Some(-1.0))
                    .ticks_x(Some(0.0))
            } else {
                WheelEvent::new(-9.0, 0.0)
                    .precise(true)
                    .mods(rune::Mods::SHIFT)
            };
            from_known_device(&mut rt, e.at(at.0, at.1));
            assert_eq!(rt.state.gestures.pull(Surface::Player), 0.0);
            if phased {
                wheel(&mut rt, at, 0.0, 0.0, Ended);
            }
            quiet(&mut rt);
            near(rect(&rt, "bar-now"), rest);
            assert_eq!(song(&rt), first, "phased {phased}, notch {notch}");
        }
    }
}

#[test]
fn a_flick_that_arrives_as_one_ended_event_counts() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    let at = center(&rt, "bar-meta");
    let next = rt.state.queue.upcoming(1)[0].id.clone();
    wheel(&mut rt, at, -mm(20.0), 0.0, Ended);
    settled(&mut rt);
    assert_eq!(song(&rt), next);
    wheel(&mut rt, at, -mm(10.0), 0.0, Ended);
    settled(&mut rt);
    assert_eq!(song(&rt), next, "a short flick is not a swipe");
}

#[test]
fn scrolling_works_right_after_a_cancelled_swipe_and_within_50_ms_of_a_lift() {
    let mut rt = paused_on_songs(PlaybarStyle::Floating);
    // As on Linux, where Rune makes the momentum itself.
    rt.set_trackpad_momentum(true);
    let at = (600.0, 420.0);
    wheel(&mut rt, at, mm(5.0), 0.0, Began);
    wheel(&mut rt, at, mm(5.0), 0.0, Moved);
    rt.update(|s, tx| s.cancel_gestures(tx));
    // Same contact: still ignored.
    let y = scroll_y(&rt, "scroll");
    wheel(&mut rt, at, mm(20.0), -40.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    assert_eq!(scroll_y(&rt, "scroll"), y);
    assert_eq!(rt.state.page, Page::Library(LibTab::Songs));
    // The next one, 16 ms later, scrolls from its first event.
    wheel(&mut rt, at, 0.0, -30.0, Began);
    assert!((scroll_y(&rt, "scroll") - (y + 30.0)).abs() < 0.5);
    wheel(&mut rt, at, 0.0, -30.0, Moved);
    assert!((scroll_y(&rt, "scroll") - (y + 60.0)).abs() < 0.5);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    // And a swipe 16 ms after a scroll is a swipe.
    wheel(&mut rt, at, mm(5.0), 0.0, Began);
    wheel(&mut rt, at, mm(15.0), 0.0, Moved);
    wheel(&mut rt, at, 0.0, 0.0, Ended);
    settled(&mut rt);
    assert_eq!(rt.state.page, Page::Home);
}
