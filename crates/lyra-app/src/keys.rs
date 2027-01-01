//! Global keyboard shortcut dispatch.

use rune::{Key, KeyEvent, PointerButton, Tx};

use crate::app::{Lyra, Page, Panel};
use crate::ui::lyrics_options;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZoomCommand {
    In,
    Out,
    Reset,
}

fn zoom_command(e: &KeyEvent) -> Option<ZoomCommand> {
    if e.mods.alt {
        return None;
    }
    let ch = match &e.key {
        Key::Command(c) => *c,
        Key::Text(text) if e.mods.cmd || e.mods.ctrl => {
            let mut chars = text.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            ch
        }
        _ => return None,
    };
    match ch {
        '+' | '=' => Some(ZoomCommand::In),
        '-' | '_' => Some(ZoomCommand::Out),
        '0' => Some(ZoomCommand::Reset),
        _ => None,
    }
}

fn is_miniplayer_shortcut(e: &KeyEvent) -> bool {
    if !e.mods.alt || e.mods.shift {
        return false;
    }
    e.is_command('m')
        || ((e.mods.ctrl || e.mods.cmd)
            && matches!(&e.key, Key::Text(t) if t.eq_ignore_ascii_case("m")))
}

/// Capture-phase shortcut handler so Space always toggles play/pause outside text inputs,
/// even when a button, track row or scroll container currently holds keyboard focus.
pub fn on_key_capture(s: &mut Lyra, e: &KeyEvent, tx: &mut Tx) -> bool {
    // Zoom is a window-wide chord: consume it before a focused text field, dialog or modal can
    // see the key. Plain -, = and 0 do not match and still type normally.
    if let Some(command) = zoom_command(e) {
        match command {
            ZoomCommand::In => s.zoom_in(tx),
            ZoomCommand::Out => s.zoom_out(tx),
            ZoomCommand::Reset => s.reset_zoom(tx),
        }
        return true;
    }
    if tx.text_focused() || e.mods.ctrl || e.mods.cmd || e.mods.alt || e.mods.shift {
        return false;
    }
    // In the font menu, Space picks the font. In a dialog or the output list it presses the
    // focused button.
    if s.font_menu.is_some_and(|menu| menu.is_shown(s))
        || s.has_open_modal()
        || s.output_picker_open
    {
        return false;
    }
    if matches!(&e.key, Key::Text(t) if t == " ") {
        if !tx.key_repeat() {
            s.toggle_play();
        }
        return true;
    }
    false
}

