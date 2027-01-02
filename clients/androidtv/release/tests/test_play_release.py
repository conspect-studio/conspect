"""Contract tests for release/play_release.py (ADR-0115 slice 0). Run: python3 -m unittest discover -s release/tests"""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import play_release as pr  # noqa: E402

FIXTURES = HERE / "fixtures"
PKG = "studio.conspect.cast.tv"
PUBLISHED = "RELEASE_LIFECYCLE_STATE_PUBLISHED"


class FakePlay:
    """In-memory Play: bundles are global to the app, track state changes only on commit."""

    def __init__(self, bundles=None, tracks=None, fail_commit_after_apply=False, upload_override=None):
        self.bundles = dict(bundles or {})  # code -> sha256
        self.tracks = {t: list(r) for t, r in (tracks or {"qa": [], "tv:qa": []}).items()}
        self.calls: list[str] = []
        self.edits: dict[str, dict] = {}
        self.fail_commit_after_apply = fail_commit_after_apply
        self.upload_override = upload_override
        self._n = 0

    def writes(self):
        return [c for c in self.calls if c.split(":")[0] in {"upload", "track_update", "commit"}]

    def releases_list(self, track):
        self.calls.append(f"releases_list:{track}")
        out = []
        for rel in self.tracks[track]:
            out.append(
                {
                    "track": track,
                    "releaseName": rel.get("name"),
                    "releaseLifecycleState": rel.get("lifecycle", PUBLISHED),
                    "activeArtifacts": [{"versionCode": int(c)} for c in rel["versionCodes"]],
                }
            )
        return out

    def edit_insert(self):
        self._n += 1
        e = f"edit{self._n}"
        self.edits[e] = {"uploads": {}, "tracks": {}}
        self.calls.append("edit_insert")
        return e

    def edit_delete(self, edit):
        self.calls.append("edit_delete")
        self.edits.pop(edit, None)

    def bundles_list(self, edit):
        self.calls.append("bundles_list")
        merged = {**self.bundles, **self.edits[edit]["uploads"]}
        return [{"versionCode": c, "sha256": s} for c, s in merged.items()]

    def bundles_upload(self, edit, data):
        self.calls.append("upload")
        code = int(data.split(b"code=")[1].split(b"\n")[0])
        resp = {"versionCode": code, "sha256": hashlib.sha256(data).hexdigest()}
        if self.upload_override:
            resp.update(self.upload_override)
        self.edits[edit]["uploads"][code] = resp["sha256"]
        return resp

    def tracks_list(self, edit):
        self.calls.append("tracks_list")
        return [
            {
                "track": t,
                "releases": [
                    {
                        "versionCodes": r["versionCodes"],
                        "status": r.get("status", "completed"),
                        "name": r.get("name"),
                        "releaseNotes": r.get("releaseNotes", []),
                    }
                    for r in rels
                ],
            }
            for t, rels in self.tracks.items()
        ]

    def track_update(self, edit, track, body):
        self.calls.append(f"track_update:{track}")
        self.edits[edit]["tracks"][track] = body
        return body

    def edit_validate(self, edit):
        self.calls.append("edit_validate")

    def edit_commit(self, edit):
        self.calls.append("commit")
        e = self.edits.pop(edit)
        self.bundles.update(e["uploads"])
        for track, body in e["tracks"].items():
            self.tracks[track] = [
                {"versionCodes": r["versionCodes"], "name": r["name"], "releaseNotes": r["releaseNotes"]} for r in body["releases"]
            ]
        if self.fail_commit_after_apply:
            raise TimeoutError("read timed out after commit")


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.ledger = pr.Ledger(self.dir / "ledger")
        self.manifest = pr.Manifest.load(FIXTURES / "manifest-v0.1.1.json")
        self.code = self.manifest.version_code
        self.aab = self.dir / "app.aab"
        self.aab.write_bytes(f"fake-aab\ncode={self.code}\n".encode())
        self.digest = hashlib.sha256(self.aab.read_bytes()).hexdigest()
        self.boot_code, _ = pr.version_for_tag("android/v0.1.0")
        self.ledger.put(
            {"package": PKG, "versionCode": self.boot_code, "sha256": "0" * 64, "tag": "android/v0.1.0", "state": "committed", "bootstrap": True, "verified": True,
             "tracks": ["qa", "tv:qa"], "tvSameCode": "accepted"}
        )

    def tearDown(self):
        self.tmp.cleanup()

    def boot_play(self, **kw):
        tracks = {"qa": [{"versionCodes": [str(self.boot_code)]}], "tv:qa": [{"versionCodes": [str(self.boot_code)]}]}
        return FakePlay(bundles={self.boot_code: "0" * 64}, tracks=tracks, **kw)


