"""Exercise OpenSubsonic form requests against a real, disposable Navidrome installation."""

from http.client import HTTPConnection
from io import BytesIO
import json
import os
import unittest
from urllib.parse import urlencode, urlsplit
import wave

from navidrome_fixture import navidrome


@unittest.skipUnless(os.getenv("NAVIDROME_BIN"), "Set NAVIDROME_BIN to run the integration test")
class NavidromeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = cls.enterClassContext(navidrome(os.environ["NAVIDROME_BIN"]))

    def post(self, account, name, endpoint, byte_range=None):
        request = {"c": "ListenMesh", "v": "1.16.1", "f": "json",
                   "apiKey": self.server.keys[account], "id": self.server.songs[name]}
        if endpoint == "stream":
            request["format"] = "raw"
        headers = {"Content-Type": "application/x-www-form-urlencoded", "Accept-Encoding": "identity"}
        if byte_range:
            headers["Range"] = byte_range
        url = urlsplit(self.server.url)
        client = HTTPConnection(url.hostname, url.port, timeout=10)
        try:
            client.request("POST", f"{url.path}/rest/{endpoint}.view", urlencode(request), headers)
            with client.getresponse() as reply:
                self.assertEqual(reply.status, 206 if byte_range else 200)
                return reply.headers, reply.read()
        finally:
            client.close()

    def test_independent_form_posts(self):
        self.assertTrue(self.server.keys[0] != self.server.keys[1])
        for index, key in enumerate(self.server.keys):
            self.assertFalse(key in repr(self.server))
            headers, data = self.post(index, "one", "getSong")
            self.assertEqual(headers.get_content_type(), "application/json")
            result = json.loads(data)["subsonic-response"]
            self.assertEqual(result["status"], "ok")
            self.assertEqual(result["song"]["id"], self.server.songs["one"])

    def test_raw_audio_and_seek(self):
        for name, duration in (("one", 48), ("two", 2)):
            headers, data = self.post(0, name, "stream")
            self.assertEqual(headers.get_content_maintype(), "audio")
            self.assertEqual(int(headers["Content-Length"]), len(data))
            with wave.open(BytesIO(data)) as wav:
                self.assertEqual(wav.getparams()[:4], (1, 2, 44_100, duration * 44_100))
            for index in range(2):
                head, part = self.post(index, name, "stream", "bytes=4096-8191")
                self.assertEqual(head["Content-Range"], f"bytes 4096-8191/{len(data)}")
                self.assertEqual(part, data[4096:8192])

    def test_second_account_cannot_access_private_track(self):
        headers, _ = self.post(0, "private", "stream")
        self.assertEqual(headers.get_content_maintype(), "audio")
        for endpoint in ("getSong", "stream"):
            # Navidrome hides the inaccessible track behind an HTTP 200 JSON error.
            headers, body = self.post(1, "private", endpoint)
            self.assertEqual(headers.get_content_type(), "application/json")
            result = json.loads(body)["subsonic-response"]
            self.assertEqual(result["status"], "failed")
            self.assertEqual(result["error"]["code"], 70)


if __name__ == "__main__":
    if not os.getenv("NAVIDROME_BIN"):
        raise SystemExit("Set NAVIDROME_BIN to the local Navidrome executable")
    unittest.main()