pub fn on_key(s: &mut Lyra, e: &KeyEvent, tx: &mut Tx) -> bool {
    // Zoom is global and works even in text fields or dialogs; plain +, - and 0 still type.
    if let Some(command) = zoom_command(e) {
        match command {
            ZoomCommand::In => s.zoom_in(tx),
            ZoomCommand::Out => s.zoom_out(tx),
            ZoomCommand::Reset => s.reset_zoom(tx),
        }
        return true;
    }
    // These open another page or window, and a dialog or the first setup would stay in front.
    // Ctrl+N makes a playlist of the songs that "Add to Playlist" is open for.
    let new_playlist = e.is_command('n');
    let opens_something =
        new_playlist || is_miniplayer_shortcut(e) || ['f', 'l'].iter().any(|&c| e.is_command(c));
    let dialog = s.has_open_modal() && !(new_playlist && s.add_playlist.is_some());
    if opens_something && (dialog || crate::ui::first_run::shows(s)) {
        return true;
    }
    if is_miniplayer_shortcut(e) {
        s.toggle_miniplayer(tx);
        return true;
    }
    if e.is_command('f') {
        if s.mini.active {
            s.set_miniplayer(false, tx);
        }
        s.go(Page::Search);
        tx.focus("search-input", true);
        return true;
    }
    if e.is_command('r') {
        if !tx.key_repeat() {
            s.refresh();
        }
        return true;
    }
    if e.is_command('l') {
        s.go_to_current(tx);
        return true;
    }
    if e.is_command('n') {
        if s.new_playlist.is_none() {
            if s.mini.active {
                s.set_miniplayer(false, tx);
            }
            let tracks = s
                .add_playlist
                .as_ref()
                .map(|menu| menu.tracks.clone())
                .unwrap_or_default();
            s.open_new_playlist(tracks);
            tx.focus("new-playlist-name", true);
        }
        return true;
    }
    if tx.text_focused() {
        if e.key == Key::Escape {
            if let Some(ed) = &mut s.smart_playlist_editor
                && ed.open_picker.is_some()
            {
                ed.open_picker = None;
                return true;
            }
            if s.search_focused && s.suggestions_visible() {
                s.dismiss_suggestions();
                return true;
            }
            s.search_focused = false;
            s.suggestion_cursor = None;
            s.sort_menu = None;
            s.playlist_sort_open = false;
        }
        return false;
    }
    let ctrl = e.mods.cmd || e.mods.ctrl;
    // Keys the open font menu has no use for must not control what is behind it.
    if e.key != Key::Escape && !ctrl && s.font_menu.is_some_and(|menu| menu.is_shown(s)) {
        return true;
    }
    match &e.key {
        Key::Text(t) if t == " " && !s.has_open_modal() => {
            if !tx.key_repeat() {
                s.toggle_play();
            }
        }
        // What is behind a dialog stays as it is.
        Key::Left | Key::Right | Key::Up | Key::Down if s.has_open_modal() => return false,
        Key::Text(t) if t == "/" && !s.mini.active && !s.has_open_modal() => {
            s.go(Page::Search);
            tx.focus("search-input", true);
        }
        Key::Text(t)
            if t.eq_ignore_ascii_case("f")
                && !ctrl
                && !e.mods.alt
                && !s.mini.active
                && !s.has_open_modal() =>
        {
            if !tx.key_repeat() && !s.toggle_fullscreen() {
                return false;
            }
        }
        Key::Text(t)
            if t.eq_ignore_ascii_case("l") && !ctrl && !e.mods.alt && !s.has_open_modal() =>
        {
            if !tx.key_repeat() {
                s.toggle_lyrics(tx);
            }
        }
        Key::Text(t) if t.eq_ignore_ascii_case("m") && !ctrl && !e.mods.alt => {
            if !tx.key_repeat() {
                s.toggle_mute();
            }
        }
        Key::Left if ctrl => s.prev(),
        Key::Right if ctrl => s.next(),
        Key::Left => s.seek_by(-10_000.0),
        Key::Right => s.seek_by(10_000.0),
        Key::Up if !ctrl => s.nudge_volume(0.05),
        Key::Down if !ctrl => s.nudge_volume(-0.05),
        Key::Escape if s.sort_menu.is_some() => s.sort_menu = None,
        Key::Escape if s.playlist_sort_open => s.playlist_sort_open = false,
        Key::Escape if s.search_focused => {
            s.search_focused = false;
            s.suggestions_dismissed = true;
            s.suggestion_cursor = None;
        }
        Key::Escape if s.smart_playlist_editor.is_some() => {
            if let Some(ed) = &mut s.smart_playlist_editor
                && ed.open_picker.is_some()
            {
                ed.open_picker = None;
            } else {
                s.close_smart_playlist_editor();
            }
        }
        Key::Escape if s.delete_playlist_prompt.is_some() => s.cancel_delete_playlist(),
        Key::Escape if s.duplicates.is_some() => s.close_duplicates(),
        Key::Escape if s.info_sheet.is_some() => s.close_track_info(),
        Key::Escape if s.eq_preset_menu_open => s.eq_preset_menu_open = false,
        Key::Escape if s.eq_open => s.close_equalizer(),
        Key::Escape if s.output_picker_open => s.close_output_picker(),
        Key::Escape if s.font_menu.is_some_and(|m| m.is_shown(s)) => s.font_menu = None,
        Key::Escape if lyrics_options::is_shown(s) => s.lyrics_options_open = false,
        Key::Escape if s.quality_popover_open => s.close_quality_popover(),
        Key::Escape if s.mini.active && s.mini.panel != Panel::None => {
            s.toggle_mini_panel(Panel::None, tx);
        }
        Key::Escape => {
            // Now Playing closes its lyrics or queue panel before the screen itself.
            if !s.escape_key() {
                return false;
            }
        }
        _ => return false,
    }
    true
}

