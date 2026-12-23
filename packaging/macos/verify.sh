#!/usr/bin/env bash
# Checks a finished bundle for the two faults that do not announce themselves.
#
# Run by package.sh once the bundle is filled and repointed.
#
# Both of these ship happily. A bundle with the wrong GTK launches, plays film,
# and is silent to a screen reader; a bundle holding a path into the build
# machine launches on that machine and nowhere else. Neither produces an error
# at any point, which is why they are asserted here rather than trusted.
set -euo pipefail

cd "$(dirname "$0")/../.."

app="${1:-dist/macos/TinePlayer.app}"
frameworks="$app/Contents/Frameworks"
if [[ ! -d "$frameworks" ]]; then
    echo "No bundle at $app. Run: ./packaging/macos/package.sh" >&2
    exit 1
fi

failed=0

# --- Nothing may point outside the bundle -------------------------------
#
# Everything bundled was rewritten to @rpath. Anything still naming an
# absolute path under /Users, /Library/Frameworks or a Homebrew prefix was
# missed by the walk, and
# the bundle depends on a machine it will not be run on. System libraries
# under /usr/lib and /System are the exception and are meant to stay.
#
# A library's own install id is printed first by `otool -L`, among its
# dependencies and looking exactly like one - the same trap `contents.sh`
# documents in `linked()`. It is not a dependency and nothing loads by it once
# every reference has been rewritten to @rpath, so an id still naming the
# build machine is harmless and is skipped by name here. Counting it reported every
# bundled library as broken.
#
# Collected into one string rather than checked in a loop with `set -e` in
# force: a grep that matches nothing exits non-zero, and under `pipefail` that
# is the *success* case aborting the script. Every pipeline here therefore
# ends in `|| true` and the verdict is read from what it produced.
echo "Checking for paths outside the bundle..."
outside=""
while read -r file; do
    strays="$(otool -L "$file" 2>/dev/null | tail -n +2 | awk '{print $1}' |
        grep -E '^(/Users/|/Library/Frameworks/|/opt/homebrew/|/usr/local/)' |
        grep -v "/$(basename "$file")\$" || true)"
    # An absolute rpath is the same fault one step removed: dyld searches it
    # first, so an installed GStreamer would be loaded instead of the bundle's.
    strays+="$(otool -l "$file" 2>/dev/null |
        awk '/cmd LC_RPATH/ { getline; getline; if ($2 ~ /^\//) print "\n" $2 " (rpath)" }' || true)"
    strays="$(sed '/^$/d' <<< "$strays")"
    if [[ -n "$strays" ]]; then
        outside+="  ${file#"$app/"}"$'\n'
        while read -r dep; do
            [[ -n "$dep" ]] && outside+="    $dep"$'\n'
        done <<< "$strays"
    fi
done < <(find "$app/Contents" -type f \( -name "*.dylib" -o -name "*.so" -o -perm +111 \) 2>/dev/null || true)

if [[ -n "$outside" ]]; then
    echo "Bundle depends on paths outside itself:" >&2
    printf '%s' "$outside" >&2
    failed=1
else
    echo "  none"
fi

# --- The GTK inside has to be the one with AccessKit --------------------
#
# GTK states this about itself, in the backend list it prints for GTK_A11Y.
# Built without it, that line reads "accesskit - Disabled during GTK build" and
# every Mac user gets a window a screen reader cannot see into. GStreamer's
# package builds it in; Homebrew's gtk4 does not, so this is the check that
# says which GTK got bundled.
#
# Asserted rather than assumed because the way it goes wrong is quiet: a build
# that compiles against one GTK and links another produces a working player
# with no accessibility and no complaint.
#
# The line is captured and then matched, rather than tested with `grep -q` in
# a condition. Under `pipefail` a matching `grep -q` reports *failure*: it
# exits the moment it matches, `strings` is killed by SIGPIPE, and the
# pipeline takes 141 from it - so the branch that matches is the branch that
# looks false. Measured here, not reasoned about: 141 with pipefail and 0
# without, on the same command.
echo "Checking the bundled GTK for the AccessKit backend..."
gtk="$(find "$frameworks" -name "libgtk-4*.dylib" -type f 2>/dev/null | head -1 || true)"
line="$(strings "$gtk" 2>/dev/null | grep -m1 "accesskit -" || true)"
if [[ -z "$gtk" ]]; then
    echo "  no libgtk-4 in the bundle at all" >&2
    failed=1
