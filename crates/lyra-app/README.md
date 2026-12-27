# lyra-app

Lyra's Rune UI (binary `lyra`), written only against `lyra_core::{Catalog, Playback}`.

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
