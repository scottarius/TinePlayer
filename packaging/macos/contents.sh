#!/usr/bin/env bash
# Fills the app bundle with everything it needs to run on a Mac that has
# nothing installed: the GStreamer plugins, the libraries they and the binary
# link, the GIO modules, the data GTK reads, and the license paperwork for all
# of it. Everything comes from GStreamer's macOS package, which setup-mac.sh
# installs.
#
# Run by package.sh, which creates the bundle first.
#
# Three things this has to get right, all of which cost time to learn:
#   - the plugin search path must *replace* the built-in one, or an installed
#     GStreamer's plugins load too and bring a second glib into the process;
#   - libraries opened by name at runtime are invisible to dependency walking,
#     which is what OPENED_BY_NAME is for;
#   - plugins are chosen rather than swept up, because some are GPL and some
#     drag in entire runtimes.
set -euo pipefail

cd "$(dirname "$0")/../.."

app="dist/macos/TinePlayer.app"
if [[ ! -d "$app" ]]; then
    echo "No bundle found. Run: ./packaging/macos/bundle.sh" >&2
    exit 1
fi

# The same variable setup-mac.sh reads, so a framework extracted somewhere
# else packages the same way.
prefix="${TINEPLAYER_GSTREAMER_ROOT:-/Library/Frameworks/GStreamer.framework/Versions/1.0}"
if [[ ! -f "$prefix/lib/pkgconfig/gstreamer-1.0.pc" ]]; then
    echo "No GStreamer at $prefix. Run: ./setup-mac.sh" >&2
    exit 1
fi

frameworks="$app/Contents/Frameworks"
resources="$app/Contents/Resources"
plugins="$resources/gstreamer-1.0"
mkdir -p "$frameworks" "$plugins" "$resources/share" "$resources/licenses"

# --- What the player needs ---------------------------------------------
#
# The same set the Windows package takes, in macOS names, chosen for the same
# reasons: every one is LGPL, BSD, MIT or ISC. Nothing GPL is here, though the
# package installs GPL plugins too (x264, a52dec, the DVD readers): they are
# simply not named.
#
# AC-3, DTS, H.264, HEVC and AAC are decoded by FFmpeg through `libav`, which
# GStreamer builds without FFmpeg's GPL parts. verify.sh checks that.
PLUGINS=(
    # The pipeline itself.
    coreelements playback typefindfunctions autodetect

    # Audio, both outputs. osxaudio is also where the device list comes from.
    audioconvert audioresample audiofx volume osxaudio wavparse

    # Containers, matching every extension the browser offers.
    matroska isomp4 avi ogg mpegtsdemux mpegpsdemux asf flv id3demux apetag mxf dv

    # Streaming, for a URL naming a playlist.
    hls dash

    # Parsers, between demuxer and decoder.
    audioparsers videoparsersbad

    # Decoders free of licence and patent trouble, and FFmpeg for the rest.
    vpx dav1d opus vorbis flac alaw mulaw libav

    # Video output. applemedia is VideoToolbox, so decoding runs on the GPU.
    videoconvertscale videofilter opengl applemedia

    # Subtitles, and the text drawing they need. `dvdspu` is the one that
    # draws a bitmap subtitle onto the picture - DVD and Blu-ray both - and is
    # not the same plugin as `dvdsub`, which only parses and decodes. Shipping
    # the second without the first froze the film instead of dropping the
    # subtitle; `dvbsuboverlay` is the same pairing for broadcast.
    subparse assrender pango closedcaption dvdsub dvdspu dvbsuboverlay

    # Playing from a URL.
    soup tcp
)

# Opened by name at runtime, so nothing links them and walking finds nothing.
# This is the gap that left the earlier attempt unable to open http:// at all.
OPENED_BY_NAME=(
    libsoup-3.0.0.dylib
    libpsl.5.dylib
    libnghttp2.14.dylib
)

echo "Copying GStreamer plugins..."
missing=()
for name in "${PLUGINS[@]}"; do
    file="$prefix/lib/gstreamer-1.0/libgst$name.dylib"
    if [[ -f "$file" ]]; then
        cp "$file" "$plugins/"
    else
        missing+=("libgst$name")
    fi
