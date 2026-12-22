"""Exercise the portal protocol with mocked replies and a real GStreamer pipeline."""
import importlib.util
import os
from pathlib import Path
import struct
from concurrent.futures import ThreadPoolExecutor
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "portal", Path(__file__).resolve().parents[1] / "crates/capture/src/wayland.py")
portal = importlib.util.module_from_spec(spec)
spec.loader.exec_module(portal)
Gst, V = portal.Gst, portal.V
Gst.init(None)


class Bus:
    def __init__(self, types=3, deny=False):
        self.types = types
        self.deny = deny
        self.selection = None

    def get_unique_name(self):
        return ":1.43"

    def signal_subscribe(self, sender, iface, name, path, arg, flags, callback):
        self.response = callback
        return 1

    def signal_unsubscribe(self, ident):
        pass

    def call_sync(self, bus, path, iface, method, args, *unused):
        if method == "GetAll":
            return V("(a{sv})", ({"AvailableSourceTypes": V("u", self.types)},))
        options = args.unpack()[-1]
        if method == "SelectSources":
            self.selection = options["types"]
        values = {
            "CreateSession": {"session_handle": V("s", "/session")},
            "SelectSources": {},
            "Start": {"streams": V("a(ua{sv})", [(77, {"source_type": V("u", 2)})])}
        }[method]
        status = int(self.deny and method == "Start")
        resp = V("(ua{sv})", (status, values))
        portal.GLib.idle_add(self.response, None, None, None, None, None, resp)
        return V("(o)", (portal.ROOT + "/request/1_43/" + options["handle_token"],))


class PortalTests(unittest.TestCase):
    def test_types_and_cancel(self):
        for window_only, types, deny, expected in [
            (1, 3, False, 2), (0, 3, False, 3), (0, 1, False, 1),
            (1, 1, False, None), (1, 3, True, None)
        ]:
            bus = Bus(types, deny)
            with patch.object(portal.Gio, "bus_get_sync", return_value=bus), \
                    patch.object(portal, "stream") as stream:
                if expected:
                    portal.main(window_only, 1, 640, 360, 30)
                    self.assertEqual(bus.selection, expected)
                    stream.assert_called_once()
                else:
                    with self.assertRaises(RuntimeError):
                        portal.main(window_only, 1, 640, 360, 30)
                    stream.assert_not_called()

    def test_frame_format(self):
        # Check the real PipeWire element, then feed known pixels instead of a live session.
        parse = Gst.parse_launch
        def sample_pipeline(desc):
            original = parse(desc)
            self.assertIsNotNone(original.get_by_name("source"))
            return parse("videotestsrc name=source num-buffers=3 ! " + desc.split("!", 1)[1])

        bus = Bus()
        from unittest.mock import Mock
        bus.call_with_unix_fd_list_sync = Mock(return_value=(V("(h)", (0,)), Mock(get=lambda _: 7)))
        with ThreadPoolExecutor(1) as pool, patch.object(Gst, "parse_launch", sample_pipeline), \
                patch.object(Gst.Element, "set_property", return_value=None):
            read_fd, write_fd = os.pipe()
            def consume():
                with os.fdopen(read_fd, "rb") as output:
                    return output.read()
            future = pool.submit(consume)
            saved = os.dup(1)
            try:
                os.dup2(write_fd, 1)
                os.close(write_fd)
                portal.stream(bus, "/session", 77, {}, 320, 180, 30)
            finally:
                os.dup2(saved, 1)
                os.close(saved)
            raw = future.result(timeout=10)
            self.assertEqual(struct.unpack("<II", raw[:8]), (320, 180))
            pixels = raw[8:]
            self.assertGreaterEqual(len(pixels), 320 * 180 * 4)
            self.assertEqual(len(pixels) % (320 * 180 * 4), 0)


if __name__ == "__main__":
    unittest.main()
