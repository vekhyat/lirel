# lyra-app

Lirel's Rune UI (binary `lyra`), written only against `lyra_core::{Catalog, Playback}`.

- `lyra` uses `lyra-apple` and `lyra-player` (`real` feature, enabled by default).
- `lyra --mock` (or building with `--no-default-features`) runs entirely on `lyra_core::mock`.
- Headless snapshot runs default to mock; pass `--real` to hit the live Apple Music catalog.

## Optional Last.fm account

Source builds ask for a personal API key and shared secret by default. To test the
alternative locally, set both `LYRA_LASTFM_API_KEY` and `LYRA_LASTFM_API_SECRET`
when compiling. Missing or blank values leave manual setup in place.

Treat both values as public. Anyone can recover them from the executable or build
directory. Use dummy values for tests and never use personal credentials for a
distributed build. The desktop client stores a built-in session with its API key
identifier and gets the shared secret from the matching build.

Linux and Windows releases default to manual setup. Enabling the built-in option
requires an owner decision on distributing an extractable application secret,
verification of browser authorization and scrobbling, both repository secrets
(`LASTFM_API_KEY` and `LASTFM_API_SECRET`), and the repository variable
`LYRA_EMBED_LASTFM=true`. Pull request builds do not receive the release pair.

## Snapshots

Debug builds take Rune's headless flags. Scenes are listed in `src/scenes.rs` (`--list-scenes`):

```sh
lyra --snap snaps/album.png --scene album --size 1440x900 --scale 1 --settle
# mid-transition frames: replay an input script and snap partway through
lyra --scene home --script crates/lyra-app/scripts/open-album.json \
     --snap snaps/mid-open-album-0.48.png --at 0.48 --size 1440x900 --scale 1
```

`snaps/` is git-ignored. Render every scene with `scripts/snap-all.sh` and the mid-transition
frames with `scripts/mid.sh` (run from the workspace root; `LYRA_BIN` overrides the binary).

## Hidden-window lifecycle checks

Rune stops drawing hidden, minimized or fully occluded windows; Lyra also pauses its own
render-only timers (lyrics preparation, transition/toast timers, setup progress redraws, retry
timers) and animated-cover decoders while covered. Audio playback, status polling,
history/scrobbling, downloads, updates and DRM restore keep running. Showing the window
recomputes lyrics/progress and resumes decoders only if it is focused and reduce motion is off.

Headless tests (`cargo test -p lyra-app hidden_window` and `decoders_pause_for_hidden`) cover
the deterministic transitions. For an independent measurement on a real desktop, play a track
with synced lyrics and animated covers visible, sample a 30 s baseline, minimize or fully cover
the window, sample another 30 s, then restore and focus it:

```sh
pid=$(pgrep -n lyra)
pidstat -p "$pid" 1 30                    # process CPU
pidstat -p "$pid" -w 1 30                 # context switches / wake churn
ps -L -p "$pid" -o tid,pcpu,comm         # animated-cover decoder threads should go idle
```

If available, sample GPU engines with `intel_gpu_top` or `nvidia-smi dmon` alongside, confirm
the playhead/scrobble/history still advance while hidden, and verify lyrics/progress refresh and
the cover loop resumes after restoring focus.

Platform scope: Windows, macOS, and supported compositors report full occlusion where the OS
exposes it; on X11 a window merely covered by another window is not guaranteed to emit an
occlusion notification (minimizing or hiding it still does). Treat the X11 covered-window CPU
numbers accordingly, and measure actual minimize/hide there.

## Translations

Lirel's own words are in `i18n/app/<id>.json`, one flat file per language, and
`i18n/locales.json` lists the languages. English (`en.json`) is the source. A message that a
translation lacks is shown in English, so new messages only need `en.json`.

In code, `tr!("area.name")` gives a message, `tr!("area.name", title = x)` fills `{{title}}`,
and `tr_count!("count.songs", n)` picks the plural form (`count.songs.one`, `count.songs.other`).
A key missing from `en.json` fails the build.

- A key says where a message is used, not what it reads. Give a message a new key when its
  meaning changes, so that old translations fall back to English.
- Never use a message as an element key or in a saved setting. Those stay the same in every
  language.
- To add a language, copy `en.json` to `<id>.json`, translate the values, and add the language to
  `locales.json`. Keep the `{{placeholders}}`. `cargo test -p lyra-app i18n` finds mistakes.

`--lang=zh-Hans` renders a snapshot in a language. Debug builds also have `en-XA`, English with
accents: text without them is not translatable yet.
