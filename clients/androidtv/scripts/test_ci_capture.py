"""Tests for the pure checks and refusals of ci_capture.py (#838). No SDK or emulator is used.

Run: python3 -m unittest -q clients/androidtv/scripts/test_ci_capture.py
"""
from __future__ import annotations

import os
import pathlib
import struct
import sys
import tempfile
import unittest
import zlib
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import ci_capture as cc  # noqa: E402


def chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))


def png(width: int, rows: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack(">IIBBBBB", width, len(rows), 8, 6, 0, 0, 0)
    pixels = b"".join(bytes([kind]) + row for kind, row in rows)
    return cc.PNG_SIGNATURE + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(pixels)) + chunk(b"IEND", b"")


BLACK = bytes([0, 0, 0, 255])
WHITE = bytes([255, 255, 255, 255])


class PngStatsTests(unittest.TestCase):
    def test_counts_lit_pixels_and_ignores_alpha(self):
        self.assertEqual(cc.png_stats(png(2, [(0, BLACK + WHITE), (0, BLACK + BLACK)])), (2, 2, 1))

    def test_every_filter_reconstructs_the_row_above(self):
        white_row = WHITE + WHITE
        zero = bytes(4)
        # Encodings of a second all-white row under filters Sub, Up, Average and Paeth.
        encoded = {
            1: WHITE + zero,
            2: zero + zero,
            3: bytes([128, 128, 128, 128]) + zero,
            4: zero + zero,
        }
        for kind, row in encoded.items():
            with self.subTest(kind=kind):
                self.assertEqual(cc.png_stats(png(2, [(0, white_row), (kind, row)])), (2, 2, 4))

    def test_refuses_non_png_truncated_and_corrupt(self):
        good = png(1, [(0, WHITE)])
        for data in (b"not a png", good[:-12], good[:20], good[:-1] + b"\x00"):
            with self.subTest(data=data[:12]), self.assertRaises(cc.es.Fail):
                cc.png_stats(data)


class IdentityTests(unittest.TestCase):
    def test_resumed_component(self):
        dump = "  topResumedActivity=ActivityRecord{1a2 u0 studio.conspect.cast.tv/.MainActivity t12}\n"
        self.assertEqual(cc.resumed_component(dump), cc.es.ACTIVITY)
        self.assertEqual(cc.resumed_component("nothing resumed"), "")

    def test_idle_text_must_belong_to_the_app(self):
        node = '<node index="0" text="Cast from Conspect to this TV&#10;Version 0.1.0" package="{}" />'
        self.assertTrue(cc.shows_idle_screen(node.format(cc.es.APP_ID)))
        self.assertFalse(cc.shows_idle_screen(node.format("android")))
        self.assertFalse(cc.shows_idle_screen(f'<node text="Keeps stopping" package="{cc.es.APP_ID}" />'))


class RefusalTests(unittest.TestCase):
    def test_refuses_to_own_adb_outside_ci(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"GITHUB_ACTIONS": ""}), \
                mock.patch.object(cc.subprocess, "run") as spawned:
            self.assertEqual(cc.main([tmp]), 1)
            spawned.assert_not_called()


if __name__ == "__main__":
    unittest.main()
