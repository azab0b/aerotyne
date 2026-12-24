#!/bin/sh
# Builds Aerotyne and installs it for the current user only. No root needed.
#   ./install.sh              install into ~/.local (or $PREFIX)
#   ./install.sh --uninstall  remove it again; settings are kept
set -eu

id=io.github.azab0b.aerotyne
prefix=${PREFIX:-"$HOME/.local"}
root=$(cd "$(dirname "$0")/.." && pwd)

bin=$prefix/bin/aerotyne
desktop=$prefix/share/applications/$id.desktop
icon=$prefix/share/icons/hicolor/scalable/apps/$id.svg

refresh() {
    # Only speeds up showing the launcher, so a failure does not matter.
    if command -v update-desktop-database >/dev/null; then
        update-desktop-database -q "$prefix/share/applications" || true
    fi
    if command -v kbuildsycoca6 >/dev/null; then
        kbuildsycoca6 >/dev/null 2>&1 || true
    fi
}

case ${1:-} in
--uninstall)
    rm -f "$bin" "$desktop" "$icon"
    refresh
    echo "Removed. Settings are still in ${XDG_CONFIG_HOME:-$HOME/.config}/aerotyne"
    exit ;;
'') ;;
*)
    echo "usage: $0 [--uninstall]" >&2
    exit 2 ;;
esac

target=${CARGO_TARGET_DIR:-"$root/target"}
cargo build --release --locked --manifest-path "$root/Cargo.toml" --target-dir "$target" -p aerotyne-app

install -Dm755 "$target/release/aerotyne" "$bin"
install -Dm644 "$root/assets/aerotyne.svg" "$icon"
# Launchers do not always have ~/.local/bin in PATH, so name the binary in full.
escaped=$(printf '%s' "$bin" | sed 's/[&|\\]/\\&/g')
mkdir -p "$(dirname "$desktop")"
sed "s|^Exec=aerotyne|Exec=\"$escaped\"|" "$root/packaging/$id.desktop" >"$desktop"
refresh

echo "Installed $bin"
old=$(command -v aerotyne || true)
if [ -n "$old" ] && [ "$old" != "$bin" ]; then
    echo "Note: another copy, '$old', comes first in PATH."
fi