pub fn on_button(s: &mut Lyra, button: PointerButton) -> bool {
    if s.has_open_modal() {
        return false;
    }
    match button {
        PointerButton::Back if !s.back.is_empty() => s.go_back(),
        PointerButton::Forward if !s.fwd.is_empty() => s.go_forward(),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, PointerButton, Runtime, Tx};

    use super::{is_miniplayer_shortcut, on_button, on_key, on_key_capture};
    use crate::app::{Lyra, Page, Panel, Saved};
    use crate::backend::Backend;
    use lyra_core::PlayerState;

    fn text_key(ch: &str) -> KeyEvent {
        KeyEvent {
            key: Key::Text(ch.into()),
            mods: Mods::default(),
        }
    }

    fn runtime_with_track() -> Runtime<Lyra> {
        let mut s = Lyra::new(Backend::mock(), Saved::default());
        s.sync = true;
        s.now = Some(lyra_core::Track {
            id: "t1".into(),
            title: "Test Track".into(),
            artist: "Test Artist".into(),
            album: "Test Album".into(),
            ..Default::default()
        });
        let mut rt = Runtime::new(s, crate::ui::view, (1440.0, 900.0), Env::default());
        rt.on_key = Some(on_key);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn miniplayer_shortcut_matches_ctrl_alt_m_and_opt_cmd_m() {
        let ctrl_alt_m = KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                ctrl: true,
                cmd: true,
                alt: true,
                ..Mods::default()
            },
        };
        assert!(is_miniplayer_shortcut(&ctrl_alt_m));

        let text_fallback = KeyEvent {
            key: Key::Text("m".into()),
            mods: Mods {
                ctrl: true,
                alt: true,
                ..Mods::default()
            },
        };
        assert!(is_miniplayer_shortcut(&text_fallback));

        let plain_cmd_m = KeyEvent {
            key: Key::Command('m'),
            mods: Mods {
                ctrl: true,
                cmd: true,
                ..Mods::default()
            },
        };
        assert!(!is_miniplayer_shortcut(&plain_cmd_m));
    }

    #[test]
    fn back_and_forward_buttons_follow_navigation_history() {
        let mut app = crate::app::Lyra::new(Backend::mock(), Saved::default());
        app.go(crate::app::Page::Browse);
        app.go(crate::app::Page::Radio);

        assert!(on_button(&mut app, PointerButton::Back));
        assert_eq!(app.page, crate::app::Page::Browse);
        assert!(on_button(&mut app, PointerButton::Forward));
        assert_eq!(app.page, crate::app::Page::Radio);
    }

    #[test]
    fn unavailable_back_and_forward_buttons_are_not_consumed() {
        let mut app = crate::app::Lyra::new(Backend::mock(), Saved::default());

        assert!(!on_button(&mut app, PointerButton::Back));
        assert!(!on_button(&mut app, PointerButton::Forward));
    }

    #[test]
    fn space_presses_what_has_focus_in_the_output_list_and_the_upi_code() {
        let mut rt = runtime_with_track();
        // As the app does: its capture handler comes before the focused element.
        let space = |rt: &mut Runtime<Lyra>| {
            if !on_key_capture(&mut rt.state, &text_key(" "), &mut Tx::default()) {
                rt.key(text_key(" "));
            }
            rt.frame(0.1);
        };
        rt.state.status.state = PlayerState::Paused;
        rt.update(|s, tx| {
            s.toggle_output_picker();
            tx.focus("out-bit-perfect", true);
        });
        rt.frame(0.3);
        space(&mut rt);
        assert!(rt.state.bit_perfect);
        assert_eq!(rt.state.status.state, PlayerState::Paused);

        rt.update(|s, _| {
            s.close_output_picker();
            s.go(Page::Settings);
            s.upi_open = true;
        });
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus("upi-copy", true));
        rt.frame(0.1);
        space(&mut rt);
        assert!(rt.state.toast.is_some());
        assert_eq!(rt.state.status.state, PlayerState::Paused);
        // Now Playing stays behind it.
        rt.key(text_key("f"));
        rt.frame(0.1);
        assert!(!rt.state.fullscreen);
    }

    #[test]
    fn f_toggles_now_playing_fullscreen_when_playing() {
        let mut rt = runtime_with_track();
        assert!(!rt.state.fullscreen);

        rt.key(text_key("f"));
        rt.frame(0.1);
        assert!(rt.state.fullscreen);

        rt.repeat_key(text_key("f"));
        rt.frame(0.1);
        assert!(rt.state.fullscreen);

        rt.key(text_key("F"));
        rt.frame(0.2);
        assert!(!rt.state.fullscreen);

        // Ignored when nothing is playing.
        rt.state.now = None;
        rt.key(text_key("f"));
        rt.frame(0.3);
        assert!(!rt.state.fullscreen);
    }

    #[test]
    fn l_toggles_lyrics_in_drawer_fullscreen_and_miniplayer() {
        let mut rt = runtime_with_track();
        assert_eq!(rt.state.panel, Panel::None);

        // Normal window drawer
        rt.state.sidebar_overlay = true;
        rt.key(text_key("l"));
        rt.frame(0.1);
        assert_eq!(rt.state.panel, Panel::Lyrics);
        assert!(!rt.state.sidebar_overlay);

        rt.key(text_key("L"));
        rt.frame(0.2);
        assert_eq!(rt.state.panel, Panel::None);

        // Fullscreen Now Playing
        rt.key(text_key("f"));
        rt.frame(0.3);
        assert!(rt.state.fullscreen);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);

        rt.key(text_key("l"));
        rt.frame(0.4);
        assert_eq!(rt.state.fs_panel, Panel::None);

        rt.repeat_key(text_key("l"));
        rt.frame(0.1);
        assert_eq!(rt.state.fs_panel, Panel::None);

        rt.key(text_key("l"));
        rt.frame(0.5);
        assert_eq!(rt.state.fs_panel, Panel::Lyrics);

        // MiniPlayer
        rt.state.fullscreen = false;
        rt.state.mini.active = true;
        rt.state.mini.panel = Panel::None;
        rt.key(text_key("l"));
        rt.frame(0.6);
        assert_eq!(rt.state.mini.panel, Panel::Lyrics);

        rt.key(text_key("l"));
        rt.frame(0.7);
        assert_eq!(rt.state.mini.panel, Panel::None);

        // F does not open fullscreen while MiniPlayer is active.
        rt.key(text_key("f"));
        rt.frame(0.8);
        assert!(!rt.state.fullscreen);
    }

    #[test]
    fn f_and_l_do_not_trigger_while_typing_in_search() {
        let mut rt = runtime_with_track();
        rt.key(text_key("/"));
        rt.frame(0.1);

        rt.key(text_key("f"));
        rt.key(text_key("l"));
        rt.frame(0.2);

        assert!(!rt.state.fullscreen);
        assert_eq!(rt.state.panel, Panel::None);
    }

    #[test]
    fn zoom_shortcuts_are_global_clamped_and_do_not_conflict_with_text_input() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        let mut tx = Tx::default();
        let ctrl_text = |ch: &str| KeyEvent {
            key: Key::Text(ch.into()),
            mods: Mods {
                ctrl: true,
                cmd: true,
                ..Mods::default()
            },
        };
        let command = |ch: char, mods: Mods| KeyEvent {
            key: Key::Command(ch),
            mods,
        };

        assert!(on_key(&mut app, &ctrl_text("-"), &mut tx));
        assert_eq!(app.zoom_percent, 90);
        assert!(on_key(
            &mut app,
            &command(
                '+',
                Mods {
                    cmd: true,
                    shift: true,
                    ..Mods::default()
                }
            ),
            &mut tx
        ));
        assert_eq!(app.zoom_percent, 100);
        assert!(on_key(&mut app, &ctrl_text("_"), &mut tx));
        assert_eq!(app.zoom_percent, 90);
        assert!(on_key(&mut app, &ctrl_text("="), &mut tx));
        assert_eq!(app.zoom_percent, 100);

        for _ in 0..20 {
            assert!(on_key(&mut app, &ctrl_text("+"), &mut tx));
        }
        assert_eq!(app.zoom_percent, 200);
        for _ in 0..30 {
            assert!(on_key(&mut app, &ctrl_text("-"), &mut tx));
        }
        assert_eq!(app.zoom_percent, 80);
        assert!(on_key(&mut app, &command('0', Mods::CMD), &mut tx));
        assert_eq!(app.zoom_percent, 100);

        // Alt chords and plain typed characters never change zoom.
        let alt_equals = KeyEvent {
            key: Key::Command('='),
            mods: Mods {
                cmd: true,
                alt: true,
                ..Mods::default()
            },
        };
        assert!(!on_key(&mut app, &alt_equals, &mut tx));
        for ch in ["=", "+", "-", "0"] {
            assert!(!on_key(&mut app, &text_key(ch), &mut tx));
        }
        assert_eq!(app.zoom_percent, 100);

        // Typing in Search keeps plain characters, including '=', while the global Ctrl/Cmd zoom
        // chords work without adding a character or replacing the text.
        let mut rt = runtime_with_track();
        rt.key(text_key("/"));
        rt.frame(0.1);
        assert!(rt.state.search_focused);
        for ch in ["-", "=", "0"] {
            rt.key(text_key(ch));
        }
        rt.frame(0.1);
        assert_eq!(
            rt.state.query.text, "-=0",
            "plain characters must type into Search"
        );
        assert_eq!(rt.state.zoom_percent, 100);
        rt.key(ctrl_text("="));
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 110);
        assert_eq!(
            rt.state.query.text, "-=0",
            "zoom shortcut must not type into Search"
        );
        rt.key(ctrl_text("-"));
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 100);
        assert_eq!(rt.state.query.text, "-=0");
        rt.key(KeyEvent {
            key: Key::Command('0'),
            mods: Mods::CMD,
        });
        rt.frame(0.1);
        assert_eq!(rt.state.zoom_percent, 100);
        assert_eq!(rt.state.query.text, "-=0");

        // The real app handles zoom in the capture phase before a focused field receives a chord.
        let mut capture = Tx::default();
        assert!(on_key_capture(&mut rt.state, &ctrl_text("+"), &mut capture));
        assert_eq!(rt.state.zoom_percent, 110);
        assert_eq!(rt.state.query.text, "-=0");
    }

    #[test]
    fn space_toggles_play_pause_outside_text_inputs() {
        let mut rt = runtime_with_track();
        rt.state.status.state = PlayerState::Playing;

        // Capture-phase handler toggles play/pause even when a non-text element is focused.
        let mut tx = rune::Tx::default();
        assert!(on_key_capture(&mut rt.state, &text_key(" "), &mut tx));
        assert_eq!(rt.state.status.state, PlayerState::Paused);

        // Fallback on_key handler also toggles play/pause.
        rt.key(text_key(" "));
        rt.frame(0.2);
        assert_eq!(rt.state.status.state, PlayerState::Playing);

        // Ignored while typing in search.
        rt.key(text_key("/"));
        rt.frame(0.3);
        rt.key(text_key(" "));
        rt.frame(0.4);
        assert_eq!(rt.state.status.state, PlayerState::Playing);
    }

    #[test]
    fn shortcuts_and_mouse_navigation_blocked_behind_open_modals_and_miniplayer_closes_modals() {
        let mut app = crate::app::Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.now = Some(lyra_core::Track {
            id: "t1".into(),
            title: "Song".into(),
            ..Default::default()
        });
        app.go(crate::app::Page::Browse);
        app.go(crate::app::Page::Radio);
        app.open_equalizer();
        assert!(app.has_open_modal());

        let mut tx = rune::Tx::default();
        assert!(!on_key(&mut app, &text_key("/"), &mut tx));
        assert_eq!(app.page, crate::app::Page::Radio);
        assert!(!on_key(&mut app, &text_key("f"), &mut tx));
        assert!(!app.fullscreen);
        assert!(!on_key(&mut app, &text_key("l"), &mut tx));
        assert_eq!(app.panel, Panel::None);
        let playing = app.status.state;
        assert!(!on_key_capture(&mut app, &text_key(" "), &mut tx));
        assert!(!on_key(&mut app, &text_key(" "), &mut tx));
        assert_eq!(app.status.state, playing, "Space is for the dialog");
        assert!(!on_button(&mut app, PointerButton::Back));
        assert_eq!(app.page, crate::app::Page::Radio);

        // Entering MiniPlayer closes open modal sheets.
        app.open_new_smart_playlist_editor();
        app.open_new_playlist(Vec::new());
        app.set_miniplayer(true, &mut tx);
        assert!(app.mini.active);
        assert!(!app.has_open_modal());
        assert!(!app.eq_open);
        assert!(app.smart_playlist_editor.is_none());
        assert!(app.new_playlist.is_none());
    }

    #[test]
    fn shortcuts_that_open_a_page_wait_for_the_dialog_in_front() {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.go(Page::Radio);
        app.open_equalizer();
        for c in ['f', 'l', 'n'] {
            let key = KeyEvent {
                key: Key::Command(c),
                mods: Mods {
                    ctrl: true,
                    cmd: true,
                    ..Default::default()
                },
            };
            assert!(on_key(&mut app, &key, &mut Tx::default()));
        }
        assert!(app.page == Page::Radio && app.new_playlist.is_none());
    }
}
