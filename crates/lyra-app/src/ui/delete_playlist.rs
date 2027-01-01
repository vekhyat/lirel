//! Explicit confirmation before deleting an editable Apple Music playlist.

use rune::{Color, El, col, row, text};

use crate::app::DeletePlaylistPrompt;
use crate::app::Lyra;
use crate::icons;
use crate::theme::{self, Theme};

use super::kit::{self, ChildOpt};

pub fn sheet(_s: &Lyra, prompt: &DeletePlaylistPrompt, win_w: f32, win_h: f32, t: Theme) -> El {
    let sheet_w = (win_w - 48.0).clamp(320.0, 420.0);
    let title = prompt.title.trim();
    let body = if title.is_empty() {
        tr!("playlist.delete_confirm_generic").to_string()
    } else {
        tr!("playlist.delete_confirm", title = title).to_string()
    };
    let header = row()
        .key("delete-playlist-header")
        .w_full()
        .center_y()
        .child(
            text(tr!("playlist.delete_title"))
                .font(theme::H3)
                .color(t.text)
                .grow(1.0),
        )
        .child(
            kit::icon_btn(
                "delete-playlist-close",
                &icons::CLOSE,
                13.5,
                t.text2,
                tr!("action.close"),
                t,
            )
            .on_press(|s: &mut Lyra| s.cancel_delete_playlist()),
        );
    let danger = Color::srgb(0xE5, 0x3E, 0x3E);
    let delete = kit::pill_btn(
        "delete-playlist-confirm",
        None,
        tr!("action.delete"),
        18.0,
        danger,
        Color::WHITE,
        Color::WHITE.alpha(0.10),
        Color::BLACK.alpha(0.12),
        None,
    )
    .h(32.0)
    .on_press(|s: &mut Lyra| s.confirm_delete_playlist());
    let inner = col()
        .w(sheet_w)
        .px(22.0)
        .py(20.0)
        .gap(14.0)
        .child(header)
        .child(
            text(body)
                .key("delete-playlist-message")
                .w_full()
                .font(theme::BODY)
                .color(t.text2),
        )
        .child_opt(prompt.track_count.map(|count| {
            text(tr_count!("count.songs", count))
                .font(theme::SMALL)
                .color(t.text3)
        }))
        .child(
            row()
                .key("delete-playlist-actions")
                .w_full()
                .gap(8.0)
                .justify_end()
                .child(
                    kit::secondary_btn("delete-playlist-cancel", None, tr!("action.cancel"), t)
                        .h(32.0)
                        .on_press(|s: &mut Lyra| s.cancel_delete_playlist()),
                )
                .child(delete),
        );
    kit::modal_sheet(
        inner,
        "delete-playlist-layer",
        "delete-playlist-dim",
        "delete-playlist-card",
        tr!("playlist.delete_title"),
        win_h,
        t,
        Lyra::cancel_delete_playlist,
    )
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use crate::app::{Lyra, Page, Saved};
    use crate::backend::Backend;

    fn app_with_playlist() -> (Lyra, String) {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app.boot();
        let made = app
            .be
            .catalog
            .create_library_playlist(
                "Delete me",
                None,
                &[lyra_core::Track {
                    id: "a".into(),
                    title: "A".into(),
                    ..Default::default()
                }],
            )
            .unwrap();
        let id = made.id.clone();
        app.load_library_playlists();
        app.load_playlist(&id);
        app.go(Page::Playlist(id.clone()));
        (app, id)
    }

    #[test]
    fn delete_sheet_cancels_then_confirms_with_explicit_action() {
        let (mut app, id) = app_with_playlist();
        app.toggle_playlist_pin(&id);
        app.open_delete_playlist(&id);
        let mut rt = Runtime::new(app, crate::ui::view, (1280.0, 800.0), Env::default());
        rt.frame(0.0);
        rt.frame(0.02);
        assert!(rt.find("delete-playlist-card").is_some());
        assert!(rt.find("delete-playlist-confirm").is_some());
        assert!(rt.find("delete-playlist-cancel").is_some());
        assert!(
            rt.elements().iter().any(|e| {
                e.text.as_deref().is_some_and(|text| {
                    text.contains("Delete me") && text.contains("can’t be undone")
                })
            }),
            "confirmation names the playlist and warns it cannot be undone"
        );

        // Escape and Cancel leave the playlist untouched.
        rt.key(rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        });
        rt.frame(0.02);
        assert!(rt.state.delete_playlist_prompt.is_none());
        assert!(rt.state.playlists.contains_key(&id));
        assert!(!rt.state.has_open_modal());

        rt.update(|s, _| s.open_delete_playlist(&id));
        rt.frame(0.02);
        rt.click("delete-playlist-cancel");
        rt.frame(0.02);
        assert!(rt.state.delete_playlist_prompt.is_none());
        assert!(rt.state.playlists.contains_key(&id));

        rt.update(|s, _| s.open_delete_playlist(&id));
        rt.frame(0.02);
        rt.click("delete-playlist-confirm");
        rt.frame(0.02);
        assert!(rt.state.delete_playlist_prompt.is_none());
        assert!(!rt.state.playlists.contains_key(&id));
        assert!(!rt.state.pinned_playlists.iter().any(|p| p == &id));
        assert!(rt.find("delete-playlist-card").is_none());
        assert!(
            rt.state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Deleted"))
        );
        assert!(matches!(
            rt.state.be.catalog.playlist(&id),
            Err(lyra_core::Error::NotFound)
        ));
    }
}