class VersionIdentity(unittest.TestCase):
    def test_formula_and_vectors(self):
        vectors = json.loads((FIXTURES / "version-vectors.json").read_text())
        for v in vectors["valid"]:
            self.assertEqual(pr.version_for_tag(v["tag"], vectors["base"]), (v["versionCode"], v["versionName"]), v["tag"])
        for tag in vectors["invalid"]:
            with self.assertRaises(pr.Refused, msg=tag):
                pr.version_for_tag(tag, vectors["base"])

    def test_checked_in_base_matches_vectors(self):
        self.assertEqual(pr.read_base(), json.loads((FIXTURES / "version-vectors.json").read_text())["base"])

    def test_ceiling(self):
        with self.assertRaises(pr.Refused):
            pr.version_for_tag("android/v2000.0.1", 100_000_000)

    def test_deterministic_and_monotonic(self):
        tags = ["android/v0.1.0", "android/v0.1.1", "android/v0.2.0", "android/v1.0.0", "android/v1.0.999", "android/v1.999.0", "android/v2.0.0"]
        codes = [pr.version_for_tag(t)[0] for t in tags]
        self.assertEqual(codes, sorted(codes))
        self.assertEqual(len(set(codes)), len(codes))
        self.assertEqual(codes, [pr.version_for_tag(t)[0] for t in tags])


class CheckTag(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self.tmp.name)
        g = lambda *a: subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@t", *a], check=True, capture_output=True)
        self.g = g
        g("init", "-q", "-b", "main")
        g("commit", "-q", "--allow-empty", "-m", "a")
        g("tag", "android/v0.1.0")
        g("commit", "-q", "--allow-empty", "-m", "b")
        g("update-ref", "refs/remotes/origin/main", "HEAD")

    def tearDown(self):
        self.tmp.cleanup()

    def test_next_tag_on_main_passes(self):
        self.g("tag", "android/v0.1.1")
        out = pr.check_tag("android/v0.1.1", self.repo)
        self.assertEqual(out["versionCode"], pr.version_for_tag("android/v0.1.1")[0])

    def test_tag_off_main_refused(self):
        self.g("checkout", "-q", "-b", "side")
        self.g("commit", "-q", "--allow-empty", "-m", "c")
        self.g("tag", "android/v0.1.1")
        with self.assertRaises(pr.Refused):
            pr.check_tag("android/v0.1.1", self.repo)

    def test_lower_code_after_higher_refused(self):
        self.g("tag", "android/v0.2.0", "HEAD~1")  # higher tag on an ancestor
        self.g("tag", "android/v0.1.5")
        with self.assertRaises(pr.Refused):
            pr.check_tag("android/v0.1.5", self.repo)


class ManifestContract(unittest.TestCase):
    def load(self, **changes):
        raw = json.loads((FIXTURES / "manifest-v0.1.1.json").read_text())
        raw.update(changes)
        with tempfile.TemporaryDirectory() as directory:
            p = Path(directory) / "m.json"
            p.write_text(json.dumps(raw))
            return pr.Manifest.load(p)

    def test_production_track_refused(self):
        for tracks in (["production"], ["qa", "tv:production"], ["beta"], ["tv:beta"]):
            with self.assertRaises(pr.Refused, msg=tracks):
                self.load(tracks=tracks)

    def test_form_factors_must_match_tracks(self):
        with self.assertRaises(pr.Refused):
            self.load(tracks=["qa"], formFactors=["default", "tv"])

    def test_unknown_key_refused(self):
        with self.assertRaises(pr.Refused):
            self.load(userFraction=0.05)

    def test_foreign_package_refused(self):
        with self.assertRaises(pr.Refused):
            self.load(package="com.example.other")
        with tempfile.TemporaryDirectory() as directory, self.assertRaises(pr.Refused):
            pr.Ledger(Path(directory)).get("../../etc", 1)

    def test_tag_mismatch_refused(self):
        with self.assertRaises(pr.Refused):
            pr.Manifest.load(FIXTURES / "manifest-v0.1.1.json", tag="android/v0.1.2")

    def test_checked_in_manifests_are_valid(self):
        for m in sorted((HERE.parent / "manifests").glob("*.json")):
            pr.Manifest.load(m)


