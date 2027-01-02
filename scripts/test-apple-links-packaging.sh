#!/usr/bin/env bash
# Static packaging checks for Apple Music link handlers. Does not install anything
# or touch the current user's MIME associations or Windows registry.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DESKTOP="$REPO/packaging/lyra.desktop"
INSTALLER="$REPO/scripts/install-lyra.sh"
ISS="$REPO/packaging/windows/lyra.iss"
MAIN="$REPO/crates/lyra-app/src/main.rs"

fail() {
    echo "test-apple-links-packaging: $*" >&2
    exit 1
}

mime="$(grep -E '^MimeType=' "$DESKTOP" || true)"
[ -n "$mime" ] || fail "desktop entry has no MimeType line"
for scheme in music musics itms itmss; do
    case ";$mime;" in
        *"x-scheme-handler/$scheme;"*) ;;
        *) fail "desktop entry does not register $scheme" ;;
    esac
done
case "$mime" in
    *x-scheme-handler/https*) fail "desktop entry must not claim generic https" ;;
esac
grep -Fxq 'Exec=lyra-desktop %U' "$DESKTOP" || fail "desktop entry must pass URLs with %U"

if grep -Eq 'xdg-mime[[:space:]]+default|gio[[:space:]]+mime' "$INSTALLER"; then
    fail "installer must not force a default scheme handler"
fi
grep -q 'update-desktop-database' "$INSTALLER" || fail "installer does not refresh the desktop MIME database"
grep -Fq 'rm -f -- "$apps/lyra.desktop"' "$INSTALLER" || fail "uninstall does not remove the desktop entry"

grep -Fq 'Subkey: "Software\Classes\Lirel.AppleMusic"' "$ISS" || fail "Windows installer missing URL protocol ProgID"
grep -Fq 'ValueName: "URL Protocol"' "$ISS" || fail "Windows installer missing URL Protocol marker"
grep -Fq '"""{app}\lyra.exe"" --open ""%1"""' "$ISS" || fail "Windows handler must launch --open %1"
for scheme in music musics itms itmss; do
    grep -Fq "ValueName: \"$scheme\"; ValueData: \"Lirel.AppleMusic\"" "$ISS" \
        || fail "Windows installer does not advertise $scheme"
done
if grep -Fq 'ValueName: "https"' "$ISS" || grep -Fq 'Software\Classes\https' "$ISS"; then
    fail "Windows installer must not claim generic https"
fi
if grep -Eq 'UserChoice|Software\\Classes\\(music|musics|itms|itmss)"' "$ISS"; then
    fail "Windows installer must not force a default URL handler"
fi
grep -Fq 'Software\Lirel\Capabilities' "$ISS" || fail "Windows installer missing capabilities"
grep -Fq 'Software\RegisteredApplications' "$ISS" || fail "Windows installer missing RegisteredApplications"
grep -Fq 'uninsdeletekey' "$ISS" || fail "Windows installation keys are not removed on uninstall"
grep -Fq 'uninsdeletevalue' "$ISS" || fail "Windows registration values are not removed on uninstall"

schemes_line="$(grep -n 'rune::url_schemes(links::URL_SCHEMES)' "$MAIN" | cut -d: -f1 | head -n 1)"
single_line="$(grep -n '!rune::single_instance' "$MAIN" | cut -d: -f1 | head -n 1)"
[ -n "$schemes_line" ] || fail "main does not register Rune URL argument schemes"
[ -n "$single_line" ] || fail "main has no single_instance call"
[ "$schemes_line" -lt "$single_line" ] || fail "url_schemes must be called before single_instance"
grep -Fq '.on_open_url(app::on_open_url)' "$MAIN" || fail "main does not install the Rune open-URL hook"

echo "Apple Music link packaging checks passed."