elif [[ "$line" == *"Use the AccessKit"* ]]; then
    echo "  $(basename "$gtk"): AccessKit enabled"
elif [[ "$line" == *"Disabled during GTK build"* ]]; then
    echo "  $(basename "$gtk"): built WITHOUT AccessKit" >&2
    echo "  A screen reader will see the window and nothing inside it." >&2
    echo "  Build against GStreamer's macOS package, whose GTK has it." >&2
    failed=1
else
    echo "  $(basename "$gtk"): cannot tell - no accesskit line at all" >&2
    echo "  This GTK may predate 4.18, which is where the backend arrived." >&2
    failed=1
fi

# --- The license paperwork has to be there ------------------------------
#
# `licenses.sh` copies it from the GStreamer package's share/licenses, which
# only the development package installs. A runtime-only install packages a
# bundle that works perfectly and carries no terms for anything in it, so the
# projects no bundle can be without are checked by name.
echo "Checking the license paperwork..."
licenses="$app/Contents/Resources/licenses"
absent=""
for project in BUNDLED-VERSIONS.txt glib gtk gstreamer-1.0 ffmpeg accesskit-c; do
    [[ -e "$licenses/$project" ]] || absent+=" $project"
done
if [[ -n "$absent" ]]; then
    echo "  missing from $licenses:$absent" >&2
    failed=1
else
    echo "  present"
fi

# --- FFmpeg has to be the LGPL build ------------------------------------
#
# TinePlayer is MIT, and stays MIT only because everything shipped beside it
# is LGPL or more permissive. FFmpeg is the one that could change that:
# A build with x264 and x265 linked, as Homebrew's is, is GPL and would take
# the whole distribution with it, so the copy bundled is GStreamer's own build
# without them. That is a claim about somebody else's binary, and it is the
# single claim holding up the license of the whole package.
#
# FFmpeg answers it itself. Each library records the license its configure
# flags produced, so this reads the binary rather than trusting where it came
# from. `contents.sh` already refuses GPL *encoders*; this is the same
# question one level down, about the build rather than the plugin list.
echo "Checking the bundled FFmpeg is LGPL..."
ffmpeg_seen=0
for lib in "$frameworks"/libav*.dylib "$frameworks"/libsw*.dylib; do
    [[ -f "$lib" ]] || continue
    ffmpeg_seen=1
    stated="$(strings "$lib" 2>/dev/null | grep -m1 " license: " || true)"
    if [[ -z "$stated" ]]; then
        echo "  $(basename "$lib"): states no license at all" >&2
        failed=1
    elif [[ "$stated" != *"LGPL"* ]]; then
        echo "  $stated" >&2
        echo "  This is not the LGPL build. Shipping it would make the whole" >&2
        echo "  distribution GPL, and TinePlayer claims MIT." >&2
        failed=1
    fi
done
gpl="$(strings "$frameworks"/libav*.dylib "$frameworks"/libsw*.dylib 2>/dev/null |
    grep -m1 -- "--enable-gpl\|--enable-nonfree" || true)"
if [[ -n "$gpl" ]]; then
    echo "  built with $gpl" >&2
    failed=1
fi
if (( ffmpeg_seen )); then
    (( failed )) || echo "  LGPL, built without x264 or x265"
else
    echo "  no FFmpeg in the bundle" >&2
    failed=1
fi

if (( failed )); then
    echo "Bundle verification failed." >&2
    exit 1
fi
echo "Bundle verified."
