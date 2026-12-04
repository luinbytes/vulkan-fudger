#!/bin/sh
set -eu

arch=$(uname -m)
case "$arch" in
    x86_64|aarch64) ;;
    *) printf 'vulkan-fudger: unsupported architecture (%s)\n' "$arch" >&2; exit 1 ;;
esac

home_dir=$(realpath -e -- "${HOME:?HOME must be set}")

require_under_home() {
    destination=$(realpath -m -- "$1")
    case "$destination" in
        "$home_dir"|"$home_dir"/*) ;;
        *) printf 'vulkan-fudger: install destination is outside HOME: %s\n' "$destination" >&2; exit 1 ;;
    esac
}

# Relative values are ignored, as the binary does.
absolute_or() {
    case "$1" in
        /*) printf '%s' "$1" ;;
        *) printf '%s' "$2" ;;
    esac
}
config_home=$(absolute_or "${XDG_CONFIG_HOME:-}" "$HOME/.config")
flatpak_user=$(absolute_or "${FLATPAK_USER_DIR:-}" "$(absolute_or "${XDG_DATA_HOME:-}" "$HOME/.local/share")/flatpak")

require_under_home "$HOME/.local/bin"
require_under_home "$config_home/environment.d"
# Same Flatpak Steam detection as `vulkan-fudger install`, which checks all of this again.
if [ -d /var/lib/flatpak/app/com.valvesoftware.Steam ] || [ -d "$flatpak_user/app/com.valvesoftware.Steam" ]; then
    require_under_home "$HOME/.var/app/com.valvesoftware.Steam/.local/bin"
    require_under_home "$flatpak_user/overrides"
fi

if [ -n "${VULKAN_FUDGER_BINARY:-}" ]; then
    case "$VULKAN_FUDGER_BINARY" in
        /*) binary=$VULKAN_FUDGER_BINARY ;;
        *) binary=$PWD/$VULKAN_FUDGER_BINARY ;;
    esac
else
    download_dir=$(mktemp -d "$home_dir/.vulkan-fudger-install.XXXXXXXX")
    trap 'rm -rf -- "$download_dir"' 0
    trap 'exit 1' HUP INT TERM

    asset=vulkan-fudger-$arch-linux
    url=https://github.com/luinbytes/vulkan-fudger/releases/latest/download/$asset
    binary=$download_dir/$asset
    curl -q -fsSL -o "$binary" "$url"
    curl -q -fsSL -o "$binary.sha256" "$url.sha256"

    if ! read -r expected_checksum _ < "$binary.sha256"; then
        printf '%s\n' 'vulkan-fudger: could not read release checksum' >&2
        exit 1
    fi
    actual_checksum=$(sha256sum < "$binary")
    if [ "$expected_checksum" != "${actual_checksum%% *}" ]; then
        printf 'vulkan-fudger: SHA-256 checksum mismatch for %s\n' "$asset" >&2
        exit 1
    fi
    chmod +x "$binary"
fi

"$binary" install
printf '%s\n' 'Log out and back in for Steam to pick up the hook.' "Uninstall with \"\$HOME/.local/bin/vulkan-fudger\" uninstall"
