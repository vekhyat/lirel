//! Lyra: a native Apple Music client.
//!
//! `lyra --mock` runs entirely on `lyra_core::mock`. Debug builds also take Rune's headless
//! flags (`--snap`, `--tree`, `--script`, `--scene`); see `crates/lyra-app/README.md`.
// Windows opens a terminal beside a program that doesn't say it needs none.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

/// A folder of Lyra's settings, as people find it.
macro_rules! settings_folder {
    ($name:literal) => {
        if cfg!(windows) {
            concat!(r"%APPDATA%\lyra\", $name)
        } else {
            concat!("~/.config/lyra/", $name)
        }
    };
}

#[macro_use]
mod i18n;

mod account;
mod app;
mod art;
mod automix;
mod backend;
mod crash;
mod custom_fonts;
mod custom_theme;
mod discord;
mod duplicates;
mod eq_profile;
mod icons;
mod keep_awake;
mod keys;
mod links;
mod motion;
mod notify;
mod play_stats;
mod progress;
mod queue;
mod recommend;
mod scenes;
mod scrobble_store;
mod search;
mod setup;
mod share;
mod smart_playlist;
mod sort;
mod station;
mod theme;
mod tray;
mod ui;
mod update;

use std::time::Duration;

use rune::{App, AppSpec, Titlebar, Tx, WindowPlacement};

use app::Lyra;
use backend::Backend;
use ui::mini::MiniStyle;

fn main() {
    // Install this before logging, runtime initialization or window setup so an early
    // panic is still recorded with allowlisted metadata only.
    crash::install(crash::default_log_path());
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    #[cfg(feature = "real")]
    lyra_player::init_runtime();
    #[cfg(all(target_os = "linux", feature = "real"))]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--check-animated-cover-decoder")
    {
        if motion::check_animated_decoder() {
            std::process::exit(0);
        }
        eprintln!("Lirel could not decode the animated-cover test clip.");
        std::process::exit(1);
    }

    rune::set_app_id(lyra_core::DESKTOP_ID);
    // Only arguments on these schemes are forwarded as links by Rune's single-instance IPC.
    // `https` is included for `--open https://music.apple.com/...`; it is not registered
    // as an operating-system handler here.
    rune::url_schemes(links::URL_SCHEMES);
    let headless = rune::is_headless();
    let extra = rune::extra_args();
    let mock =
        extra.iter().any(|a| a == "--mock") || (headless && !extra.iter().any(|a| a == "--real"));
    #[cfg(windows)]
    if !headless {
        notify::register();
    }
    theme::add_bundled_fonts();
    if !headless && !mock && !rune::single_instance(&instance_id()) {
        return;
    }
    // Start reading custom fonts before settings and snapshots load. The worker finishes
    // before the first frame so saved font choices paint without a fallback flash.
    let startup_fonts =
        (!headless && !mock).then(|| app::spawn_custom_font_scan(custom_fonts::fonts_dir(), false));
    // On restart, single_instance waits for the previous process to exit and
    // finish writing its settings.
    let saved = if headless {
        app::Saved::default()
    } else {
        app::load_saved()
    };
    let language = if headless {
        let asked = extra.iter().find_map(|a| a.strip_prefix("--lang="));
        Some(asked.unwrap_or(i18n::SOURCE))
    } else {
        None
    };
    i18n::apply(language);
    let launch_mini = !headless && saved.miniplayer;
    let initial_size = if launch_mini {
        app::scaled_size(
            match saved.miniplayer_style {
                MiniStyle::Square => ui::mini::SQUARE_SIZE,
                MiniStyle::Strip => ui::mini::STRIP_SIZE,
            },
            saved.zoom_percent,
        )
    } else {
        (1440.0, 900.0)
    };
    // The real zoom minimum is applied as soon as the window handle/placement tells us the
    // display work area; starting from no floor avoids opening a 200% window taller than a
    // small or scaled work area before that information is available.
    let min_size = (0.0, 0.0);
    let placement = if launch_mini {
        None
    } else {
        saved.window.map(|(x, y, w, h, maximized)| WindowPlacement {
            position: (x, y),
            content_position: (x, y),
            content_size: (w, h),
            scale: saved.window_scale.map(f64::from).unwrap_or(0.0),
            maximized,
            restore: maximized.then_some(((x, y), (w, h))),
            ..Default::default()
        })
    };

    let (sans, mono) = saved.interface_font.families();
    let spec = AppSpec {
        families: (sans.leak(), mono),
        min_size: Some(min_size),
        scenes: scenes::SCENES,
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(keys::on_key),
        ..AppSpec::without_init("Lirel", initial_size, ui::view)
    };
    // `own_frame` asks Rune to draw its own frame (caption buttons in the top bar, from the
    // desktop's button layout) on X11 and on Wayland compositors that draw a titlebar
    // themselves. Lyra requests it by default on COSMIC. Settings can change it. GNOME
    // Wayland gets Rune's frame either way. The frame is fixed when the window is created, and
    // `RUNE_LINUX_FRAME` overrides it. On KDE Plasma, Lyra draws Breeze's window buttons itself
    // (`ui::caption`).
    let frame = app::FrameLaunch::detect(saved.window_frame);
    let titlebar = if launch_mini {
        Titlebar::new(28.0).controls(false)
    } else {
        Titlebar::new(ui::TOP).controls(!frame.breeze())
    }
    .own_frame(frame.own_frame);
    let initial_scheme = if headless {
        saved.appearance.to_color_scheme()
    } else {
        custom_theme::initial_color_scheme(&saved)
    };
    let mut app = App::new(spec)
        .ambient_fps(saved.ambient_fps())
        .on_key_capture(keys::on_key_capture)
        .titlebar(titlebar)
        .color_scheme(initial_scheme)
        .on_placement(on_placement)
        .on_frame_landed(on_frame_landed)
        .on_focus(on_focus)
        .on_visibility(on_visibility)
        .on_open_url(app::on_open_url)
        // A second launch. Rune shows a hidden window; one that is only covered needs this.
        .on_reopen(|s, _, tx| {
            s.bring_window_forward(tx);
            false
        })
        // Covers handle.quit(), tx.quit() and the last window closing before _exit.
        .on_quit(|s, _| s.close_history())
        .menu_item(
            rune::MenuItem::new(tr!("action.new_playlist_menu"), new_playlist_action)
                .menu(tr!("menu.file"))
                .id("new-playlist")
                .key_equivalent("mod+n".parse().expect("mod+n"))
                .keys_first(),
        );
    #[cfg(windows)]
    let first_size = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        !launch_mini && placement.is_none(),
    ));
    if let Some(p) = placement {
        app = app.window_placement(p);
    }
    let handle = app.handle();
    if !headless {
        let wh_handle = handle.clone();
        app = app.on_window(move |wh| {
            // Windows opens the default size even on a screen that is smaller. Rune keeps a
            // resize inside the screen.
            #[cfg(windows)]
            if first_size.swap(false, std::sync::atomic::Ordering::AcqRel) {
                wh.resize_instant(initial_size);
                wh.center();
            }
            let wh = wh.clone();
            wh_handle.update_if(move |s, _| {
                s.set_window_handle(wh);
                false
            });
        });
    }
    let code = if headless {
        app.init(move || {
            let offline = saved.offline_mode;
            let mut s = Lyra::new(Backend::for_launch(mock, offline), saved);
            s.sync = true;
            s
        })
        .run();
        0
    } else {
        match app
            .init(move || {
                let offline = saved.offline_mode;
                let mut s = Lyra::new(Backend::for_launch(mock, offline), saved);
                if let Some(job) = startup_fonts {
                    s.finish_startup_custom_fonts(job);
                }
                s.sync = false;
                s.handle = Some(handle.clone());
                s.start_mpris(handle.clone());
                s.start_tray(handle);
                s
            })
            .try_run()
        {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("lyra: {err}");
                1
            }
        }
    };
    // Once FairPlay has loaded, its Android libraries hang in exit handlers, and C
    // destructors (such as aws-lc's global DRBG teardown) race live `rune-task` workers.
    #[cfg(feature = "real")]
    if !mock {
        lyra_player::exit(code);
    }
    if code != 0 {
        std::process::exit(code);
    }
}

