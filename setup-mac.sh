#!/usr/bin/env bash
# Installs what TinePlayer needs to build and run on macOS:
#   - the Rust toolchain (via rustup, if not already installed)
#   - GStreamer's official macOS package, runtime and development, which also
#     carries GTK 4 (built with the AccessKit backend), glib, pango and cairo
#
# One package for everything, as on Windows, and for the same reason: two
# sources means two copies of glib in one process, and that does not build.
# The package is universal, so the same download serves Apple silicon and
# Intel.
#
# TINEPLAYER_GSTREAMER_ROOT points at a framework somewhere other than where
# the installer puts it, for a copy extracted by hand. Nothing is installed in
# that case; the script only checks it and prints the environment.
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "This script is for macOS. On Linux use ./install.sh." >&2
    exit 1
fi

gst_version="1.28.10"
# From the .sha256sum files published beside each package, pinned here so a
# changed file on the server is refused rather than installed.
runtime_sha256="aefcfc170d13fdefc88823bfd0705da5e6cf7d9e99fd4c6f97145777aa3a67b9"
devel_sha256="1ba986f922cf2c939b4cf43492f683cb787c4aa8ef52b43b6239c6f6dc5c6a40"

default_root="/Library/Frameworks/GStreamer.framework/Versions/1.0"
root="${TINEPLAYER_GSTREAMER_ROOT:-$default_root}"
# Kept between runs, and cached by CI under this exact path.
downloads="$HOME/Library/Caches/tineplayer-gstreamer"

# The linker comes with the Command Line Tools, which only install through a
# dialog.
if ! xcode-select -p >/dev/null 2>&1; then
    xcode-select --install || true
    echo "Install the Xcode Command Line Tools from the dialog, then run this again." >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1 && [[ ! -x "$HOME/.cargo/bin/cargo" ]]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
fi
# shellcheck disable=SC1091
[[ -f "$HOME/.cargo/env" ]] && source "$HOME/.cargo/env"

# The development package is what adds the .pc files, so gtk4.pc is the sign
# that both halves are there.
installed() {
    grep -qx "Version: $gst_version" "$root/lib/pkgconfig/gstreamer-1.0.pc" 2>/dev/null &&
        [[ -f "$root/lib/pkgconfig/gtk4.pc" ]]
}

fetch() {
    local name="$1" sum="$2"
    local file="$downloads/$name"
    if ! echo "$sum  $file" | shasum -a 256 -c --status 2>/dev/null; then
        echo "Downloading $name..."
        # The flags contents.sh learned it needed for this server: HTTP/2
        # errors, curl-level failures only --retry-all-errors retries, and a
        # resume rather than a restart on a file this size.
        curl -fL --http1.1 \
            --retry 5 --retry-all-errors --retry-delay 5 \
            --connect-timeout 30 -C - \
            --progress-bar -o "$file" \
            "https://gstreamer.freedesktop.org/data/pkg/osx/$gst_version/$name" || true
    fi
    if ! echo "$sum  $file" | shasum -a 256 -c --status 2>/dev/null; then
        echo "$name did not download whole, or does not match its checksum." >&2
        rm -f "$file"
        exit 1
    fi
}

if installed; then
    echo "GStreamer $gst_version is already installed at $root."
elif [[ "$root" != "$default_root" ]]; then
    echo "No GStreamer $gst_version with its development files at $root." >&2
    echo "The installer only writes to $default_root; unset TINEPLAYER_GSTREAMER_ROOT to use it." >&2
    exit 1
else
    # The installer needs a password, and macOS will not prompt for one
    # without a terminal attached.
    if ! sudo -n true 2>/dev/null && [[ ! -t 0 ]]; then
        echo "Installing GStreamer needs your password." >&2
        echo "Run this from a terminal rather than through a pipe or ssh command." >&2
        exit 1
    fi
    mkdir -p "$downloads"
    runtime="gstreamer-1.0-$gst_version-universal.pkg"
    devel="gstreamer-1.0-devel-$gst_version-universal.pkg"
    fetch "$runtime" "$runtime_sha256"
    fetch "$devel" "$devel_sha256"
    echo "Installing GStreamer $gst_version into /Library/Frameworks..."
    sudo installer -pkg "$downloads/$runtime" -target /
    sudo installer -pkg "$downloads/$devel" -target /
    if ! installed; then
        echo "The installer finished, but GStreamer $gst_version is not at $root." >&2
        exit 1
    fi
fi

# The package's own pkg-config, whose built-in search path is a folder on the
# machine that built it, so the path is always given.
env_lines="export PATH=\"$root/bin:\$PATH\"
export PKG_CONFIG_PATH=\"$root/lib/pkgconfig\""

# How a CI job carries these into its later steps.
if [[ -n "${GITHUB_PATH:-}" ]]; then
    echo "$root/bin" >>"$GITHUB_PATH"
    echo "PKG_CONFIG_PATH=$root/lib/pkgconfig" >>"$GITHUB_ENV"
fi

if [[ "$root" == "$default_root" ]]; then
    profile="$HOME/.zprofile"
    [[ "${SHELL##*/}" == "bash" ]] && profile="$HOME/.bash_profile"
    if ! grep -qF "$root/lib/pkgconfig" "$profile" 2>/dev/null; then
        printf '\n# GStreamer, for building TinePlayer\n%s\n' "$env_lines" >>"$profile"
        echo "Added GStreamer to $profile."
    fi
    echo
    echo "Done. Open a new terminal, then:"
else
    echo
    echo "Done. Set this in the shell you build from:"
    while read -r line; do echo "    $line"; done <<<"$env_lines"
    echo "then:"
fi
echo "    cargo build --release"
echo "    ./target/release/tineplayer"
