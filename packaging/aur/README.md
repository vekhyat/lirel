# Local packages for Arch Linux and CachyOS

Use these recipes to install Lirel on Arch Linux, CachyOS, EndeavourOS and other
Arch-based distributions. Install `base-devel` and `git` first. Run the commands below
from the root of your Lirel checkout.

| Directory | Installs from |
| --- | --- |
| [`lirel-bin/`](lirel-bin/) | Prebuilt GitHub release tarball (`Lirel-0.8.1-x86_64.tar.gz`) |
| [`lyra-git/`](lyra-git/) | Latest `main` via `scripts/build-lyra.sh` (`x86_64` and experimental `aarch64`) |

Both packages provide `lyra-cli` and conflict with each other. Install only one.

## Switching from `lyra-bin`

The prebuilt package in this repository used to be called `lyra-bin`. The public
AUR package with that name is a different app that also installs `/usr/bin/lyra`
and `lyra.desktop`.

1. Run `pacman -Qi lyra-bin` and check the description and project URL. If it is
   the unrelated app, keep it installed and use the [Lirel AppImage](../../README.md#appimage)
   to run both apps.
2. If you installed the Apple Music client from this repository, update your
   checkout and follow the `lirel-bin` instructions below. When `pacman` asks to
   remove the conflicting `lyra-bin`, confirm the removal as part of this one-time
   switch. Your commands and settings in `~/.config/lyra` stay the same.

## Building and installing locally with `makepkg`

### Prebuilt release (`lirel-bin`)

```bash
cd packaging/aur/lirel-bin
makepkg -si
```

To update the recipe, bump `pkgver` in `PKGBUILD`, copy the checksum for
`Lirel-<version>-x86_64.tar.gz` from the release's `SHA256SUMS` into
`sha256sums_x86_64`, then run `makepkg --printsrcinfo > .SRCINFO`.

### From source (`lyra-git`)

```bash
cd packaging/aur/lyra-git
makepkg -si
```

> Note: Building `lyra-git` requires a Rust toolchain matching [`rust-toolchain.toml`](../../../rust-toolchain.toml).
> If your system `rust` package is older, install `rustup` so `cargo` automatically uses
> the pinned toolchain.

## Runtime dependencies

- **Required:** `pipewire`, `glibc`, `gcc-libs`, `vulkan-icd-loader`, `libxkbcommon`,
  `fontconfig`, `libx11`, `hicolor-icon-theme`
  - PipeWire is required for direct ALAC/AAC and Dolby Atmos audio output (Arch and
    CachyOS ship PipeWire by default).
  - Vulkan is used by Lirel's GPU-accelerated UI (`vulkan-icd-loader` plus your GPU's
    Vulkan driver such as `vulkan-radeon`, `vulkan-intel`, `nvidia-utils`, or
    `vulkan-asahi`).
- **Optional:**
  - `libsecret`: system keyring storage for Apple Music and Last.fm credentials
  - `xdg-desktop-portal`: Wayland file pickers and opening external links

## What gets installed

- `/usr/lib/lyra/`: `lyra`, `lyra-cli`, `libhybris-core.so`, `hybris-linker/q.so`,
  `android-stubs/`, `fetch-fairplay-libs.sh`, `fairplay-libs.lock`, `NOTICE.libhybris`
- Symlinks into `/usr/lib/lyra/`: `/usr/bin/lirel` (terminal player), `/usr/bin/lirel-desktop` (desktop app), and the earlier names `lyra`, `lyra-cli`, and `lyra-desktop`.
- `/usr/share/applications/lyra.desktop`: application menu launcher (`Exec=/usr/bin/lyra-desktop %U`)
- `/usr/share/icons/hicolor/`: scalable SVG and 64/128/256/512 px PNG icons
- `/usr/share/licenses/<pkgname>/`: MIT `LICENSE`, `THIRD_PARTY_NOTICES.md`, and `NOTICE.libhybris`

Because `/usr/lib/lyra` is owned by `pacman` (read-only for normal users), Lirel detects
the install as system-managed and disables its built-in self-updater. To upgrade,
update your checkout and rerun `makepkg -si` in the same package directory.

## Terminal control (`lyra-cli`)

Both packages install `lyra-cli` alongside the desktop app:

- Control a running desktop instance over D-Bus / MPRIS2 (`lyra-cli status`,
  `lyra-cli play`, `lyra-cli pause`, `lyra-cli next`, etc.)
- Launch the interactive terminal UI (`lirel`)

## First-run FairPlay setup

Apple's Android FairPlay libraries are proprietary and cannot be redistributed inside
the package. On first launch, Lirel automatically downloads and SHA-256-verifies them
into `~/.config/lyra/fairplay/rootfs/system/lib64` using the lockfile pinned for your
architecture (`x86_64` or `aarch64`).

You can also run the helper manually at any time (for example, to pre-seed or repair
the libraries):

```bash
/usr/lib/lyra/fetch-fairplay-libs.sh
```
