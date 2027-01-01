"""Controlled synthetic HLS feed for the Android TV playback capture (#848).

Serves scripts/fixtures/hls (made by make-hls-fixture.sh from ffmpeg test generators: no customer or third-party
media) on 127.0.0.1 under the Cast token route `/cast/<token>/<file>` the app's HLS path expects. The ladder answers
404 (no engine), reports answer 204. It is an Android-local feed, NOT a Conspect engine and NOT a Cast sender.
Every file is checked against fixture-manifest.json before serving; anything else is a 404.

`Feed(tls_dir=...)` serves the same routes over HTTPS with a certificate made for this feed alone, and lets the host
acknowledge capture steps that the instrumentation polls. The client must trust that one certificate itself.
"""
from __future__ import annotations

import base64
import hashlib
import json
import pathlib
import re
import secrets
import socket
import ssl
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = pathlib.Path(__file__).resolve().parent
FIXTURE = HERE / "fixtures" / "hls"
MANIFEST = HERE / "fixtures" / "fixture-manifest.json"
TYPES = {".m3u8": "application/vnd.apple.mpegurl", ".ts": "video/mp2t", ".vtt": "text/vtt"}
ROUTE = re.compile(r"/cast/([A-Za-z0-9_-]{43})/([A-Za-z0-9_.-]{1,64})")
POST_ROUTES = ("ladder", "report")
MAX_POST_BODY = 65536
ACK_ROUTE = re.compile(r"ack-([1-4])")
ACK_STEPS = 4
HANDSHAKE_TIMEOUT = 10.0  # seconds for the whole handshake
REQUEST_TIMEOUT = 30.0  # seconds for each read or write after it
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


# Test-only controlled data for the enlarged-text overflow capture (#849): after `Feed.long_subtitles = True` the master
# playlist lists these extra subtitle renditions between English and Spanish (Spanish stays last), each a copy of the
# committed English subtitle playlist under its own name. The committed fixture and its manifest are not touched.
EXTRA_SUBTITLES = (("French", "fra"), ("German", "deu"), ("Italian", "ita"), ("Portuguese", "por"), ("Japanese", "jpn"))


def long_master(files: dict[str, bytes]) -> tuple[bytes, dict[str, bytes]]:
    """(master playlist with EXTRA_SUBTITLES before the Spanish rendition, the extra subtitle playlists by name)."""
    extra, lines = {}, []
    for line in files["master.m3u8"].decode().splitlines():
        if line.startswith("#EXT-X-MEDIA:TYPE=SUBTITLES") and 'LANGUAGE="spa"' in line:
            for i, (name, lang) in enumerate(EXTRA_SUBTITLES):
                uri = f"sub_x{i}.m3u8"
                lines.append(f'#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="sub",NAME="{name}",LANGUAGE="{lang}",'
                             f'DEFAULT=NO,AUTOSELECT=NO,URI="{uri}"')
                extra[uri] = files["sub_eng.m3u8"]
        lines.append(line)
    return ("\n".join(lines) + "\n").encode(), extra


CERT_CONFIG = """[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = Conspect test feed
[ext]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth
subjectKeyIdentifier = hash
subjectAltName = IP:127.0.0.1
"""


def loopback_tls(tls_dir: pathlib.Path) -> tuple[ssl.SSLContext, str]:
    """(server context, base64 DER certificate) for 127.0.0.1, valid for one day.

    The key is on disk only while it is loaded, in a private (0700) directory that is removed on success and failure.
    """
    try:
        with tempfile.TemporaryDirectory(prefix="feed-tls-", dir=tls_dir) as private:
            config, key, cert = (pathlib.Path(private) / name for name in ("req.cnf", "key.pem", "cert.pem"))
            config.write_text(CERT_CONFIG)
            subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
                            "-nodes", "-sha256", "-days", "1", "-config", str(config), "-keyout", str(key),
                            "-out", str(cert)], stdin=subprocess.DEVNULL, capture_output=True, timeout=30, check=True)
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            context.load_cert_chain(cert, key)
            der = ssl.PEM_cert_to_DER_cert(cert.read_text())
    except (OSError, subprocess.SubprocessError) as exc:
        raise FixtureError(f"cannot make the feed certificate: {type(exc).__name__}") from None
    return context, base64.b64encode(der).decode("ascii")


class TlsServer(ThreadingHTTPServer):
    """Handshakes in each connection's own thread, so a silent or untrusting client never holds up another one."""

    def __init__(self, address, handler, context: ssl.SSLContext) -> None:
        self.context = context
        super().__init__(address, handler)

    def finish_request(self, request, client_address) -> None:
        try:
            request.settimeout(HANDSHAKE_TIMEOUT)
            with self.context.wrap_socket(request, server_side=True, do_handshake_on_connect=False) as tls:
                tls.do_handshake()  # the socket timeout bounds the whole handshake, not each read
                tls.settimeout(REQUEST_TIMEOUT)
                self.RequestHandlerClass(tls, client_address, self)
                tls.shutdown(socket.SHUT_WR)
        except OSError:
            pass  # refused trust, plain HTTP, timeout or disconnect: this connection only


class Feed:
    """A running feed. `counts` maps a request kind to a count; the token is never logged or recorded."""

    def __init__(self, files: dict[str, bytes] | None = None, *, tls_dir: pathlib.Path | None = None) -> None:
        self.files = files if files is not None else verified_fixture()
        self.token = secrets.token_urlsafe(32)  # 43 base64url characters, as the app's LOAD check requires
        self.counts: dict[str, int] = {}
        self.long_subtitles = False  # test-only: serve the longer subtitle list (see EXTRA_SUBTITLES)
        self._lock = threading.Lock()
        self._acknowledged = 0
        context, self.certificate_der_b64 = (None, None) if tls_dir is None else loopback_tls(tls_dir)
        self._tls = context is not None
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
                if feed._tls and (step := ACK_ROUTE.fullmatch(name)):
                    return self._answer(204 if feed.acknowledged(int(step.group(1))) else 404)  # polled: not counted
                served = feed.files
                if feed.long_subtitles and "master.m3u8" in feed.files:
                    master, extra = long_master(feed.files)
                    served = feed.files | extra | {"master.m3u8": master}
                if name not in served:
                    feed.count("not_found")
                    return self._answer(404)
                feed.count(pathlib.PurePosixPath(name).suffix.lstrip("."))
                self._answer(200, served[name], TYPES[pathlib.PurePosixPath(name).suffix])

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

        address = ("127.0.0.1", 0)
        self.server = ThreadingHTTPServer(address, Handler) if context is None else TlsServer(address, Handler, context)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def count(self, kind: str) -> None:
        if kind not in COUNTER_KEYS:
            raise ValueError("unlisted counter key")
        with self._lock:
            self.counts[kind] = self.counts.get(kind, 0) + 1

    def acknowledge(self, step: int) -> None:
        """Host only: release step 1, then 2, 3 and 4, each exactly once. TLS mode only."""
        if not self._tls:
            raise FixtureError("acknowledgements need the TLS feed")
        with self._lock:
            if step != self._acknowledged + 1 or step > ACK_STEPS:
                raise FixtureError(f"cannot acknowledge step {step} after step {self._acknowledged}")
            self._acknowledged = step

    def acknowledged(self, step: int) -> bool:
        with self._lock:
            return step <= self._acknowledged

    def start(self) -> "Feed":
        self.thread.start()
        return self

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()

    def digests(self) -> dict[str, str]:
        return {name: hashlib.sha256(data).hexdigest() for name, data in sorted(self.files.items())}
