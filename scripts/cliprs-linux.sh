#!/bin/sh
set -eu
export LC_ALL=C
export LANG=C
cd "$(dirname "$0")"
if [ "$(uname -sm)" != "Linux x86_64" ]; then
    echo "This package requires Linux x86_64." >&2
    exit 1
fi
./cliprs --version
for tool in ffmpeg ffprobe; do
    command -v "$tool" >/dev/null || { echo "Missing $tool. Please install the ffmpeg package." >&2; exit 1; }
done
if ! ffmpeg -hide_banner -encoders 2>/dev/null | grep -qw libx264; then
    echo "Please install FFmpeg with libx264 support." >&2
    exit 1
fi
if [ "${1:-}" = "--test" ]; then
    dir=$(mktemp -d ./test-XXXXXX)
    ./cliprs test-capture --target test --seconds 5 --window 5 --fps 30 --resolution 720p --out "$dir/test.mp4"
    ffprobe -v error -show_entries stream=codec_name,width,height -of compact "$dir/test.mp4"
    echo "Test clip saved to $dir/test.mp4"
    exit 0
fi
if [ "${XDG_SESSION_TYPE:-}" = wayland ] || { [ "${XDG_SESSION_TYPE:-}" != x11 ] && [ -n "${WAYLAND_DISPLAY:-}" ]; }; then
    if ! /usr/bin/python3 -I -c '
import gi
gi.require_version("Gst", "1.0")
from gi.repository import Gio, Gst
Gst.init(None)
for plugin in ("pipewiresrc", "videoconvert", "videoscale", "videorate", "fdsink"):
    if not Gst.ElementFactory.find(plugin):
        raise SystemExit("Missing GStreamer element: " + plugin)
'; then
        echo "Wayland requires python3-gi, python3-gst-1.0, gstreamer1.0-pipewire, and gstreamer1.0-plugins-base (Debian package names)." >&2
        exit 1
    fi
elif [ -z "${DISPLAY:-}" ]; then
    echo "Run Cliprs from a graphical session or run ./start.sh --test." >&2
    exit 1
elif ! ffmpeg -hide_banner -devices 2>/dev/null | grep -qw x11grab; then
    echo "Please install FFmpeg with x11grab support." >&2
    exit 1
fi
if ! command -v parec >/dev/null; then
    echo "Missing parec. Install PulseAudio utilities to record audio." >&2
fi
exec ./cliprs
