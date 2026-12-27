//! The new-playlist sheet: a name, an optional description, and Create.
//! Description is sent only with the create call. Apple documents no later edit.

use lyra_core::Track;
use rune::{Color, El, Tx, col, el, row, text, text_input};

use crate::app::Lyra;
use crate::icons;
use crate::theme::{self, Theme};

use super::kit::{self, ChildOpt};

/// Fields for a playlist that does not exist yet. `tracks` are optional songs
/// to put on it (Add to New Playlist…).
#[derive(Clone, Debug)]
pub struct NewPlaylistEditor {
    pub name: rune::TextEdit,
    pub description: rune::TextEdit,
    pub tracks: Vec<Track>,
}

pub fn sheet(_s: &Lyra, editor: &NewPlaylistEditor, win_w: f32, win_h: f32, t: Theme) -> El {
    let sheet_w = (win_w - 48.0).clamp(320.0, 400.0);
    let blank = editor.name.text.trim().is_empty();
    let count = editor.tracks.len();
    let field_fill = if t.dark {
        Color::WHITE.alpha(0.06)
    } else {
        Color::BLACK.alpha(0.04)
    };
    let field = |key: &str,
                 label: &str,
                 edit: &rune::TextEdit,
                 single: bool,
                 h: f32,
                 f: fn(&mut Lyra) -> Option<&mut rune::TextEdit>| {
        if single {
            let input = text_input(edit, theme::BODY)
                .key(key)
                .label(label)
                .grow(1.0)
                .shrink()
                .single_line()
                .placeholder(label, t.text3)
                .color(t.text)
                .on_edit_opt(f)
                .on_submit(|s: &mut Lyra, _: &mut Tx| s.submit_new_playlist());
            row()
                .key(format!("{key}-box"))
                .w_full()
                .h(h)
                .px(12.0)
                .center_y()
                .radius(10.0)
                .fill(field_fill)
                .border(t.hair, t.sep_subtle)
                .child(input)
        } else {
            let input = text_input(edit, theme::BODY)
                .key(key)
                .label(label)
                .w_full()
                .h(h)
                .placeholder(label, t.text3)
                .color(t.text)
                .on_edit_opt(f)
                .on_submit(|s: &mut Lyra, _: &mut Tx| s.submit_new_playlist());
            el().key(format!("{key}-box"))
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(10.0)
                .fill(field_fill)
                .border(t.hair, t.sep_subtle)
                .child(input)
        }
    };
    let header = row()
        .key("new-playlist-header")
        .w_full()
        .center_y()
        .child(
            text(tr!("action.new_playlist"))
                .font(theme::H3)
                .color(t.text)
                .grow(1.0),
        )
        .child(
            kit::icon_btn(
                "new-playlist-close",
                &icons::CLOSE,
                13.5,
                t.text2,
                tr!("action.close"),
                t,
            )
            .on_press(|s: &mut Lyra| s.cancel_new_playlist()),
        );
    let create = if blank {
        kit::secondary_btn("new-playlist-create", None, tr!("action.create"), t)
            .h(32.0)
            .focusable(false)
            .disabled(true)
            .opacity(0.55)
    } else {
        kit::accent_btn("new-playlist-create", None, tr!("action.create"), t)
            .h(32.0)
            .on_press(|s: &mut Lyra| s.submit_new_playlist())
    };
    let body = col()
        .w(sheet_w)
        .px(22.0)
        .py(20.0)
        .gap(14.0)
        .child(header)
        .child_opt((count > 0).then(|| {
            text(tr_count!("count.songs", count))
                .font(theme::SMALL)
                .color(t.text2)
        }))
        .child(field(
            "new-playlist-name",
            tr!("playlist.name"),
            &editor.name,
            true,
            36.0,
            |s| s.new_playlist.as_mut().map(|ed| &mut ed.name),
        ))
        .child(field(
            "new-playlist-description",
            tr!("label.description"),
            &editor.description,
            false,
            72.0,
            |s| s.new_playlist.as_mut().map(|ed| &mut ed.description),
        ))
        .child(
            row()
                .key("new-playlist-actions")
                .w_full()
                .gap(8.0)
                .justify_end()
                .child(
                    kit::secondary_btn("new-playlist-cancel", None, tr!("action.cancel"), t)
                        .h(32.0)
                        .on_press(|s: &mut Lyra| s.cancel_new_playlist()),
                )
                .child(create),
        );
    kit::modal_sheet(
        body,
        "new-playlist-layer",
        "new-playlist-dim",
        "new-playlist-card",
        tr!("action.new_playlist"),
        win_h,
        t,
        Lyra::cancel_new_playlist,
    )
}

#[cfg(test)]
mod tests {
    use rune::{Env, Ime, Runtime};

    use crate::app::{Lyra, Saved};
    use crate::backend::Backend;

    #[test]
    fn a_letter_typed_as_the_sheet_closes_is_dropped() {
        for smart in [false, true] {
            let mut s = Lyra::new(Backend::mock(), Saved::default());
            s.sync = true;
            let field = if smart {
                s.open_new_smart_playlist_editor();
                "sp-name-input"
            } else {
                s.open_new_playlist(Vec::new());
                "new-playlist-name"
            };
            let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 800.0), Env::default());
            rt.frame(0.0);
            rt.click(field);
            rt.ime(Ime::Commit("a".into()));
            rt.frame(0.5);
            let editors = (&rt.state.new_playlist, &rt.state.smart_playlist_editor);
            let name = match editors {
                (Some(ed), _) => &ed.name,
                (_, Some(ed)) => &ed.name,
                _ => panic!("the sheet is open"),
            };
            assert_eq!(name.text, "a");
            // The MiniPlayer closes both sheets, also from the tray.
            rt.state.new_playlist = None;
            rt.state.smart_playlist_editor = None;
            rt.ime(Ime::Commit("b".into()));
            rt.frame(1.0);
        }
    }
}