/// Lyra writes its settings and history as whole files, so only one process may own a settings
/// folder. A second launch shows the first one's window. A copy with its own `XDG_CONFIG_HOME`
/// runs beside it, for testing: give it its own `XDG_STATE_HOME` too, where the history is.
fn instance_id() -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    dirs::config_dir().hash(&mut hasher);
    format!("{}-{:016x}", lyra_core::DESKTOP_ID, hasher.finish())
}

fn setup(s: &mut Lyra, waker: rune::Waker) {
    s.suggest.set_waker(waker.clone());
    s.searcher.set_waker(waker);
    // A headless scene has booted already. Booting again would load its pages anew.
    if !s.settings.restored {
        s.boot();
    }
}

fn poll(s: &mut Lyra, t: f64, tx: &mut Tx) -> bool {
    let shown = s.shown();
    // Rune reports `on_visibility` only after the first commit; a poll before that still
    // reads the live state through `tx.window_visible()`. Sync it before any playback or
    // animated-cover work so a startup-hidden window starts paused.
    s.sync_window_visibility(tx);
    s.sync_zoom_window_limits(tx);
    let mut changed = std::mem::take(&mut s.dirty);
    if !s.custom_fonts_loaded && !s.sync && !s.be.mock {
        s.load_custom_fonts(tx, false);
        changed = true;
    }
    s.close_hidden_menus();
    changed |= s.drain_search();
    changed |= s.drain_art();
    changed |= s.tick(t, tx);
    changed |= s.tick_gestures(t, tx);
    let rendering = s.render_active() && tx.window_visible();
    changed |= s.tick_downloads(tx);
    changed |= s.films.tick(tx, rendering);
    changed |= s.tick_updates(tx);
    s.tick_station(tx);
    if let Some(url) = s.drain_open_link() {
        let _ = share::safe_open_music_video_url(tx, &url);
    }
    changed |= s.tick_support(t, tx);
    s.tick_prefs(t, tx);
    s.sync_desktop(tx);
    s.animate_since(shown, tx);
    changed
}

