#!/bin/sh
# Exercise the actual AppRun script with stand-in executables, no FUSE or display.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT HUP INT TERM
app="$tmp/Lyra AppDir"
mkdir -p "$app/usr/lib/lyra"
cp "$root/packaging/AppRun" "$app/AppRun"
chmod +x "$app/AppRun"
for binary in lyra lyra-cli; do
    cat > "$app/usr/lib/lyra/$binary" <<'STUB'
#!/bin/sh
set -eu
printf '%s\n' "${0##*/}"
for arg do printf '<%s>\n' "$arg"; done
STUB
    chmod +x "$app/usr/lib/lyra/$binary"
done
check() {
    expected=$1
    shift
    actual=$("$app/AppRun" "$@")
    wanted=$(printf '%s\n' "$expected"; for arg do printf '<%s>\n' "$arg"; done)
    if [ "$actual" != "$wanted" ]; then
        printf 'Expected %s, got %s\n' "$wanted" "$actual" >&2
        exit 1
    fi
}
check lyra
check lyra --mock
check lyra --mock --snap 'search'
check lyra --snap version
check lyra-cli search --mock 'hello world'
check lyra-cli --mock search 'hello world'
check lyra-cli --mock --mock search ''
check lyra-cli --type songs search --mock 'hello world'
check lyra-cli --type=songs --limit=3 search test
check lyra-cli --limit 3 search test
check lyra-cli --help
check lyra-cli -h
check lyra-cli --version
check lyra-cli -V
check lyra-cli --mock --version
check lyra-cli --mock -- search --literal
check lyra-cli --remote status
check lyra-cli --json
check lyra-cli --standalone
check lyra-cli -- search --word
echo "AppRun routing checks passed."
