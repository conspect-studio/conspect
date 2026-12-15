"""Controlled synthetic HLS feed for the Android TV playback capture (#848).

Serves scripts/fixtures/hls (made by make-hls-fixture.sh from ffmpeg test generators: no customer or third-party
media) on 127.0.0.1 under the Cast token route `/cast/<token>/<file>` the app's HLS path expects. The ladder answers
404 (no engine), reports answer 204. It is an Android-local feed, NOT a Conspect engine and NOT a Cast sender.
Every file is checked against fixture-manifest.json before serving; anything else is a 404.
"""
from __future__ import annotations

import hashlib
import json
import pathlib
import re
import secrets
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
FIXTURE = HERE / "fixtures" / "hls"
MANIFEST = HERE / "fixtures" / "fixture-manifest.json"
TYPES = {".m3u8": "application/vnd.apple.mpegurl", ".ts": "video/mp2t", ".vtt": "text/vtt"}
ROUTE = re.compile(r"/cast/([A-Za-z0-9_-]{43})/([A-Za-z0-9_.-]{1,64})")
POST_ROUTES = ("ladder", "report")
MAX_POST_BODY = 65536
# Counter keys are this fixed set: nothing a client sends (path, query, token, header, body) becomes a key.
COUNTER_KEYS = ("m3u8", "ts", "vtt", "post_ladder", "post_report", "not_found", "bad_request")


class FixtureError(Exception):
    pass


def verified_fixture(root: pathlib.Path = FIXTURE, manifest: pathlib.Path = MANIFEST) -> dict[str, bytes]:
    """name -> bytes of exactly the files the manifest lists, each matching its digest; extras or gaps are refused."""
    expected = json.loads(manifest.read_text())
    present = {p.name for p in root.iterdir() if p.is_file()} if root.is_dir() else set()
    if not expected or present != set(expected):
        raise FixtureError(f"fixture files {sorted(present ^ set(expected))} differ from the manifest")
    files = {}
    for name, digest in expected.items():
        data = (root / name).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise FixtureError(f"{name} does not match its manifest digest")
        files[name] = data
    return files


class Feed:
    """A running feed. `counts` maps a request kind to a count; the token is never logged or recorded."""

    def __init__(self, files: dict[str, bytes] | None = None) -> None:
        self.files = files if files is not None else verified_fixture()
        self.token = secrets.token_urlsafe(32)  # 43 base64url characters, as the app's LOAD check requires
        self.counts: dict[str, int] = {}
        self._lock = threading.Lock()
        feed = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args) -> None:  # request lines hold the token
                pass

            def _answer(self, status: int, body: bytes = b"", kind: str = "text/plain") -> None:
                self.send_response(status)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _route(self) -> tuple[str, str] | None:
                """(kind, name) for an exact `/cast/<this feed's token>/<name>` path, else None. No query, no extras."""
                match = ROUTE.fullmatch(self.path)
                if not match or not secrets.compare_digest(match.group(1), feed.token):
                    return None
                return match.group(2), ""

            def do_GET(self) -> None:
                route = self._route()
                name = route[0] if route else ""
                if name not in feed.files:
                    feed.count("not_found")
                    return self._answer(404)
                feed.count(pathlib.PurePosixPath(name).suffix.lstrip("."))
                self._answer(200, feed.files[name], TYPES[pathlib.PurePosixPath(name).suffix])

            def do_POST(self) -> None:
                route = self._route()
                name = route[0] if route else ""
                if name not in POST_ROUTES:
                    feed.count("not_found")
                    return self._answer(404)
                raw = self.headers.get("Content-Length", "")
                if not re.fullmatch(r"[0-9]{1,6}", raw) or int(raw) > MAX_POST_BODY:
                    feed.count("bad_request")
                    self.close_connection = True
                    return self._answer(400)
                self.rfile.read(int(raw))
                feed.count(f"post_{name}")
                self._answer(204 if name == "report" else 404)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def count(self, kind: str) -> None:
        if kind not in COUNTER_KEYS:
            raise ValueError("unlisted counter key")
        with self._lock:
            self.counts[kind] = self.counts.get(kind, 0) + 1

    def start(self) -> "Feed":
        self.thread.start()
        return self

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def digests(self) -> dict[str, str]:
        return {name: hashlib.sha256(data).hexdigest() for name, data in sorted(self.files.items())}