fn on_focus(s: &mut Lyra, focused: bool, tx: &mut Tx) {
    s.set_window_focused(focused, tx);
}

fn on_visibility(s: &mut Lyra, visible: bool, tx: &mut Tx) {
    s.set_window_visible(visible, tx);
}

fn on_frame_landed(s: &mut Lyra, landed: rune::FrameLanded, tx: &mut Tx) {
    if !landed.superseded && s.pending_maximize && !s.mini.active {
        s.pending_maximize = false;
        if !tx.window_maximized() {
            tx.toggle_maximized();
        }
    }
}

fn on_placement(s: &mut Lyra, p: WindowPlacement, tx: &mut Tx) -> bool {
    if p.minimized || p.full_screen {
        return false;
    }
    s.apply_window_placement(p.logical_work_area().map(|(_, size)| size), &p, tx);
    if s.mini.active {
        // The compact window belongs to its current display; keep the saved normal-window
        // bounds untouched so leaving MiniPlayer still restores the user's main frame.
        return false;
    }
    if !p.maximized {
        s.window_border_offset = Some((
            p.content_position.0 - p.position.0,
            p.content_position.1 - p.position.1,
        ));
    }
    // Persist the outer origin and normal content size that `WindowPlacement` restores on
    // relaunch; while maximized, prefer Rune's `restore` rect so unmaximizing keeps prior bounds.
    // X11 has none, and there the maximized frame says which monitor the window is on.
    let prior = s.window.filter(|_| cfg!(windows));
    let kept_prior_bounds = p.maximized && p.restore.is_none() && prior.is_some();
    let ((x, y), (w, h)) = if p.maximized {
        p.restore.unwrap_or_else(|| {
            prior
                .map(|(rx, ry, rw, rh, _)| ((rx, ry), (rw, rh)))
                .unwrap_or((p.position, p.content_size))
        })
    } else {
        (p.position, p.content_size)
    };
    let scale = if !kept_prior_bounds && p.scale > 0.0 && p.scale.is_finite() {
        Some(p.scale as f32)
    } else {
        s.window_scale
    };
    let frame = Some((x, y, w, h, p.maximized));
    if s.window != frame || s.window_scale != scale {
        s.window = frame;
        s.window_scale = scale;
        // Coalesce a drag's stream of moves into one write after the drag settles.
        s.save_soon();
        tx.wake_after(Duration::from_millis(650));
    }
    false
}

