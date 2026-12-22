#!/bin/sh
set -eu
cd "$(dirname "$0")"
if [ "$(uname -sm)" != "Linux x86_64" ]; then
    echo "Ta paczka wymaga Linuksa x86-64." >&2
    exit 1
fi
./cliprs --version
for tool in ffmpeg ffprobe; do
    command -v "$tool" >/dev/null || { echo "Brakuje $tool. Zainstaluj pakiet ffmpeg." >&2; exit 1; }
done
if ! ffmpeg -hide_banner -encoders 2>/dev/null | grep -qw libx264; then
    echo "Zainstaluj FFmpeg z obsługą libx264." >&2
    exit 1
fi
if [ "${1:-}" = "--test" ]; then
    dir=$(mktemp -d ./test-XXXXXX)
    ./cliprs test-capture --target test --seconds 5 --window 5 --fps 30 --resolution 720p --out "$dir/test.mp4"
    ffprobe -v error -show_entries stream=codec_name,width,height -of compact "$dir/test.mp4"
    echo "Plik testowy zapisany w $dir/test.mp4"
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
        raise SystemExit("Brak elementu GStreamer " + plugin)
'; then
        echo "Wayland wymaga python3-gi, python3-gst-1.0, gstreamer1.0-pipewire i gstreamer1.0-plugins-base (nazwy z Debiana)." >&2
        exit 1
    fi
elif [ -z "${DISPLAY:-}" ]; then
    echo "Uruchom Cliprs z sesji graficznej lub wpisz ./start.sh --test." >&2
    exit 1
elif ! ffmpeg -hide_banner -devices 2>/dev/null | grep -qw x11grab; then
    echo "Zainstaluj FFmpeg z obsługą x11grab." >&2
    exit 1
fi
if ! command -v parec >/dev/null; then
    echo "Brakuje parec. Do nagrywania dźwięku doinstaluj narzędzia PulseAudio." >&2
fi
exec ./cliprs
