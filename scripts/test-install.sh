#!/usr/bin/env bash
# Run the installer against local release fixtures with real sha256sum and tar.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
cd "$tmp"
mkdir bin lyra
export FIXTURES="$tmp"
cat > bin/curl <<'EOF'
#!/usr/bin/env bash
set -eu
url="${!#}"
case "$url" in
    https://api.github.com/repos/vekhyat/lirel/releases/latest)
        echo '{"tag_name":"v1.2.3"}'
        exit ;;
    https://github.com/vekhyat/lirel/releases/download/v1.2.3/*) ;;
    *) exit 1 ;;
esac
while [[ $1 != -o ]]; do shift; done
echo "${url##*/}" >> "$FIXTURES/downloads"
cp "$FIXTURES/${url##*/}" "$2"
EOF
cat > bin/uname <<'EOF'
#!/bin/sh
case "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac
EOF
cat > lyra/install.sh <<'EOF'
#!/bin/sh
test "$1" = --prefix && touch "$2"
EOF
chmod +x bin/* lyra/install.sh

current=Lirel-1.2.3-x86_64.tar.gz
legacy=Lyra-1.2.3-x86_64.tar.gz
tar -czf "$current" lyra
cp "$current" "$legacy"
hash="$(sha256sum "$current" | cut -d' ' -f1)"
new="$hash  $current"
old="$hash  $legacy"

# Check every download, including failed attempts to fall back to another asset.
check() {
    local label=$1 expected=$2 asset=$3 result=fail installed=fail
    shift 3
    printf '%s\n' "$@" > SHA256SUMS
    printf '%s\n' SHA256SUMS ${asset:+"$asset"} > expected
    : > downloads
    local args=(--version v1.2.3)
    if [[ $label == latest ]]; then args=(); fi
    if PATH="$tmp/bin:$PATH" bash "$root/install.sh" "${args[@]}" --prefix "$tmp/$label" >log 2>&1; then
        result=pass
    fi
    if [[ -f $label ]]; then installed=pass; fi
    if ! diff -u expected downloads || [[ $result != "$expected" || $installed != "$expected" ]]; then
        cat log >&2
        echo "Installer test failed: $label" >&2
        exit 1
    fi
}

check old pass "$legacy" "$old"
check both pass "$current" "$old" "$new"
check latest pass "$current" "${hash^^} *$current"
check missing fail '' "$new.sig" "$old.bak" "$hash  ./${current}"
check invalid fail '' "$old" "${hash:1}x  $current"
check short fail '' "${hash:1}  $legacy"
check empty fail '' "$old" "  $current"
check duplicate fail '' "$new" "$new" "$old"
check mismatch fail "$current" "$old" "$(printf '%064d' 0)  $current"
rm "$current"
check unavailable fail "$current" "$new" "$old"
echo "Installer release checks passed."