done
chmod u+w "$plugins"/*.dylib
[[ ${#missing[@]} -gt 0 ]] && echo "  not in this GStreamer, skipped: ${missing[*]}"

# Opened-by-name libraries go in first, so the walk below picks up whatever
# they themselves need.
for name in "${OPENED_BY_NAME[@]}"; do
    if [[ -f "$prefix/lib/$name" ]]; then
        cp "$prefix/lib/$name" "$frameworks/"
        chmod u+w "$frameworks/$name"
    else
        echo "  opened-by-name library absent: $name"
    fi
done

# GStreamer scans plugins in a helper process rather than its own, and without
# this it says so at every startup.
scanner="$prefix/libexec/gstreamer-1.0/gst-plugin-scanner"
if [[ -f "$scanner" ]]; then
    mkdir -p "$resources/libexec"
    cp "$scanner" "$resources/libexec/"
    chmod u+w "$resources/libexec/gst-plugin-scanner"
fi

# glib loads these at runtime from wherever it was built, which is how a
# second copy of libgio was getting into the process alongside the bundled
# one. Carried rather than merely blocked, because this is where TLS comes
# from: without it an https:// address cannot be opened at all.
if [[ -d "$prefix/lib/gio/modules" ]]; then
    echo "Copying GIO modules..."
    mkdir -p "$resources/gio-modules"
    for module in "$prefix/lib/gio/modules/"*.so "$prefix/lib/gio/modules/"*.dylib; do
        [[ -f "$module" ]] && cp "$module" "$resources/gio-modules/"
    done
    chmod u+w "$resources/gio-modules/"* 2>/dev/null || true
fi

# --- Every library any of that links ------------------------------------
echo "Copying libraries..."
python3 - "$prefix" "$frameworks" "$app/Contents/MacOS/tineplayer" "$plugins" <<'PYTHON'
import os, subprocess, shutil, sys

prefixes, frameworks, binary, plugins = sys.argv[1:5]
prefixes = [p for p in prefixes.split(":") if p]


def resolve(dep):
    """Where a dependency actually lives, or None to leave it alone.

    GStreamer's package names its libraries by @rpath rather than by absolute
    path, so following only the absolute ones would walk almost nothing.
    System libraries under /usr/lib and /System are deliberately not resolved,
    since every Mac has them and copying them in would be wrong. Anything else
    found nowhere is left where it is, for `verify.sh` to catch: a path into
    the build machine ships a bundle that runs there and on no other.
    """
    for prefix in prefixes:
        if dep.startswith(prefix):
            return dep
    if dep.startswith("@rpath/"):
        for prefix in prefixes:
            candidate = os.path.join(prefix, "lib", dep[len("@rpath/"):])
            if os.path.exists(candidate):
                return candidate
    return None


def linked(path):
    out = subprocess.run(["otool", "-L", path], capture_output=True, text=True).stdout
    found = []
    for line in out.splitlines()[1:]:
        dep = line.split()[0]
        # A library's own install id is printed first, among its dependencies
        # and looking exactly like one. Following it copies every plugin into
        # Frameworks as well as its own directory, which is how the bundle
        # came to hold two of each.
        if os.path.basename(dep) == os.path.basename(path):
            continue
        target = resolve(dep)
        if target:
            found.append(target)
    return found


roots = [binary] + [os.path.join(plugins, f) for f in os.listdir(plugins)]
for extra in ("gio-modules", "libexec"):
    folder = os.path.join(os.path.dirname(plugins), extra)
    if os.path.isdir(folder):
        roots += [os.path.join(folder, f) for f in os.listdir(folder)
                  if not f.endswith(".cache")]
# The opened-by-name libraries were copied in before this ran.
roots += [os.path.join(frameworks, f) for f in os.listdir(frameworks)]

seen, queue = set(), [d for r in roots for d in linked(r)]
while queue:
    lib = queue.pop()
    # Keyed on the file name rather than the path it was reached by, so a
    # library reached through a symlink and through its real name is copied
    # once.
    name = os.path.basename(lib)
    real = os.path.realpath(lib)
    if name in seen or not os.path.exists(real):
        continue
    seen.add(name)
    copied = os.path.join(frameworks, name)
    if not os.path.exists(copied):
        shutil.copy2(real, copied)
    # Writable, because install_name_tool rewrites every one in a moment.
    os.chmod(copied, 0o644)
    queue.extend(linked(real))
print(f"  {len(os.listdir(frameworks))} libraries")
PYTHON

# The package has x264 and x265 beside everything else, so nothing GPL should
# have arrived with the walk.
if ls "$frameworks"/libx264* "$frameworks"/libx265* >/dev/null 2>&1; then
    echo "GPL encoders ended up in the bundle. Stopping rather than shipping that." >&2
    exit 1
fi

# The package is universal and the binary is one architecture, so the other
# half of every library would only double the download.
arch="$(lipo -archs "$app/Contents/MacOS/tineplayer")"
if [[ "$arch" != *" "* ]]; then
    echo "Thinning to $arch..."
    while IFS= read -r -d '' file; do
        if [[ "$(lipo -archs "$file" 2>/dev/null)" == *" "* ]]; then
            lipo "$file" -thin "$arch" -output "$file"
        fi
    done < <(find "$frameworks" "$plugins" "$resources/gio-modules" "$resources/libexec" \
        -type f -print0 2>/dev/null)
fi

# --- Point everything at the bundle -------------------------------------
echo "Repointing libraries..."
retarget() {
    local file="$1"
    otool -L "$file" |
        awk -v prefix="$prefix" 'NR > 1 && index($1, prefix) == 1 { print $1 }' |
        while read -r dep; do
            install_name_tool -change "$dep" "@rpath/$(basename "$dep")" "$file" 2>/dev/null || true
        done
}
for lib in "$frameworks"/*.dylib; do retarget "$lib"; done
for plugin in "$plugins"/*.dylib; do retarget "$plugin"; done
for module in "$resources/gio-modules/"*; do
    [[ -f "$module" ]] && retarget "$module"
done
retarget "$app/Contents/MacOS/tineplayer"

# Where @rpath resolves to, from each of the places things load from. The
# binary's own rpath into the framework, which build.rs adds so a build runs
# from target/, goes first: left in, it would load an installed GStreamer
# ahead of the bundled one.
otool -l "$app/Contents/MacOS/tineplayer" |
    awk '/cmd LC_RPATH/ { getline; getline; if ($2 ~ /^\//) print $2 }' |
    while read -r path; do
        install_name_tool -delete_rpath "$path" "$app/Contents/MacOS/tineplayer"
    done
install_name_tool -add_rpath "@executable_path/../Frameworks" \
    "$app/Contents/MacOS/tineplayer" 2>/dev/null || true
for lib in "$frameworks"/*.dylib; do
    install_name_tool -add_rpath "@loader_path" "$lib" 2>/dev/null || true
done
for plugin in "$plugins"/*.dylib; do
    install_name_tool -add_rpath "@loader_path/../../Frameworks" "$plugin" 2>/dev/null || true
done
for module in "$resources/gio-modules/"*; do
    [[ -f "$module" ]] || continue
    install_name_tool -add_rpath "@loader_path/../../Frameworks" "$module" 2>/dev/null || true
done
if [[ -f "$resources/libexec/gst-plugin-scanner" ]]; then
    retarget "$resources/libexec/gst-plugin-scanner"
    install_name_tool -add_rpath "@loader_path/../../Frameworks" \
        "$resources/libexec/gst-plugin-scanner" 2>/dev/null || true
fi

# --- What GTK reads at runtime ------------------------------------------
echo "Copying GTK runtime data..."
mkdir -p "$resources/share/glib-2.0/schemas"
cp "$prefix/share/glib-2.0/schemas/gschemas.compiled" \
    "$resources/share/glib-2.0/schemas/" 2>/dev/null || true

# No icon theme: the symbolic icons the player draws are compiled into GTK.

# fontconfig's rules, which use_bundled_fonts includes. The package's
# fontconfig looks for them in a folder on the machine that built it, so
# without this copy a Mac with nothing installed has no rules at all. With -L
# because conf.d is links into share/fontconfig.
mkdir -p "$resources/etc"
cp -RL "$prefix/etc/fonts" "$resources/etc/"

# --- Fonts ---------------------------------------------------------------
# Under Resources, which is where use_bundled_fonts looks from inside a
# bundle. Without them the language menu falls back to the machine's own
# fonts, and macOS has none for most of the scripts in it.
echo "Fonts..."
mkdir -p "$resources/fonts"
if ! cp data/fonts/*.ttf "$resources/fonts/" 2>/dev/null; then
    echo "No fonts to bundle. Run packaging/fonts/build-fonts.py first." >&2
    exit 1
fi
echo "  $(ls "$resources/fonts"/*.ttf | wc -l | tr -d ' ') fonts"

# --- The paperwork ------------------------------------------------------
echo "Collecting licenses..."
cp LICENSE "$resources/licenses/TinePlayer-MIT.txt"
cp data/fonts/OFL.txt "$resources/licenses/NotoFonts-OFL.txt"
[[ -f THIRD-PARTY.md ]] && cp THIRD-PARTY.md "$resources/"
./packaging/macos/licenses.sh "$app" "$prefix"

# --- Sign ----------------------------------------------------------------
# Ad-hoc, which is not notarization: it makes the bundle run on the machine
# that built it, and on any Mac where the user chooses to allow it, but a copy
# downloaded from the internet is still quarantined until someone opens it
# from the right-click menu. Notarization needs a paid Apple developer
# account, and is a decision for release rather than a step here.
#
# Every library on its own, innermost first, and the bundle last. --deep does
# not do this properly: it leaves nested libraries with the signatures they
# had before install_name_tool rewrote them, and macOS then kills the process
# on launch with no message beyond SIGKILL.
echo "Signing (ad-hoc)..."
find "$app" \( -name "*.dylib" -o -name "*.so" \) -print0 |
    xargs -0 -n1 codesign --force --timestamp=none --sign - 2>/dev/null || true
[[ -f "$resources/libexec/gst-plugin-scanner" ]] &&
    codesign --force --sign - "$resources/libexec/gst-plugin-scanner" 2>/dev/null || true
codesign --force --sign - "$app/Contents/MacOS/tineplayer" 2>/dev/null || true
codesign --force --sign - "$app" 2>/dev/null ||
    echo "  codesign failed, which only matters once this is distributed"

if ! codesign --verify --deep "$app" 2>/dev/null; then
    echo "  signature does not verify; the bundle will be killed on launch" >&2
fi

size="$(du -sh "$app" | cut -f1)"
echo
echo "Bundled $app ($size)"
echo
echo "Test it on a Mac without GStreamer installed, which is the only test that"
echo "proves it is self-contained."
