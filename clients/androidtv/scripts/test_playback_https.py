"""Tests for the HTTPS mode of playback_fixture.py (#838). Loopback sockets and openssl only; no SDK or emulator.

Run: python3 -m unittest -q clients/androidtv/scripts/test_playback_https.py
"""
from __future__ import annotations

import base64
import contextlib
import http.client
import io
import pathlib
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import playback_fixture as pf  # noqa: E402

MASTER = b"#EXTM3U\n"


class HttpsFeedTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tls_dir = pathlib.Path(tmp.name)
        self.feed = pf.Feed({"master.m3u8": MASTER}, tls_dir=self.tls_dir).start()
        self.addCleanup(self.feed.stop)

    def trusting(self) -> ssl.SSLContext:
        """Trusts only the published certificate, with hostname checks on."""
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cadata=base64.b64decode(self.feed.certificate_der_b64, validate=True))
        return context

    def request(self, path: str, method: str = "GET", body: bytes | None = None, context=None) -> tuple[int, bytes]:
        conn = http.client.HTTPSConnection("127.0.0.1", self.feed.port, timeout=5, context=context or self.trusting())
        try:
            conn.request(method, path, body)
            reply = conn.getresponse()
            return reply.status, reply.read()
        finally:
            conn.close()

    def route(self, name: str) -> str:
        return f"/cast/{self.feed.token}/{name}"

    def test_media_and_post_routes_work_over_https(self):
        self.assertEqual(self.request(self.route("master.m3u8")), (200, MASTER))
        self.assertEqual(self.request(self.route("ladder"), "POST", b"{}")[0], 404)
        self.assertEqual(self.request(self.route("report"), "POST", b"{}")[0], 204)
        self.assertEqual(self.feed.counts, {"m3u8": 1, "post_ladder": 1, "post_report": 1})

    def test_default_trust_wrong_host_and_plain_http_are_refused_without_stopping_the_feed(self):
        with self.assertRaises(ssl.SSLCertVerificationError):
            self.request(self.route("master.m3u8"), context=ssl.create_default_context())
        with socket.create_connection(("127.0.0.1", self.feed.port), timeout=5) as raw:
            with self.assertRaises(ssl.SSLCertVerificationError):
                self.trusting().wrap_socket(raw, server_hostname="localhost")
        plain = http.client.HTTPConnection("127.0.0.1", self.feed.port, timeout=5)
        self.addCleanup(plain.close)
        with self.assertRaises((http.client.HTTPException, OSError)):
            plain.request("GET", self.route("master.m3u8"))
            plain.getresponse()
        self.assertEqual(self.feed.counts, {})
        self.assertEqual(self.request(self.route("master.m3u8"))[0], 200)

    def test_certificate_is_short_lived_and_for_loopback_only(self):
        with socket.create_connection(("127.0.0.1", self.feed.port), timeout=5) as raw:
            with self.trusting().wrap_socket(raw, server_hostname="127.0.0.1") as tls:
                cert = tls.getpeercert()
                self.assertEqual(tls.getpeercert(True), base64.b64decode(self.feed.certificate_der_b64))
        self.assertEqual(cert["subjectAltName"], (("IP Address", "127.0.0.1"),))
        start, end = (ssl.cert_time_to_seconds(cert[key]) for key in ("notBefore", "notAfter"))
        self.assertEqual(end - start, 24 * 3600)
        self.assertLessEqual(start, time.time())

    def test_each_feed_has_its_own_certificate_and_leaves_no_key(self):
        other = pf.Feed({"master.m3u8": MASTER}, tls_dir=self.tls_dir)
        self.addCleanup(other.server.server_close)
        self.assertNotEqual(other.certificate_der_b64, self.feed.certificate_der_b64)
        self.assertEqual(list(self.tls_dir.iterdir()), [])

    def test_failed_generation_removes_the_key_and_reports_no_detail(self):
        def broken(args, **_):
            key = pathlib.Path(args[args.index("-keyout") + 1])
            self.assertEqual(key.parent.stat().st_mode & 0o777, 0o700)
            key.write_text("SECRET KEY")
            raise subprocess.CalledProcessError(1, args, stderr=b"SECRET KEY")

        for failure in (broken, FileNotFoundError("openssl")):
            with self.subTest(failure=failure), mock.patch.object(pf.subprocess, "run", side_effect=failure):
                with self.assertRaises(pf.FixtureError) as caught:
                    pf.Feed({}, tls_dir=self.tls_dir)
                self.assertNotIn("SECRET", str(caught.exception))
                self.assertEqual(list(self.tls_dir.iterdir()), [])

    def test_stalled_handshake_delays_nobody_and_is_closed_at_the_deadline(self):
        with mock.patch.object(pf, "HANDSHAKE_TIMEOUT", 1.0):
            with socket.create_connection(("127.0.0.1", self.feed.port), timeout=5) as silent:
                silent.sendall(b"\x16")  # the first byte of a ClientHello, then nothing
                self.assertEqual(self.request(self.route("master.m3u8"))[0], 200)
                silent.settimeout(0.05)
                with self.assertRaises(TimeoutError):  # still open: the request above did not wait for it
                    silent.recv(1)
                silent.settimeout(5)
                with contextlib.suppress(ConnectionResetError):
                    self.assertEqual(silent.recv(1), b"")

    def test_slow_drip_cannot_extend_the_handshake(self):
        with mock.patch.object(pf, "HANDSHAKE_TIMEOUT", 0.5):
            with socket.create_connection(("127.0.0.1", self.feed.port), timeout=5) as drip:
                began = time.monotonic()
                with self.assertRaises(OSError):
                    drip.sendall(b"\x16\x03\x01\x02\x00")  # a 512-byte record that never completes
                    while time.monotonic() - began < 4:
                        time.sleep(0.1)
                        drip.sendall(b"\x01" if time.monotonic() - began < 0.15 else b"\x00")
                self.assertLess(time.monotonic() - began, 3)

    def test_acknowledgements_are_sequential_and_can_be_polled_again(self):
        polls = lambda: [self.request(self.route(f"ack-{n}"))[0] for n in range(1, 5)]
        self.assertEqual(polls(), [404] * 4)
        for wrong in (0, 2, 4, -1):
            with self.subTest(wrong=wrong), self.assertRaises(pf.FixtureError):
                self.feed.acknowledge(wrong)
        for step in range(1, 5):
            self.feed.acknowledge(step)
            for _ in range(2):
                self.assertEqual(polls(), [204] * step + [404] * (4 - step))
            with self.assertRaises(pf.FixtureError):
                self.feed.acknowledge(step)
        with self.assertRaises(pf.FixtureError):
            self.feed.acknowledge(5)
        self.assertEqual(self.feed.counts, {})

    def test_acknowledgement_route_is_exact_and_read_only(self):
        self.feed.acknowledge(1)
        for path in (f"/cast/{'A' * 43}/ack-1", "/ack-1", *(self.route(n) for n in
                     ("ack-0", "ack-5", "ack-01", "ack-1x", "ack-1/", "ack-1?x=1", "ack-"))):
            with self.subTest(path=path.replace(self.feed.token, "<token>")):
                self.assertEqual(self.request(path)[0], 404)
        self.assertEqual(self.request(self.route("ack-2"), "POST", b"{}")[0], 404)
        self.assertEqual(self.request(self.route("ack-2"))[0], 404)

    def test_nothing_is_logged(self):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.request(self.route("master.m3u8"))
            self.request(self.route("ack-1"))
            self.request(self.route("missing"))
            with self.assertRaises(ssl.SSLCertVerificationError):
                self.request(self.route("master.m3u8"), context=ssl.create_default_context())
            self.feed.stop()
        self.assertEqual((out.getvalue(), err.getvalue()), ("", ""))
        self.assertNotIn(self.feed.token, " ".join(self.feed.counts))


class PlainFeedTests(unittest.TestCase):
    def test_default_feed_stays_http_without_acknowledgements(self):
        feed = pf.Feed({"master.m3u8": MASTER}).start()
        self.addCleanup(feed.stop)
        self.assertIsNone(feed.certificate_der_b64)
        with self.assertRaises(pf.FixtureError):
            feed.acknowledge(1)
        for name, status in (("master.m3u8", 200), ("ack-1", 404)):
            conn = http.client.HTTPConnection("127.0.0.1", feed.port, timeout=5)
            self.addCleanup(conn.close)
            conn.request("GET", f"/cast/{feed.token}/{name}")
            self.assertEqual(conn.getresponse().status, status)
        self.assertEqual(feed.counts, {"m3u8": 1, "not_found": 1})


if __name__ == "__main__":
    unittest.main()
