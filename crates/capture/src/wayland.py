"""XDG ScreenCast portal client. Stdout is reserved for the framed BGRA stream."""
import os
import secrets
import struct
import sys

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst

BUS = "org.freedesktop.portal.Desktop"
ROOT = "/org/freedesktop/portal/desktop"
CAST = "org.freedesktop.portal.ScreenCast"
V = GLib.Variant


def request(bus, method, signature, args, options):
    token = "cliprs_" + secrets.token_hex(12)
    sender = bus.get_unique_name()[1:].replace(".", "_")
    path = f"{ROOT}/request/{sender}/{token}"
    loop = GLib.MainLoop()
    result = []

    def response(_bus, _sender, _path, _iface, _signal, data):
        result.append(data.unpack())
        loop.quit()

    subscription = bus.signal_subscribe(
        BUS, "org.freedesktop.portal.Request", "Response", path, None,
        Gio.DBusSignalFlags.NONE, response)
    try:
        options["handle_token"] = V("s", token)
        reply = bus.call_sync(BUS, ROOT, CAST, method, V(signature, (*args, options)),
                              None, Gio.DBusCallFlags.NONE, 10000, None)
        if reply.unpack()[0] != path:
            raise RuntimeError("Unexpected portal request path")
        loop.run()
    finally:
        bus.signal_unsubscribe(subscription)
    status, values = result[0]
    if status:
        raise RuntimeError("Screen sharing cancelled or refused")
    return values


def stream(bus, session, node, properties, width, height, fps):
    reply, descriptors = bus.call_with_unix_fd_list_sync(
        BUS, ROOT, CAST, "OpenPipeWireRemote", V("(oa{sv})", (session, {})),
        None, Gio.DBusCallFlags.NONE, 10000, None, None)
    fd = descriptors.get(reply.unpack()[0])
    if not width:
        raw_size = properties.get("size", (1920, 1080))
        if isinstance(raw_size, (tuple, list)) and len(raw_size) == 2 and raw_size[0] >= 2 and raw_size[1] >= 2:
            width, height = int(raw_size[0]), int(raw_size[1])
        else:
            width, height = 1920, 1080
    width, height = width & ~1, height & ~1
    if not (2 <= width <= 16384 and 2 <= height <= 16384 and width * height <= 67108864):
        raise ValueError("Unsupported stream size")
    pipeline = Gst.parse_launch(
        f"pipewiresrc name=source fd={fd} do-timestamp=true ! "
        "queue max-size-buffers=2 leaky=downstream ! videoconvert ! videoscale add-borders=true ! "
        f"videorate ! video/x-raw,format=BGRA,width={width},height={height},framerate={fps}/1 ! "
        "fdsink fd=1 sync=false")
    source = pipeline.get_by_name("source")
    serial = properties.get("pipewire-serial")
    if serial and source.find_property("target-object"):
        source.set_property("target-object", str(serial))
    else:
        source.set_property("path", str(node))
    loop = GLib.MainLoop()
    events = pipeline.get_bus()
    events.add_signal_watch()
    def on_error(_bus, msg):
        err, debug = msg.parse_error()
        sys.stderr.write(f"GStreamer error: {err.message} ({debug})\n")
        sys.stderr.flush()
        loop.quit()

    events.connect("message::error", on_error)
    events.connect("message::eos", lambda *_: loop.quit())
    bus.signal_subscribe(BUS, "org.freedesktop.portal.Session", "Closed", session,
                         None, Gio.DBusSignalFlags.NONE, lambda *_: loop.quit())
    os.write(1, struct.pack("<II", width, height))
    try:
        if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("PipeWire stream failed")
        loop.run()
    finally:
        pipeline.set_state(Gst.State.NULL)


def main(window_only, cursor, width, height, fps):
    Gst.init(None)
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    props = bus.call_sync(BUS, ROOT, "org.freedesktop.DBus.Properties", "GetAll",
                          V("(s)", (CAST,)), None, Gio.DBusCallFlags.NONE, 10000, None).unpack()[0]
    types = props["AvailableSourceTypes"] & (2 if window_only else 3)
    if not types:
        raise RuntimeError("Window sharing unavailable. Choose Clip everything for a monitor.")
    session = request(bus, "CreateSession", "(a{sv})", (), {
        "session_handle_token": V("s", "cliprs_" + secrets.token_hex(12))})["session_handle"]
    options = {"types": V("u", types), "multiple": V("b", False)}
    if cursor and props.get("AvailableCursorModes", 0) & 2:
        options["cursor_mode"] = V("u", 2)
    request(bus, "SelectSources", "(oa{sv})", (session,), options)
    streams = request(bus, "Start", "(osa{sv})", (session, ""), {}).get("streams", [])
    if not streams:
        raise RuntimeError("No video stream returned by portal")
    (node, properties), = streams
    if window_only and properties.get("source_type", 2) != 2:
        raise RuntimeError("Expected a window")
    stream(bus, session, node, properties, width, height, fps)


if __name__ == "__main__":
    main(*map(int, sys.argv[1:]))
