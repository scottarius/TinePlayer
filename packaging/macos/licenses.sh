#!/usr/bin/env bash
# Collects the license paperwork for the libraries inside a macOS bundle.
#
# The same way packaging/windows/licenses.ps1 does, from the same source:
# GStreamer's package carries a license folder per project it builds and a
# manifest of exact versions, written by the tooling that built the binaries.
# That describes the precise build being redistributed, which is better than
# anything assembled by hand. It is copied, less the projects deliberately
# left out of the bundle.
#
# Called by contents.sh. Takes the bundle and the GStreamer prefix.
set -euo pipefail

app="${1:?usage: licenses.sh <app> <gstreamer-prefix>}"
prefix="${2:?usage: licenses.sh <app> <gstreamer-prefix>}"

out="$app/Contents/Resources/licenses"
mkdir -p "$out"

# Kept in step with $NotShipped in packaging/windows/licenses.ps1: GPL,
# patent-encumbered, or both, and none of it is in the bundle. Including their
# licenses would claim the bundle contains code it does not.
NOT_SHIPPED=(
    a52dec dts libdca libdvdread libdvdnav x264 x265 mpeg2dec openh264
    libmpeg2 rtmpdump gst-plugins-ugly-1.0 gpl
)

source="$prefix/share/licenses"
if [[ ! -d "$source" ]]; then
    echo "No license texts at $source. The development package carries them;" >&2
    echo "without them this GStreamer build cannot be redistributed." >&2
    exit 1
fi

taken=0
for project in "$source"/*/; do
    name="$(basename "$project")"
    [[ " ${NOT_SHIPPED[*]} " == *" $name "* ]] && continue
    cp -R "$project" "$out/$name"
    taken=$((taken + 1))
done

# The exact versions of everything, as built. This is what makes the source
# offer below name a particular thing.
cp "$prefix/share/versions.txt" "$out/BUNDLED-VERSIONS.txt"

# The notice. Kept here rather than as a file so it cannot drift away from
# what the scripts actually do.
cat >"$out/README.md" <<'NOTICE'
# Licenses

TinePlayer is MIT licensed. Its own terms are in TinePlayer-MIT.txt, and the
Rust libraries compiled into it are listed with their licenses in
THIRD-PARTY.md, one folder up.

This bundle also carries libraries it did not write, and this folder holds
their license texts. BUNDLED-VERSIONS.txt records the exact version of each,
as built.

## GStreamer, GTK, GLib and the rest of the runtime

These are free software under the GNU Lesser General Public License. They are
in Contents/Frameworks, unmodified, exactly as GStreamer's own macOS package
ships them.

The LGPL asks that you be able to change them and still use this application
with your changed version. You can: they are ordinary shared libraries, loaded
by name, and replacing one with your own build of the same version is all that
is required. Nothing here is statically linked against them and nothing checks
their contents.

Their source, matching the versions in BUNDLED-VERSIONS.txt, is at:

  GStreamer   https://gitlab.freedesktop.org/gstreamer/gstreamer
  GTK         https://gitlab.gnome.org/GNOME/gtk
  GLib        https://gitlab.gnome.org/GNOME/glib
  FFmpeg      https://git.ffmpeg.org/ffmpeg.git
  libsoup     https://gitlab.gnome.org/GNOME/libsoup

The binaries themselves are built by the GStreamer project's own tooling, and
the same builds can be downloaded from https://gstreamer.freedesktop.org.

## AccessKit

What makes this application readable by VoiceOver. GTK speaks to macOS's
accessibility API through it, and without it a screen reader sees the window
and nothing inside it. Its license texts are in the accesskit and accesskit-c
folders beside this file.

## gst-plugin-gtk4

The one library compiled into TinePlayer's executable rather than shipped
beside it, because it is not distributed as a plugin. It is under the Mozilla
Public License 2.0, which is file-scoped: it does not affect TinePlayer's own
terms, and its source remains available at
https://gitlab.freedesktop.org/gstreamer/gst-plugins-rs.

## What is not here

No GPL-licensed plugin or library is included. AC-3, DTS, H.264, HEVC and AAC
are decoded by FFmpeg, built without its GPL parts and under the LGPL. x264 and
x265, which GStreamer's package installs alongside everything else, are GPL
and are not in this bundle; they encode, which nothing here does.

Patents are a separate matter from copyright, and vary by country. This bundle
decodes what the libraries above decode; whether a particular format needs a
patent licence where you are is not something this file can answer.
NOTICE

echo "  $taken license folders, plus versions and notice"
