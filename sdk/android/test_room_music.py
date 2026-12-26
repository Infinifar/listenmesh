"""Exercise the shared two-account catalog without an Android emulator."""

from http.client import HTTPConnection
import unittest
from urllib.parse import urlencode

from room_music import ACCOUNTS, TAIL, interval, music_server


class PairCatalogTest(unittest.TestCase):
    def setUp(self):
        self.port, self.catalog = self.enterContext(music_server())

    def post(self, endpoint, key, song=None, byte_range=None):
        form = {"apiKey": key}
        if song:
            form.update(c="ListenMesh", v="1.16.1", id=song, f="json")
            if endpoint == "stream":
                form["format"] = "raw"
        headers = {"Content-Type": "application/x-www-form-urlencoded"}
        if byte_range:
            headers["Range"] = byte_range
        path = "/music/playing" if endpoint == "playing" else f"/music/rest/{endpoint}.view"
        http = HTTPConnection("127.0.0.1", self.port, timeout=3)
        self.addCleanup(http.close)
        http.request("POST", path, urlencode(form), headers)
        response = http.getresponse()
        self.addCleanup(response.close)
        return response

    def test_both_players_must_render_before_either_receives_eof(self):
        exo, media = ACCOUNTS
        self.assertEqual(self.post("playing", exo).status, 409)
        first = self.post("stream", exo, "one")
        second = self.post("stream", media, "one")
        expected = self.catalog.tracks["one"]
        for response in first, second:
            self.assertEqual(response.status, 200)
            self.assertEqual(response.read(len(expected) - TAIL), expected[:-TAIL])
        self.assertEqual(self.post("playing", exo).status, 204)
        self.assertEqual(self.post("playing", exo).status, 409)
        self.assertFalse(self.catalog.release.is_set())
        self.assertEqual(self.post("playing", media).status, 204)
        self.assertTrue(self.catalog.release.is_set())
        for response in first, second:
            self.assertEqual(response.read(), expected[-TAIL:])
        with self.assertRaisesRegex(ValueError, "private range"):
            self.catalog.verify()

    def test_expired_tail_cannot_be_released_by_late_playback(self):
        key = ACCOUNTS[0]
        self.catalog.streams.add(key)
        self.catalog.expired = True
        self.assertEqual(self.post("playing", key).status, 409)
        self.assertFalse(self.catalog.first_play.is_set())
        self.assertFalse(self.catalog.release.is_set())
        with self.assertRaisesRegex(ValueError, "Both accounts"):
            self.catalog.verify()

    def test_permissions_apply_to_metadata_and_bytes(self):
        exo, media = ACCOUNTS
        for method in "getSong", "stream":
            self.assertEqual(self.post(method, "unknown", "one").status, 403)
            self.assertEqual(self.post(method, media, "private").status, 403)
            self.assertEqual(self.post(method, exo, "forbidden").status, 403)
        self.assertEqual(self.post("getSong", exo, "private").status, 200)
        part = self.post("stream", exo, "private", "bytes=8-11")
        self.assertEqual(part.status, 206)
        self.assertEqual(part.getheader("Content-Range"), f"bytes 8-11/{len(self.catalog.tracks['private'])}")
        self.assertEqual(part.read(), b"WAVE")
        with self.assertRaisesRegex(ValueError, "Both accounts"):
            self.catalog.verify()

    def test_invalid_and_open_ended_ranges(self):
        self.assertEqual(interval("bytes=3-", 8), (3, 8))
        self.assertEqual(interval("bytes=3-12", 8), (3, 8))
        for bad in ("bytes=7-6", "bytes=3-4,7-9", "bytes=9999999-"):
            self.assertEqual(self.post("stream", ACCOUNTS[0], "two", bad).status, 416)


if __name__ == "__main__":
    unittest.main()
