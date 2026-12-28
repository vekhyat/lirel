#!/usr/bin/env bash
# Stage the GStreamer components needed for local, silent H.264 MP4s.
# Run on the release builder with the distro's base, good and bad plugin
# packages installed, so the scanner, plugins and libraries share an ABI.
set -euo pipefail

dest="${1:?usage: stage-cover-codecs.sh DEST}"
lib="/usr/lib/$(dpkg-architecture -qDEB_HOST_MULTIARCH)"
plugins="$lib/gstreamer-1.0"
scanner="$lib/gstreamer1.0/gstreamer-1.0/gst-plugin-scanner"

mkdir -p "$dest/plugins" "$dest/licenses"
install -m 755 "$scanner" "$dest/gst-plugin-scanner"
patchelf --set-rpath '$ORIGIN' "$dest/gst-plugin-scanner"

for plugin in coreelements app playback typefindfunctions videoconvertscale \
    isomp4 videoparsersbad openh264; do
    file="libgst$plugin.so"
    install -m 644 "$plugins/$file" "$dest/plugins/$file"
    patchelf --set-rpath '$ORIGIN/..' "$dest/plugins/$file"
done

openh264=$(patchelf --print-needed "$plugins/libgstopenh264.so" | awk '/^libopenh264\.so\./ { print }')
: "${openh264:?OpenH264 plugin has no OpenH264 library dependency}"

libs=(libgstreamer-1.0.so.0 liborc-0.4.so.0 "$openh264")
for component in allocators app audio base codecparsers pbutils riff rtp tag video; do
    libs+=("libgst$component-1.0.so.0")
done
# Some distro builds link GStreamer to unwind/debug libraries. Include those
# and their compression libraries when used, since their SONAMEs vary by distro.
mapfile -t support < <(
    ldd "$lib/libgstreamer-1.0.so.0" |
        awk '$1 ~ /^lib(unwind|dw|elf|lzma|zstd|bz2|cap)\.so\./ { print $1 }'
)
libs+=("${support[@]}")
objects=("$dest/gst-plugin-scanner" "$dest"/plugins/*.so)
for file in "${libs[@]}"; do
    # Install the actual file under its SONAME. Lyra's updater rejects tar symlinks.
    install -m 644 "$lib/$file" "$dest/$file"
    patchelf --set-rpath '$ORIGIN' "$dest/$file"
    objects+=("$dest/$file")
done

# Check every staged ELF so an unexpected dependency cannot be supplied by
# the packaging machine's system GStreamer installation during the smoke test.
needed=$(objdump -p "${objects[@]}" | awk '$1 == "NEEDED" { print $2 }' | sort -u)
for soname in $needed; do
    [ ! -f "$dest/$soname" ] || continue
    case "$soname" in
        ld-linux-*.so.*|libc.so.6|libdl.so.2|libm.so.6|libpthread.so.0|librt.so.1|libgcc_s.so.1|libstdc++.so.6|libz.so.1) ;;
        libglib-2.0.so.0|libgobject-2.0.so.0|libgmodule-2.0.so.0|libgio-2.0.so.0|libdrm.so.2) ;;
        *)
            echo "error: unstaged cover codec dependency: $soname" >&2
            exit 1
            ;;
    esac
done

# Record the exact distro source versions and keep the copyright notices
# beside the binaries. GLib, libdrm and the C/C++ runtime come from the host.
owners=$(
    for file in "$scanner" "$dest"/plugins/*.so "${libs[@]}"; do
        case "$file" in
            "$scanner") origin="$scanner" ;;
            */plugins/*) origin="$plugins/${file##*/}" ;;
            *) origin="$lib/$file" ;;
        esac
        # Some packages still record /lib paths on merged-/usr systems.
        { dpkg-query -S "$origin" 2>/dev/null || dpkg-query -S "${origin#/usr}"; } |
            cut -d: -f1
    done | sort -u
)
. /etc/os-release
for package in $owners; do
    install -m 644 "/usr/share/doc/$package/copyright" "$dest/licenses/$package.txt"
    dpkg-query -W -f='${source:Package}\t${source:Version}\n' "$package"
done | sort -u | while IFS=$'\t' read -r source version; do
    case "$ID" in
        ubuntu) url="https://launchpad.net/ubuntu/+source/$source/$version" ;;
        *) url="https://sources.debian.org/src/$source/" ;;
    esac
    printf '%s %s %s\n' "$source" "$version" "$url"
done > "$dest/licenses/source-packages.txt"
for license in LGPL-2 LGPL-2.1 LGPL-3 GPL-2 GPL-3; do
    install -m 644 "/usr/share/common-licenses/$license" "$dest/licenses/$license"
done
