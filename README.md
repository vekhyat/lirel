<div align="center">

<img src="packaging/lyra.svg" width="96" height="96" alt="Lirel icon" />

# Lirel, Hi-res Lossless Apple Music for Linux and Windows

**A native, open-source Apple Music player with Hi-Res Lossless audio and synced lyrics.**

[Install on Linux](#linux) · [Install on Windows](#windows) · [Website](https://lirel.vekhyat.com/)

[![Latest Release](https://img.shields.io/github/v/release/vekhyat/lirel?style=for-the-badge&color=FA233B&label=Download)](https://github.com/vekhyat/lirel/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/vekhyat/lirel/ci.yml?branch=main&style=for-the-badge&label=CI)](https://github.com/vekhyat/lirel/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=for-the-badge)](LICENSE)

Lirel is unofficial. Streaming requires an active Apple Music subscription.

[Features](#features) · [FAQ](#faq) · [Roadmap](#roadmap) · [For developers](#for-developers) · [Support Lirel](#support-lirel)

<img src="assets/screenshots/home-dark.webp" alt="Lirel Home with Top Picks for You, Recently Played and synced lyrics" width="100%" />

<sub>Lirel on Linux, playing Tame Impala with synced lyrics.</sub>

</div>

Lirel is a native Apple Music client for Linux and Windows. It was called Lyra
before version 0.8. It streams lossless audio at up to 24-bit/192 kHz, through
PipeWire on Linux and WASAPI on Windows. Lyrics are highlighted word by word as the song plays, and you can
[download music for offline listening](#downloads-and-offline-mode).

Apple does not make, support or endorse Lirel.

## Install

### Linux

The Linux builds run on x86_64 desktops with PipeWire, including Ubuntu 24.04 or
newer, Fedora, Arch Linux and CachyOS. Choose the terminal installer below,
[download the AppImage](#appimage) or [build an Arch package](#arch-linux-and-cachyos).

On ARM64, including Apple Silicon Linux with 16 KiB pages, you'll need to
[build from source](android/aarch64/README.md). ARM64 support is experimental.

#### One-line install

Run this command in a terminal.

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lirel/main/install.sh | bash
```

The installer checks the download against `SHA256SUMS`, installs Lirel in your
home folder and adds it to your app menu. Run `lirel-desktop` to open the window
or `lirel` to use the terminal player.

For both the script and the AppImage, open **Settings → Software update** to
install updates. You can also run the install command again.

To uninstall Lirel, run the command below. Your account and settings stay in
`~/.config/lyra`.

```bash
curl -fsSL https://raw.githubusercontent.com/vekhyat/lirel/main/install.sh | bash -s -- --uninstall
```

#### AppImage

The AppImage needs no terminal. To use the terminal player from it, add `tui`:
`./Lirel-<version>-x86_64.AppImage tui`.

1. Download `Lirel-<version>-x86_64.AppImage` from the
   [latest release](https://github.com/vekhyat/lirel/releases/latest) page.
2. Right-click the file, open Properties, and turn on Executable as Program. Some file
   managers call this Allow executing file as program.
3. Double-click the file to open Lirel. You do not need to install `libfuse2`.

#### Arch Linux and CachyOS

Use the [local packaging guide](packaging/aur/README.md) to install the prebuilt
x86_64 release (`lirel-bin`) or build from source (`lyra-git`) on x86_64 or ARM64.
The public AUR package named `lyra-bin` is unrelated to Lirel.

### Windows

For x64 PCs running Windows 11 or Windows 10 version 1809 or later.

1. Open the [latest release](https://github.com/vekhyat/lirel/releases/latest) and download
   `Lirel-<version>-x86_64-setup.exe` under **Assets**.
2. Run the installer. It installs Lirel for your account without administrator rights.
3. Open **Lirel** from the Start menu and [sign in](#getting-started).

> [!NOTE]
> The installer is unsigned. Windows may show an unknown publisher warning.
> You can check the installer's SHA-256 hash against `SHA256SUMS` on the release page.

To update, run the latest installer. To uninstall, open **Settings → Apps** in Windows.

## Getting started

1. Open Lirel and let it download and verify about 65 MB of Apple playback libraries.
2. Go to **Settings → Apple Music account** and sign in with your Apple Account.
3. If Apple asks for a verification code, enter the six digits from your trusted device.

To check what's playing, click the audio format badge in the playback bar.
To set the right sample rate for your DAC, follow the lossless audio guide for
[Linux](https://lirel.vekhyat.com/apple-music-lossless-linux/) or
[Windows](https://lirel.vekhyat.com/apple-music-lossless-windows/).

## Features

### Sound and playback

<img src="assets/screenshots/sound.webp" alt="Lossless audio details for The Less I Know the Better" width="100%" />

- **Lossless and Hi-Res audio.** Stream ALAC at up to 24-bit/192 kHz. Click the
  audio format badge to check or change the stream quality.
- **Dolby Atmos and spatial audio.** Turn on Dolby Atmos in Settings to play
  5.1 and 7.1 surround on a multichannel receiver. It also plays the 5.1 mix of songs
  that Apple Music has in Dolby Audio instead. For stereo headphones, turn on
  Headphone Spatial Audio (Beta), which renders 7.1.4 Atmos on two channels.
  With Sound Check off, Lirel can reduce volume jumps on repeat plays of Atmos
  songs. It needs complete measurements of the same song in stereo and in
  Atmos on your current output layout. The adjustment is fixed to preserve dynamics, and the
  measured peaks limit how much Lirel can raise the volume. Bit-perfect playback
  bypasses this adjustment.
- **Gapless, crossfade and AutoMix.** Live albums and DJ sets play with no silence
  between tracks. You can also set a crossfade, or try AutoMix (Beta), which matches
  the beats of two songs as one fades into the other.
- **Sound Check.** Turn it on to match loudness across songs.
- **Graphic and parametric EQ.** Adjust 10 bands or create up to 24 filters.
  Drag a point on the graph to change frequency and gain. Scroll over it to
  adjust Q. Save named presets or paste an AutoEQ or Squiglink profile in
  Equalizer APO format. Automatic preamp adjusts for the output sample rate.
- **Audio output picker.** Choose your speakers, headphones or USB DAC in Lirel.
- **Slow connections.** If the network can't keep up, Lirel switches to a lower
  bitrate. It goes back to lossless when the connection recovers.

### Synced lyrics and Sing-Along

<img src="assets/screenshots/now-playing.webp" alt="Full-screen synced lyrics for The Less I Know the Better" width="100%" />

- **Synced lyrics.** Press `L` to open the lyrics panel or `F` for full-screen
  Now Playing. Click a line to jump to that part of the song.
- **Pronunciation and translation.** Hindi, Japanese and other lyrics show how
  they are pronounced, with the original under each line, where Apple Music has it.
- **Sing-Along (Beta).** Turn down the vocals on stereo tracks while you sing.
  Mono and surround tracks play unchanged.
- **Fonts.** Choose from eight bundled lyrics fonts and adjust the size and weight.
  Set the interface font separately. You can also use installed fonts or add
  `.ttf`, `.otf` and `.ttc` files to the `fonts` folder in Lirel's settings directory (see the [FAQ](#faq)).

### Themes and appearance

<img src="assets/screenshots/albums.webp" alt="Albums in dark mode with the lyrics panel open" width="100%" />

<img src="assets/screenshots/miniplayer.webp" alt="Lirel MiniPlayer showing Currents" width="100%" />

- **Themes.** Follow your system's light or dark mode, choose one of seven
  built-in palettes or load a custom JSON theme from the `themes` folder in
  Lirel's settings directory. Pick an accent color or enter a hex value.
- **MiniPlayer.** Press `Ctrl+Alt+M` to switch to a square player or a compact
  strip. In the main window, choose a full-width or floating playback bar.
- **Accessibility.** Reduce motion stops the moving background in Now Playing.
  Reduce transparency replaces translucent panels with solid colors.
- **Linux window frame (Beta).** Put the window buttons inside Lirel's top bar on
  KDE Plasma and other supported desktops.

#### Animated covers

Animated covers are off by default. Choose a resolution in **Settings → Appearance**
to enable them on supported albums, artist portraits and playlist covers.
Offline Mode plays cached loops only. Reduce motion or disabling the media cache
keeps covers still. Use **Clear cache** to remove loops along with cached audio.

Linux builds decode loops with a built-in H.264 decoder and need no extra codec
packages, downloads or restarts. Windows uses Media Foundation.

### Library, playlists and discovery

<table>
  <tr>
    <td width="50%"><img src="assets/screenshots/artist.webp" alt="Tame Impala's artist page with Top Songs and albums" /></td>
    <td width="50%"><img src="assets/screenshots/smart-playlist.webp" alt="Hi-Res and Lossless Smart Playlist" /></td>
  </tr>
</table>

- **Find music.** Search Apple Music or your library, browse an artist's top songs,
  or open Made for You for personalized mixes. A dot marks songs you haven't played yet.
- **Plan the queue.** Choose **Play Next** or **Play Last**, then drag tracks into
  order. When the queue ends, AutoPlay can continue with Apple Music's picks.
- **Organize playlists.** Filter and sort tracks, switch between grid and list views,
  or use Duplicate Finder (Beta) to spot repeated songs. When reordering or removing
  songs, edit the playlist on one device at a time. Lirel checks the latest order
  before saving, but a simultaneous edit on another device can still be overwritten.
- **Smart Playlists (Beta).** Pick rules such as genre, play count or date added.
  Lirel adds songs as they match. For example, collect lossless tracks added this month.
- **Last.fm (Beta).** Turn on scrobbling in Settings. Lirel queues listens while
  you're offline and sends them when you reconnect.

### Downloads and offline mode

Save songs, albums or playlists from their menus, then open **Downloaded**.
Offline Mode is in beta. How long a download plays depends on where it came from.

| Download | Offline playback |
| --- | --- |
| Apple Music catalog | About four hours, until the playback key expires. Reconnect briefly to refresh it. |
| Your own uploads to iCloud Music Library | No time limit. |

See [Offline playback](OFFLINE_PLAYBACK.md) for details.

### Terminal and desktop

<img src="assets/screenshots/terminal.webp" alt="The terminal player controlling the desktop playback queue" width="100%" />

- **Terminal player (Beta).** On Linux, run `lirel` to control the desktop app over
  D-Bus or play music independently. Try `lirel status`, `lirel next` or `lirel vol 50`.
  Windows includes `lyra-cli.exe`, but the interactive terminal requires Unix.

- **Desktop controls.** Use media keys to control playback. On Linux, Lirel also
  supports MPRIS, tray controls and lock-screen playback controls.
- **Discord Rich Presence.** To share the current track, open **Settings → Desktop
  & MiniPlayer**. Sharing is off by default and stops when you pause.

| Action | Shortcut |
| --- | --- |
| Play or pause · Mute | `Space` · `M` |
| Full-screen Now Playing · Lyrics | `F` · `L` |
| Search · Open the current album | `/` or `Ctrl+F` · `Ctrl+L` |
| Refresh, for example after a change on your phone | `Ctrl+R` |
| Seek 10 seconds · Skip tracks | `←` / `→` · `Ctrl+←` / `Ctrl+→` |
| Change volume · Navigate pages | `↑` / `↓` · Mouse Back / Forward |

## Roadmap

Prebuilt Linux ARM64 packages are planned. For shipped features, see the
[changelog](CHANGELOG.md). To suggest a change, [open a feature request](https://github.com/vekhyat/lirel/issues/new?template=feature_request.yml).

## FAQ

<details>
<summary><strong>Why does Lirel download about 65 MB on first launch?</strong></summary>

Lirel needs Apple's Android FairPlay libraries to play protected streams.
The libraries are downloaded separately. Lirel checks each file against the
[expected SHA-256 hashes](android/fairplay-libs.lock) before using it.

On Linux, if you installed Lirel with the one-line command, you can repair the
libraries by running `~/.local/lib/lyra/fetch-fairplay-libs.sh`.

</details>

<details>
<summary><strong>Where does Lirel store my login and settings?</strong></summary>

Lirel keeps settings in `~/.config/lyra` on Linux and `%APPDATA%\lyra` on Windows.
It stores the playback session under `fairplay/files` in that folder.

Lirel first tries the operating system's credential store. If it's unavailable,
Lirel can save Apple Music credentials in `credentials.json` and Last.fm credentials
in `lastfm.json` in the settings folder. Keep these files private.

</details>

<details>
<summary><strong>Why does Lirel ask me to sign in again?</strong></summary>

Your Apple session has ended. Playback needs a new one, even if your library still loads.
Go to **Settings → Apple Music account** and sign in with your Apple Account.

If Lirel keeps asking, [open an issue](https://github.com/vekhyat/lirel/issues/new/choose)
and say how long each sign-in lasted.

</details>

<details>
<summary><strong>Can I listen without an internet connection?</strong></summary>

Yes. [Offline Mode](#downloads-and-offline-mode) supports Apple Music downloads
and your own uploads. Catalog downloads need a connection every few hours.

</details>

<details>
<summary><strong>How do I check the sample rate reaching my DAC?</strong></summary>

On Linux, while a lossless song plays, run `pw-top` in a terminal and compare Lirel's stream
format with your audio output format. For a USB DAC, you can also check
`/proc/asound/card*/pcm*p/sub*/hw_params`. Lirel asks PipeWire for each
song's own sample rate, also while another app plays on the same device. PipeWire agrees
if the rate is in `default.clock.allowed-rates`, and resamples otherwise. The standalone
`lyra-audio` tool supports `--exclusive`, while the Linux desktop app uses PipeWire.

During a shared-output crossfade or AutoMix between tracks with different sample rates,
Lirel converts the incoming track to the active output rate for the overlap and remainder so
the output does not switch mid-song. The quality badge still shows the source stream's native
quality, not the converted output rate. Exclusive output only overlaps matching sample rates;
bit-perfect output bypasses mixing.

On Windows, shared mode uses the output format selected in Windows sound settings.

To bypass that format on Windows, turn on **Bit-perfect audio** in **Settings → Playback**
or in the output list of the player bar.
Lirel then sends lossless stereo music to the device in WASAPI exclusive mode, at the song's
own sample rate and with its full bit depth, but without Lirel's volume, EQ, Sound Check,
Sing-Along or mixing between songs. AAC has no bit depth of its own and uses the widest
format the device takes. Set the volume on your device. If the device is busy or cannot play
the format, Lirel shows an error. If it is unplugged, playback stops until you press Play.

</details>

<a id="support-lyra"></a>

## Support Lirel

Lirel is free. To support development, you can send a tip on
[Buy Me a Coffee](https://buymeacoffee.com/vekhyat). Bug reports, feature requests
and pull requests help too.

---

## For developers

<details>
<summary><strong>Architecture and tech stack</strong></summary>

Lirel is written in Rust (edition 2024). It draws the interface on the GPU with
[Rune](https://github.com/anomalyco/rune), decodes ALAC, AAC, Dolby Audio (AC-3)
and Dolby Atmos (E-AC-3) with [Symphonia](https://github.com/pdeljanov/Symphonia)
and OpenJOC, outputs audio through [PipeWire](https://pipewire.org) on Linux or WASAPI on Windows, and runs
Apple's Android FairPlay libraries in-process.

Security findings and workspace hardening details are documented in
[`SECURITY_AUDIT.md`](SECURITY_AUDIT.md).

</details>

<details>
<summary><strong>Building from source on Ubuntu, Debian, Arch and Fedora</strong></summary>

Install the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml), then
install your distribution's native development libraries.

```bash
# Ubuntu / Debian
sudo apt-get install -y build-essential pkg-config \
  libpipewire-0.3-dev libclang-dev libxkbcommon-dev libwayland-dev libx11-dev \
  libvulkan-dev libfontconfig1-dev

# Arch Linux
sudo pacman -S base-devel pipewire clang libxkbcommon wayland libx11 \
  vulkan-icd-loader fontconfig

# Fedora
sudo dnf install gcc gcc-c++ make pkg-config \
  pipewire-devel clang-devel libxkbcommon-devel wayland-devel libX11-devel \
  vulkan-loader-devel fontconfig-devel
```

Clone the repository and build it.

```bash
git clone https://github.com/vekhyat/lirel.git
cd lirel

make build     # build release binaries into dist/lyra/
make run       # launch ./dist/lyra/lyra
make install   # install into ~/.local (override with PREFIX=/usr/local)
make package   # create dist/Lirel-<version>-<arch>.tar.gz and .AppImage
make dev       # run on offline mock data (no Apple account needed)
make clean     # remove build output (scripts/clean.sh --all also cleans target/)
```

Before opening a pull request, run `scripts/lint.sh`. It checks C formatting,
`rustfmt`, `clippy -D warnings` and shell syntax.

</details>

<details>
<summary><strong>Workspace layout</strong></summary>

```text
crates/
  lyra-core       Domain types, Catalog and Playback traits, offline mock data
  lyra-apple      Apple Music API: catalog, search, library, radio, lyrics, artwork
  lyra-player     Playback coordinator, adaptive quality, downloads, FairPlay control
  lyra-stream     Safe-Rust HLS selection, fMP4 parsing, CBCS decryption, media cache
  lyra-fairplay   FairPlay playback on Linux and Windows
  lyra-bionic     Android compatibility layer for Windows
  lyra-audio      Symphonia ALAC/AAC/EC-3 decoder, PipeWire and WASAPI output, standalone CLI
  lyra-mpris      MPRIS and D-Bus on Linux, media controls on Windows
  lyra-scrobble   Last.fm API 2.0 scrobbling with offline queue (Beta)
  lyra-app        The `lyra` binary and GPU-accelerated Rune UI
  lyra-cli        Command-line player and interactive terminal (Unix only for the TUI)
android/          libhybris runtime, linker shim, Android stubs, FairPlay lockfiles
packaging/        Windows installer, Linux desktop entry, scalable SVG icon, and Arch/CachyOS PKGBUILDs
scripts/          Build, packaging, installation, FairPlay setup, and lint scripts
site/             Website published to lirel.vekhyat.com
install.sh        One-line release installer for end users
```

[`crates/README.md`](crates/README.md) describes each crate.
[`crates/lyra-audio/README.md`](crates/lyra-audio/README.md) documents the standalone
audio CLI.

</details>

<details>
<summary><strong>References, contributing, security and license</strong></summary>

- [Adam](https://github.com/silentone12725/Adam-desktop) (MIT, © 2026 SilentOne): the
  FairPlay library lockfile, fetch script and Apple sign-in attempt limiter are derived
  from Adam. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- [SADIE II Database](https://zenodo.org/records/10886409) (Apache-2.0, University of
  York Audio Lab) and OpenJOC (Apache-2.0): used for Dolby Audio and Dolby Atmos decoding
  and 7.1.4 binaural HRTF rendering. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- The bundled fonts use the SIL Open Font License. See
  [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- To contribute, read [CONTRIBUTING.md](CONTRIBUTING.md).
- To report a security issue privately, follow [SECURITY.md](SECURITY.md).
- Release notes are in [CHANGELOG.md](CHANGELOG.md).
- Lirel uses the [MIT License](LICENSE). `android/libhybris-core.so` and
  `android/hybris-linker/q.so` use the Apache-2.0 license, as explained in
  [`android/NOTICE`](android/NOTICE).

</details>