fn new_playlist_action(s: &mut Lyra, tx: &mut Tx) {
    if s.new_playlist.is_none() {
        s.open_new_playlist(Vec::new());
        tx.focus("new-playlist-name", true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Saved;
    use crate::ui::mini::MiniStyle;

    #[test]
    fn saved_defaults_preserve_backwards_compatibility() {
        let saved: Saved = serde_json::from_str("{}").expect("empty json should use defaults");
        assert!(!saved.miniplayer);
        assert_eq!(saved.miniplayer_style, MiniStyle::Square);
        assert!(!saved.miniplayer_on_top);
        assert!(!saved.notifications);
    }

    #[test]
    fn visibility_and_focus_hooks_update_render_and_motion_gates() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let mut tx = Tx::default();
        assert!(app.window_visible && app.window_focused);
        assert!(app.render_active() && app.motion_allowed());

        on_visibility(&mut app, false, &mut tx);
        assert!(!app.window_visible);
        assert!(!app.render_active());
        assert!(!app.motion_allowed());

        on_focus(&mut app, false, &mut tx);
        on_focus(&mut app, true, &mut tx);
        assert!(!app.motion_allowed(), "focus while hidden stays paused");

        on_visibility(&mut app, true, &mut tx);
        assert!(app.window_visible && app.render_active());
        assert!(
            app.motion_allowed(),
            "showing a focused window resumes visual motion"
        );
        assert!(app.dirty, "showing marks the view for a restoring poll");

        on_focus(&mut app, false, &mut tx);
        assert!(app.render_active(), "unfocused windows still render");
        assert!(!app.motion_allowed(), "but pause continuous motion");
    }

    #[test]
    fn startup_hidden_poll_syncs_visibility_before_playback_and_film_work() {
        use rune::{Env, Runtime};
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.be.mock = false;
        app.animated_artwork_px = 486;
        app.status.state = lyra_core::PlayerState::Playing;
        app.lyrics_prep.set(true);
        app.settings.installing = true;
        let mut rt = Runtime::new(app, |_, _| rune::el(), (400.0, 300.0), Env::default());
        rt.poll = Some(poll);
        rt.set_live_visible(false);
        assert!(
            !rt.poll_hidden(),
            "startup-hidden poll must not request a visual change"
        );
        assert!(!rt.state.window_visible);
        assert!(!rt.state.render_active());
        assert!(
            !rt.state
                .can_animate(&lyra_core::MotionTarget::Song("123".into())),
            "hidden startup must not request animated-cover decoders"
        );
        assert!(
            rt.state.lyrics_prep.get(),
            "hidden startup defers lyrics prep"
        );
        assert!(
            rt.state.settings.installing,
            "background setup state remains intact"
        );

        rt.set_live_visible(true);
        assert!(rt.poll_hidden(), "showing requests a restoring visual poll");
        assert!(rt.state.window_visible && rt.state.render_active());
        assert!(
            rt.state
                .can_animate(&lyra_core::MotionTarget::Song("123".into()))
        );
    }

    #[test]
    fn zoomed_minimum_fits_scaled_work_area_on_placement() {
        let mut app = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 200,
                ..Saved::default()
            },
        );
        let mut tx = Tx::default();
        on_placement(
            &mut app,
            WindowPlacement {
                position: (0, 0),
                content_position: (0, 0),
                content_size: (1280, 680),
                scale: 2.0,
                work_area: Some(((0, 0), (2560, 1360))),
                ..Default::default()
            },
            &mut tx,
        );
        assert_eq!(app.window_work_area, Some((1280.0, 680.0)));
        assert_eq!(app.zoom_percent, 200, "zoom stays at full 200%");
        let min = app.window_min_size();
        assert_eq!(min, (840.0, 680.0));
        assert!(min.0 <= 1280.0 && min.1 <= 680.0);
        assert_eq!(app.window_min_applied, Some(min));
    }

    fn queued_frame_size(tx: &Tx) -> Option<(f32, f32)> {
        tx.cold()
            .and_then(|cold| cold.window_frame.as_ref())
            .and_then(|frame| frame.size)
    }

    #[test]
    fn placement_fits_oversized_window_even_when_work_area_is_unchanged() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let mut tx = Tx::default();
        let placement = |size: (u32, u32)| WindowPlacement {
            position: (0, 0),
            content_position: (0, 0),
            content_size: size,
            scale: 1.0,
            work_area: Some(((0, 0), (1280, 680))),
            ..Default::default()
        };
        on_placement(&mut app, placement((1000, 600)), &mut tx);
        assert_eq!(app.window_work_area, Some((1280.0, 680.0)));
        assert_eq!(
            queued_frame_size(&tx),
            None,
            "a fitting window is left alone"
        );

        let mut tx = Tx::default();
        on_placement(&mut app, placement((3000, 2000)), &mut tx);
        assert_eq!(app.window_work_area, Some((1280.0, 680.0)));
        assert_eq!(
            queued_frame_size(&tx),
            Some((1280.0, 680.0)),
            "oversized windows are fitted to their work area on every placement"
        );
    }

    #[test]
    fn miniplayer_placement_fits_compact_window_without_clobbering_normal_bounds() {
        let mut app = Lyra::new(
            Backend::mock(),
            Saved {
                zoom_percent: 200,
                ..Saved::default()
            },
        );
        app.mini.active = true;
        let saved = Some((50, 60, 900, 700, false));
        app.window = saved;
        let mut tx = Tx::default();
        on_placement(
            &mut app,
            WindowPlacement {
                position: (10, 20),
                content_position: (10, 20),
                content_size: (360, 375),
                scale: 1.0,
                work_area: Some(((0, 0), (480, 400))),
                ..Default::default()
            },
            &mut tx,
        );
        assert_eq!(
            app.window, saved,
            "MiniPlayer placements keep saved normal bounds"
        );
        assert_eq!(app.window_work_area, Some((480.0, 400.0)));
        assert_eq!(
            queued_frame_size(&tx),
            Some((480.0, 400.0)),
            "MiniPlayer target size must be capped to the current work area"
        );
    }

    #[test]
    fn placement_persists_outer_origin_and_maximized_restore_bounds() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        let mut tx = Tx::default();
        // Normal window on Windows where non-client left border offsets content_position by +8px.
        on_placement(
            &mut app,
            WindowPlacement {
                position: (100, 50),
                content_position: (108, 50),
                content_size: (1200, 800),
                scale: 1.5,
                ..Default::default()
            },
            &mut tx,
        );
        assert_eq!(app.window, Some((100, 50, 1200, 800, false)));
        assert_eq!(app.window_border_offset, Some((8, 0)));
        assert_eq!(app.window_scale, Some(1.5));

        // Maximizing preserves Rune's `restore` bounds instead of clobbering with full-screen size.
        on_placement(
            &mut app,
            WindowPlacement {
                position: (-8, -8),
                content_position: (0, 0),
                content_size: (1920, 1040),
                scale: 1.5,
                maximized: true,
                restore: Some(((100, 50), (1200, 800))),
                ..Default::default()
            },
            &mut tx,
        );
        assert_eq!(app.window, Some((100, 50, 1200, 800, true)));
        assert_eq!(app.window_border_offset, Some((8, 0)));
        assert_eq!(app.window_scale, Some(1.5));

        // Maximizing without a restore rect on another display keeps both prior bounds and scale
        // on Windows.
        on_placement(
            &mut app,
            WindowPlacement {
                position: (1920, 0),
                content_position: (1920, 0),
                content_size: (2560, 1440),
                scale: 2.0,
                maximized: true,
                restore: None,
                ..Default::default()
            },
            &mut tx,
        );
        let (frame, scale) = if cfg!(windows) {
            ((100, 50, 1200, 800, true), 1.5)
        } else {
            ((1920, 0, 2560, 1440, true), 2.0)
        };
        assert_eq!(app.window, Some(frame));
        assert_eq!(app.window_scale, Some(scale));

        // Exiting MiniPlayer defers maximize until `on_frame_landed` confirms the restored frame
        // settled (superseded intermediate frames leave it pending).
        app.set_miniplayer(true, &mut tx);
        assert!(!app.pending_maximize);
        app.set_miniplayer(false, &mut tx);
        assert!(app.pending_maximize);
        on_frame_landed(
            &mut app,
            rune::FrameLanded {
                frame: [108.0, 50.0, 1200.0, 800.0],
                superseded: true,
            },
            &mut tx,
        );
        assert!(app.pending_maximize);
        on_frame_landed(
            &mut app,
            rune::FrameLanded {
                frame: [108.0, 50.0, 1200.0, 800.0],
                superseded: false,
            },
            &mut tx,
        );
        assert!(!app.pending_maximize);
    }
}