class Publish(Base):
    def test_refuses_verified_but_uncommitted_bootstrap_before_play_calls(self):
        ledger = pr.Ledger(self.dir / "uncommitted")
        ledger.put({**self.ledger.get(PKG, self.boot_code), "state": "uploaded"})
        play = self.boot_play()
        with self.assertRaisesRegex(pr.Refused, "bootstrap.*committed"):
            pr.publish(self.manifest, self.aab, ledger, play)
        self.assertEqual(play.calls, [])

    def test_refuses_incomplete_bootstrap_evidence_before_play_calls(self):
        cases = ((None, None), (["qa"], "accepted"), (["qa", "tv:qa"], "shared-track"),
                 (["qa", "tv:qa"], None))
        for index, (tracks, acceptance) in enumerate(cases):
            with self.subTest(tracks=tracks, acceptance=acceptance):
                ledger = pr.Ledger(self.dir / f"incomplete-{index}")
                row = {**self.ledger.get(PKG, self.boot_code), "tracks": tracks}
                if acceptance is None:
                    del row["tvSameCode"]
                else:
                    row["tvSameCode"] = acceptance
                ledger.put(row)
                play = self.boot_play()
                with self.assertRaisesRegex(pr.Refused, "bootstrap.*both tracks"):
                    pr.publish(self.manifest, self.aab, ledger, play)
                self.assertEqual(play.calls, [])

    def test_requires_bootstrap_row(self):
        empty = pr.Ledger(self.dir / "empty")
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, empty, self.boot_play())

    def test_publish_then_identical_retry_is_zero_writes(self):
        play = self.boot_play()
        first = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(first.status, "published")
        self.assertEqual(first.writes, ["upload", "track:qa", "track:tv:qa", "commit"])
        self.assertEqual(self.ledger.get(PKG, self.code)["state"], "committed")
        play.calls.clear()
        second = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(second.status, "noop")
        self.assertEqual(play.writes(), [])
        # A disposable edit reads halted status (only visible in edits.tracks); it is deleted, never committed.
        self.assertEqual(play.calls.count("edit_insert"), play.calls.count("edit_delete"))
        self.assertEqual(play.calls.count("edit_insert"), 0)  # committed ledger + converged summary: edit-free

    def test_bundle_changed_before_upload_is_refused_without_ledger_intent(self):
        play = self.boot_play()
        original = play.bundles_list

        def list_and_change(edit):
            self.aab.write_bytes(self.aab.read_bytes() + b"changed")
            return original(edit)

        play.bundles_list = list_and_change
        with self.assertRaisesRegex(pr.Refused, "signed bundle changed"):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])
        self.assertIsNone(self.ledger.get(PKG, self.code))

    def test_upload_uses_verified_bytes_after_recording_ledger_intent(self):
        play = self.boot_play()
        put = self.ledger.put

        def put_and_change(row):
            put(row)
            if row["state"] == "uploading":
                self.aab.write_bytes(b"different bundle")

        self.ledger.put = put_and_change
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(out.status, "published")
        self.assertEqual(self.aab.read_bytes(), b"different bundle")
        self.assertEqual(play.bundles[self.code], self.digest)
        self.assertEqual(self.ledger.get(PKG, self.code)["sha256"], self.digest)

    def test_adopts_existing_bundle_without_reupload(self):
        play = self.boot_play()
        play.bundles[self.code] = self.digest  # uploaded, e.g. by an earlier interrupted run
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotIn("upload", out.writes)
        self.assertIn("commit", out.writes)

    def test_same_code_wrong_digest_fails_closed(self):
        play = self.boot_play()
        play.bundles[self.code] = "f" * 64
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])
        self.assertNotIn(self.code, {k for k in play.bundles if play.bundles[k] == self.digest})

    def test_ledger_digest_mismatch_fails_before_any_call(self):
        self.ledger.put({"package": PKG, "versionCode": self.code, "sha256": "e" * 64, "tag": self.manifest.tag, "state": "uploaded"})
        play = self.boot_play()
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.calls, [])

    def test_upload_returning_wrong_digest_is_refused_and_edit_discarded(self):
        play = self.boot_play(upload_override={"sha256": "a" * 64})
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotIn("commit", play.calls)
        self.assertIn("edit_delete", play.calls)

    def test_timeout_after_commit_is_confirmed_by_readback(self):
        play = self.boot_play(fail_commit_after_apply=True)
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertIn("commit(confirmed-by-readback)", out.writes)
        self.assertEqual(self.ledger.get(PKG, self.code)["state"], "committed")
        play.fail_commit_after_apply = False
        play.calls.clear()
        again = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual((again.status, play.writes()), ("noop", []))

    def test_final_ledger_refusal_recovers_without_a_second_play_commit(self):
        play = self.boot_play()
        put = self.ledger.put

        def refuse_commit(row):
            if row["state"] == "committed":
                raise pr.Refused("ledger push refused")
            put(row)

        self.ledger.put = refuse_commit
        with self.assertRaisesRegex(pr.Refused, "ledger push refused"):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.calls.count("commit"), 1)
        self.assertEqual(self.ledger.get(PKG, self.code)["state"], "uploaded")

        self.ledger.put = put
        play.calls.clear()
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual((out.status, play.writes()), ("noop", []))
        self.assertTrue(out.evidence["ledgerRecovered"])
        self.assertEqual(self.ledger.get(PKG, self.code)["sha256"], self.digest)
        self.assertEqual(self.ledger.get(PKG, self.code)["state"], "committed")

    def test_live_but_ledger_lost_recovers_without_writes(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        (self.ledger.root / PKG / f"{self.code}.json").unlink()
        play.calls.clear()
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(out.status, "noop")
        self.assertTrue(out.evidence.get("ledgerRecovered"))
        self.assertEqual(play.writes(), [])

    def test_pending_review_is_read_only(self):
        for state in sorted(pr.PENDING_STATES):
            play = self.boot_play()
            play.tracks["tv:qa"] = [{"versionCodes": [str(self.boot_code)], "lifecycle": state}]
            with self.assertRaises(pr.Pending, msg=state):
                pr.publish(self.manifest, self.aab, self.ledger, play)
            self.assertNotIn("edit_insert", play.calls, state)

    def test_halted_track_is_pending_without_commit(self):
        play = self.boot_play()
        orig = play.tracks_list
        play.tracks_list = lambda e: [
            {**t, "releases": [{**r, "status": "halted"} for r in t["releases"]]} if t["track"] == "qa" else t for t in orig(e)
        ]
        with self.assertRaises(pr.Pending):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])
        self.assertIn("edit_delete", play.calls)

    def test_never_demotes_higher_code(self):
        play = self.boot_play()
        play.tracks["qa"] = [{"versionCodes": [str(self.code + 1)]}]
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])

    def test_code_not_above_uploaded_refused(self):
        play = self.boot_play()
        play.bundles[self.code + 5] = "1" * 64
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])

    def test_missing_tv_track_refused(self):
        play = self.boot_play()
        del play.tracks["tv:qa"]
        play.releases_list = (lambda orig: lambda t: [] if t == "tv:qa" else orig(t))(play.releases_list)
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotIn("commit", play.calls)

    def test_dry_run_writes_nothing(self):
        play = self.boot_play()
        out = pr.publish(self.manifest, self.aab, self.ledger, play, dry_run=True)
        self.assertEqual(out.status, "dry-run")
        self.assertEqual(play.writes(), [])
        self.assertIsNone(self.ledger.get(PKG, self.code))

    def resigned(self):
        other = self.dir / "resigned.aab"
        other.write_bytes(self.aab.read_bytes() + b"new-timestamped-signature\n")
        return other

    def test_live_recovery_rejects_malformed_unsigned_identity_before_play_reads(self):
        play = self.boot_play()
        unsigned = "1" * 64
        pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256=unsigned)
        row = self.ledger.get(PKG, self.code)
        row["state"] = "uploaded"
        self.ledger.put(row)
        play.calls.clear()
        for invalid in ("", "a" * 63, "a" * 65, "g" * 64, "A" * 64, unsigned + "\n"):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(pr.Refused, "unsigned.*64"):
                pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256=invalid)
            self.assertEqual(play.calls, [])
            self.assertEqual(self.ledger.get(PKG, self.code), row)
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertTrue(out.evidence["ledgerRecovered"])
        self.assertEqual(self.ledger.get(PKG, self.code)["unsignedSha256"], unsigned)
        self.assertEqual(play.writes(), [])

    def test_manual_retry_preserves_unsigned_identity_at_every_checkpoint(self):
        unsigned = "1" * 64
        play = self.boot_play()
        self.ledger.put({"package": PKG, "versionCode": self.code, "sha256": self.digest,
                         "unsignedSha256": unsigned, "tag": self.manifest.tag, "state": "uploading"})
        writes = []
        self.ledger.sync = lambda row: writes.append((row["state"], row["unsignedSha256"]))
        pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(writes, [(state, unsigned) for state in ("uploading", "uploaded", "committed")])
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256=unsigned)
        self.assertEqual(out.status, "noop")

    def test_resigned_retry_cannot_replace_an_upload_not_yet_visible(self):
        play = self.boot_play()
        unsigned = "1" * 64
        row = {"package": PKG, "versionCode": self.code, "sha256": self.digest,
               "unsignedSha256": unsigned, "tag": self.manifest.tag, "state": "uploading"}
        self.ledger.put(row)
        with self.assertRaisesRegex(pr.Refused, "reconcile before retrying"):
            pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256=unsigned)
        self.assertEqual(play.writes(), [])
        self.assertEqual(self.ledger.get(PKG, self.code), row)

        play.bundles[self.code] = self.digest
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256=unsigned)
        self.assertEqual(out.status, "published")
        self.assertNotIn("upload", out.writes)
        self.assertEqual(self.ledger.get(PKG, self.code)["sha256"], self.digest)

    def test_ledger_digest_overrides_resigned_artifact_during_adoption(self):
        resigned = self.resigned()
        unsigned = "1" * 64
        row = {"package": PKG, "versionCode": self.code, "sha256": self.digest,
               "unsignedSha256": unsigned, "tag": self.manifest.tag, "state": "uploading"}
        for live in (False, True):
            with self.subTest(live=live):
                play = self.boot_play()
                play.bundles[self.code] = hashlib.sha256(resigned.read_bytes()).hexdigest()
                if live:
                    for track in self.manifest.tracks:
                        play.tracks[track] = [{"versionCodes": [str(self.code)], "name": self.manifest.release_name,
                                               "releaseNotes": [{"language": k, "text": v}
                                                                for k, v in self.manifest.release_notes.items()]}]
                self.ledger.put(row)
                play.calls.clear()
                with self.assertRaisesRegex(pr.Refused, "digest|already holds"):
                    pr.publish(self.manifest, resigned, self.ledger, play, unsigned_sha256=unsigned)
                self.assertEqual(play.writes(), [])
                self.assertEqual(self.ledger.get(PKG, self.code), row)

    def test_original_signed_bundle_can_resume_after_upload_never_reached_play(self):
        play = self.boot_play()
        upload = play.bundles_upload

        def fail_before_upload(edit, data):
            raise TimeoutError("request never reached Play")

        play.bundles_upload = fail_before_upload
        with self.assertRaises(TimeoutError):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        row = self.ledger.get(PKG, self.code)
        self.assertEqual((row["state"], row["sha256"]), ("uploading", self.digest))
        self.assertNotIn(self.code, play.bundles)

        play.bundles_upload = upload
        out = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(out.status, "published")
        self.assertEqual(out.writes.count("upload"), 1)
        self.assertEqual(play.bundles[self.code], self.digest)

    def test_rebuild_with_new_signature_same_unsigned_is_zero_writes(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256="1" * 64)
        play.calls.clear()
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256="1" * 64)
        self.assertEqual((out.status, play.writes()), ("noop", []))

    def test_rebuild_with_new_signature_adopts_uploaded_bundle(self):
        # Run 1 uploaded and wrote the ledger row, then the commit never happened (job killed).
        play = self.boot_play()
        play.bundles[self.code] = self.digest
        self.ledger.put({"package": PKG, "versionCode": self.code, "sha256": self.digest, "unsignedSha256": "1" * 64, "tag": self.manifest.tag, "state": "uploaded"})
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256="1" * 64)
        self.assertNotIn("upload", out.writes)
        self.assertEqual(self.ledger.get(PKG, self.code)["sha256"], self.digest)

    def test_different_unsigned_build_for_same_code_refused(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256="1" * 64)
        play.calls.clear()
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256="2" * 64)
        self.assertEqual(play.calls, [])

    def test_resigned_without_unsigned_identity_refused(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.resigned(), self.ledger, play)

    def test_lower_code_than_ledger_refused_before_any_call(self):
        self.ledger.put({"package": PKG, "versionCode": self.code + 1, "sha256": "3" * 64, "tag": "android/v0.1.2", "state": "committed"})
        play = self.boot_play()
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.calls, [])

    def test_base_change_after_bootstrap_refused(self):
        boot = self.ledger.get(PKG, self.boot_code)
        boot["versionCode"] = self.boot_code + 7
        (self.ledger.root / PKG / f"{self.boot_code}.json").unlink()
        self.ledger.put(boot)
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, self.boot_play())

    def test_bootstrap_only_manifest_never_publishes(self):
        m = pr.Manifest.load(HERE.parent / "manifests" / "android-v0.1.0.json")
        self.assertTrue(m.bootstrap_only)
        play = self.boot_play()
        with self.assertRaises(pr.Refused):
            pr.publish(m, self.aab, self.ledger, play)
        self.assertEqual(play.calls, [])

    def test_corrected_bootstrap_cannot_publish_automatically(self):
        m = pr.Manifest.load(HERE.parent / "manifests" / "android-v0.1.1.json", tag="android/v0.1.1")
        self.assertTrue(m.bootstrap_only)
        play = self.boot_play()
        with self.assertRaises(pr.Refused):
            pr.publish(m, self.aab, self.ledger, play)
        self.assertEqual(play.calls, [])

    def test_noop_with_different_release_name_refused(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        renamed = pr.Manifest(**{**self.manifest.__dict__, "release_name": "other"})
        play.calls.clear()
        with self.assertRaises(pr.Refused):
            pr.publish(renamed, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])

    def test_timeout_where_commit_did_not_apply_is_refused(self):
        play = self.boot_play()
        orig = play.edit_commit

        def lost(edit):
            play.calls.append("commit")
            play.edits.pop(edit)
            raise TimeoutError("lost")

        play.edit_commit = lost
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotEqual(self.ledger.get(PKG, self.code)["state"], "committed")
        play.edit_commit = orig

    def test_intent_is_durable_before_upload(self):
        seen = []
        ledger = pr.Ledger(self.ledger.root, sync=lambda row: seen.append(row["state"]))
        play = self.boot_play()
        orig = play.bundles_upload
        play.bundles_upload = lambda e, a: (self.assertIn("uploading", seen), orig(e, a))[1]
        pr.publish(self.manifest, self.aab, ledger, play)
        self.assertEqual(seen, ["uploading", "uploaded", "committed"])

    def test_sync_failure_stops_before_upload(self):
        def boom(row):
            raise OSError("push rejected")

        play = self.boot_play()
        with self.assertRaises(OSError):
            pr.publish(self.manifest, self.aab, pr.Ledger(self.ledger.root, sync=boom), play)
        self.assertEqual(play.writes(), [])
        self.assertIn("edit_delete", play.calls)

    def test_runner_died_after_upload_retry_with_new_signature_adopts(self):
        play = self.boot_play()
        orig = play.bundles_upload

        def die(e, a):
            orig(e, a)
            play.bundles.update(play.edits[e]["uploads"])  # Play kept the bundle
            raise KeyboardInterrupt("runner lost")

        play.bundles_upload = die
        with self.assertRaises(KeyboardInterrupt):
            pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256="1" * 64)
        play.bundles_upload = orig
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256="1" * 64)
        self.assertEqual(out.status, "published")
        self.assertNotIn("upload", out.writes)

    def test_rerun_without_artifact_reverifies_only(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256="1" * 64)
        play.calls.clear()
        out = pr.publish(self.manifest, None, self.ledger, play, unsigned_sha256="1" * 64)
        self.assertEqual((out.status, play.writes()), ("noop", []))
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, None, self.ledger, play, unsigned_sha256="2" * 64)

    def test_halted_but_published_is_pending_on_noop_path(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        orig = play.tracks_list
        play.tracks_list = lambda e: [{**t, "releases": [{**r, "status": "halted"} for r in t["releases"]]} for t in orig(e)]
        play.calls.clear()
        with self.assertRaises(pr.Pending):
            pr.publish(self.manifest, self.aab, self.ledger, play, verify=True)
        self.assertEqual(play.writes(), [])

    def test_higher_code_appearing_inside_edit_is_refused(self):
        play = self.boot_play()
        play.bundles[self.code] = self.digest
        orig = play.tracks_list
        play.tracks_list = lambda e: [{**t, "releases": [{"versionCodes": [str(self.code + 9)], "status": "completed"}]} for t in orig(e)]
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(play.writes(), [])

    def test_multi_release_track_is_not_converged(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        play.tracks["qa"].append({"versionCodes": [str(self.boot_code)], "name": "old"})
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)

    def test_committed_but_play_digest_drifted_fails_closed(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        play.bundles[self.code] = "9" * 64
        play.calls.clear()
        summary = pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertEqual(summary.evidence["digestSource"], "committed-ledger")
        self.assertEqual(summary.evidence["playSha256"], self.digest)
        self.assertNotIn("edit_insert", play.calls)
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play, verify=True)

    def test_evidence_reports_play_digest_when_adopting(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play, unsigned_sha256="1" * 64)
        out = pr.publish(self.manifest, self.resigned(), self.ledger, play, unsigned_sha256="1" * 64)
        self.assertEqual(out.evidence["playSha256"], self.digest)
        self.assertNotEqual(out.evidence["localSha256"], self.digest)

    def test_dry_run_without_artifact_writes_nothing(self):
        play = self.boot_play()
        out = pr.publish(self.manifest, None, self.ledger, play, dry_run=True)
        self.assertEqual((out.status, play.writes()), ("dry-run", []))

    def test_dry_run_on_converged_opens_no_edit(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        play.calls.clear()
        out = pr.publish(self.manifest, None, self.ledger, play, dry_run=True)
        self.assertIn(out.status, ("noop", "dry-run"))
        self.assertNotIn("edit_insert", play.calls)

    def test_notes_drift_on_noop_is_refused(self):
        play = self.boot_play()
        pr.publish(self.manifest, self.aab, self.ledger, play)
        play.tracks["qa"][0]["releaseNotes"] = [{"language": "en-AU", "text": "someone else"}]
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play, verify=True)

    def test_timeout_after_conflicting_commit_with_other_bytes_not_promoted(self):
        play = self.boot_play()
        orig = play.edit_commit

        def conflicting(edit):
            orig(edit)
            play.bundles[self.code] = "8" * 64  # another client committed different bytes for this code
            raise TimeoutError("ambiguous")

        play.edit_commit = conflicting
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotEqual(self.ledger.get(PKG, self.code)["state"], "committed")

    def test_timeout_with_halted_result_not_promoted(self):
        play = self.boot_play(fail_commit_after_apply=True)
        orig = play.tracks_list
        state = {"n": 0}

        def tl(e):
            state["n"] += 1
            rows = orig(e)
            if state["n"] > 1:  # the readback snapshot after the commit
                rows = [{**t, "releases": [{**r, "status": "halted"} for r in t["releases"]]} for t in rows]
            return rows

        play.tracks_list = tl
        with self.assertRaises(pr.Refused):  # writes were sent, so this is a failure, not a clean pending
            pr.publish(self.manifest, self.aab, self.ledger, play)
        self.assertNotEqual(self.ledger.get(PKG, self.code)["state"], "committed")

    def test_inventory_never_commits(self):
        play = self.boot_play()
        out = pr.inventory(play, PKG, ["qa", "tv:qa"])
        self.assertEqual(out["bundles"], [{"versionCode": self.boot_code, "sha256": "0" * 64}])
        self.assertEqual(play.writes(), [])
        self.assertIn("edit_delete", play.calls)


class Cli(unittest.TestCase):
    def test_version_cli(self):
        out = subprocess.run([sys.executable, str(HERE.parent / "play_release.py"), "version", "--tag", "android/v1.2.3"], capture_output=True, text=True, check=True)
        self.assertEqual(json.loads(out.stdout), {"versionCode": pr.read_base() + 1_002_003, "versionName": "1.2.3"})

    def test_bad_tag_exit_1(self):
        out = subprocess.run([sys.executable, str(HERE.parent / "play_release.py"), "version", "--tag", "v1.2.3"], capture_output=True, text=True)
        self.assertEqual(out.returncode, 1)


if __name__ == "__main__":
    unittest.main()
