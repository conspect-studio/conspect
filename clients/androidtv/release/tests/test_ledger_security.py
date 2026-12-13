"""Issue #685: the ledger, evidence and ledger-sync security boundary. Races are forced at the exact step."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import test_play_release as base  # puts release/ on sys.path
import ledger_fs
import play_release as pr

PKG = base.PKG
BRANCH = "android-release-ledger"
HELPER = str(pr.LEDGER_HELPER)


def row(code: int, state: str = "uploading", **extra) -> dict:
    return {"package": PKG, "versionCode": code, "state": state, "sha256": "a" * 64, **extra}


class Tmp(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(os.path.realpath(tmp.name))
        self.outside = self.dir / "outside"
        self.outside.mkdir()

    def before(self, name: str, action):
        """Run `action` once, just before the first call of `ledger_fs.<name>`."""
        real = getattr(ledger_fs, name)
        done = []

        def wrapper(*args, **kwargs):
            if not done:
                done.append(True)
                action()
            return real(*args, **kwargs)

        patch = mock.patch.object(ledger_fs, name, wrapper)
        patch.start()
        self.addCleanup(patch.stop)


class LedgerPaths(Tmp):
    def setUp(self):
        super().setUp()
        self.root = self.dir / "ledger"
        self.path = self.root / PKG / "7.json"

    def refused(self, fn):
        with self.assertRaises(pr.Refused):
            fn()

    def assert_all_refused(self, ledger):
        self.refused(lambda: ledger.get(PKG, 7))
        self.refused(lambda: ledger.rows(PKG))
        self.refused(lambda: ledger.put(row(7)))
        self.assertEqual(list(self.outside.iterdir()), [])

    def test_symlinked_root(self):
        self.root.symlink_to(self.outside)
        self.assert_all_refused(pr.Ledger(self.root))

    def test_symlinked_root_ancestor(self):
        (self.dir / "link").symlink_to(self.outside)
        self.assert_all_refused(pr.Ledger(self.dir / "link" / "ledger"))

    def test_dotdot_root(self):
        self.refused(lambda: pr.Ledger(self.dir / "x" / ".." / "ledger"))

    def test_symlinked_package_directory(self):
        self.root.mkdir()
        (self.root / PKG).symlink_to(self.outside)
        self.assert_all_refused(pr.Ledger(self.root))

    def test_symlinked_row(self):
        self.path.parent.mkdir(parents=True)
        victim = self.dir / "victim"
        victim.write_text("{}")
        self.path.symlink_to(victim)
        self.assert_all_refused(pr.Ledger(self.root))
        self.assertEqual(victim.read_text(), "{}")

    def test_fifo_row_is_refused_without_blocking(self):
        self.path.parent.mkdir(parents=True)
        os.mkfifo(self.path)
        self.assert_all_refused(pr.Ledger(self.root))

    def test_consecutive_states(self):
        ledger = pr.Ledger(self.root)
        for state in ("uploading", "uploaded", "committed"):
            ledger.put(row(7, state))
            self.assertEqual(ledger.get(PKG, 7)["state"], state)
            self.assertEqual(os.listdir(self.path.parent), ["7.json"])

    def test_row_changed_since_read_is_not_overwritten(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        ledger.get(PKG, 7)
        self.path.write_text("foreign")
        self.refused(lambda: ledger.put(row(7, "uploaded")))
        self.assertEqual(self.path.read_text(), "foreign")

    def test_row_created_after_absent_read_is_not_overwritten(self):
        ledger = pr.Ledger(self.root)
        self.assertIsNone(ledger.get(PKG, 7))
        self.path.parent.mkdir(parents=True)
        self.path.write_text("foreign")
        self.refused(lambda: ledger.put(row(7)))
        self.assertEqual(self.path.read_text(), "foreign")

    def test_row_created_at_the_link_step(self):
        ledger = pr.Ledger(self.root)
        self.before("_write_all", lambda: self.path.write_text("foreign"))
        self.refused(lambda: ledger.put(row(7)))
        self.assertEqual(self.path.read_text(), "foreign")
        self.assertEqual(os.listdir(self.path.parent), ["7.json"])

    def test_row_swapped_at_the_replace_step_is_restored(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))

        def swap():
            other = self.dir / "other"
            other.write_text("foreign")
            other.replace(self.path)

        self.before("_rename_exchange", swap)
        self.refused(lambda: ledger.put(row(7, "uploaded")))
        self.assertEqual(self.path.read_text(), "foreign")
        self.assertEqual(os.listdir(self.path.parent), ["7.json"])

    def test_row_rewritten_in_place_at_the_replace_step_is_restored(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        self.before("_rename_exchange", lambda: self.path.write_text("foreign"))
        self.refused(lambda: ledger.put(row(7, "uploaded")))
        self.assertEqual(self.path.read_text(), "foreign")

    def test_package_directory_swapped_during_write(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))

        def swap():
            (self.root / PKG).rename(self.dir / "moved")
            (self.root / PKG).symlink_to(self.outside)

        self.before("install", swap)
        self.refused(lambda: ledger.put(row(7, "uploaded")))
        self.assertEqual(list(self.outside.iterdir()), [])

    def test_root_swapped_after_it_was_opened(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        self.root.rename(self.dir / "moved")
        self.root.mkdir()
        self.refused(lambda: ledger.get(PKG, 7))
        self.refused(lambda: ledger.put(row(8)))
        self.assertEqual(list(self.root.iterdir()), [])

    def test_sync_failures_leave_no_temporary_files(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        with mock.patch.object(os, "fsync", side_effect=OSError("disk")):
            for code, state in ((7, "uploaded"), (8, "uploading")):
                with self.assertRaises(OSError):
                    ledger.put(row(code, state))
        self.assertEqual(os.listdir(self.path.parent), ["7.json"])
        self.assertEqual(json.loads(self.path.read_text())["state"], "uploading")


class EvidencePaths(Tmp):
    def setUp(self):
        super().setUp()
        self.checkout = self.dir / "checkout"
        (self.checkout / "ledger").mkdir(parents=True)
        self.parent = self.dir / "evidence"
        self.parent.mkdir()
        self.path = self.parent / "e.json"

    def reserve(self, path=None):
        ev = ledger_fs.Evidence(path or self.path, str(self.checkout))
        self.addCleanup(ev.close)
        return ev

    def test_written_evidence_survives_close(self):
        ev = self.reserve()
        self.assertEqual(self.path.read_bytes(), b"")
        ev.write(b"ok\n")
        ev.close()
        self.assertEqual(self.path.read_bytes(), b"ok\n")

    def test_unwritten_reservation_is_removed(self):
        self.reserve().close()
        self.assertFalse(self.path.exists())

    def test_collisions(self):
        target = self.dir / "target"
        target.write_text("keep")
        for make in (lambda: self.path.write_text("keep"), lambda: self.path.symlink_to(target), lambda: os.mkfifo(self.path), self.path.mkdir):
            make()
            with self.assertRaises(pr.Refused):
                self.reserve()
            self.assertTrue(os.path.lexists(self.path))
            self.path.rmdir() if self.path.is_dir() and not self.path.is_symlink() else self.path.unlink()
        self.assertEqual(target.read_text(), "keep")

    def test_missing_or_symlinked_parent(self):
        link = self.dir / "link"
        link.symlink_to(self.parent)
        (self.parent / "sub").mkdir()
        for path in (self.dir / "absent" / "e", link / "e", link / "sub" / "e"):
            with self.assertRaises(pr.Refused, msg=path):
                self.reserve(path)
        self.assertEqual(os.listdir(self.parent), ["sub"])

    def test_inside_the_ledger_checkout(self):
        for path in (self.checkout / "e", self.checkout / "ledger" / "e"):
            with self.assertRaises(pr.Refused, msg=path):
                self.reserve(path)
        self.assertEqual(os.listdir(self.checkout), ["ledger"])

    def swap_parent(self, into: Path):
        self.parent.rename(self.dir / "old")
        self.parent.symlink_to(into)

    def test_parent_swapped_before_acquisition(self):
        self.before("open_child_dir", lambda: self.swap_parent(self.checkout))
        with self.assertRaises(pr.Refused):
            self.reserve()
        self.assertEqual(os.listdir(self.checkout), ["ledger"])

    def test_parent_swapped_after_acquisition(self):
        ev = self.reserve()
        self.swap_parent(self.outside)
        with self.assertRaises(pr.Refused):
            ev.write(b"x")
        ev.close()
        self.assertEqual(list(self.outside.iterdir()), [])
        self.assertEqual(os.listdir(self.dir / "old"), [])

    def test_parent_moved_into_the_checkout_after_acquisition(self):
        ev = self.reserve()
        self.parent.rename(self.checkout / "moved")
        with self.assertRaises(pr.Refused):
            ev.write(b"x")
        ev.close()
        self.assertEqual(os.listdir(self.checkout / "moved"), [])

    def test_replaced_evidence_file_is_neither_written_nor_removed(self):
        ev = self.reserve()
        self.path.unlink()
        self.path.write_text("foreign")
        with self.assertRaises(pr.Refused):
            ev.write(b"x")
        ev.close()
        self.assertEqual(self.path.read_text(), "foreign")

    def test_sync_failure_removes_the_reservation(self):
        ev = self.reserve()
        with mock.patch.object(os, "fsync", side_effect=OSError("disk")), self.assertRaises(pr.Refused):
            ev.write(b"x")
        ev.close()
        self.assertFalse(self.path.exists())


REAL_GIT = subprocess.run(["sh", "-c", "command -v git"], capture_output=True, text=True, check=True).stdout.strip()


class Repo(Tmp):
    """A bare remote holding the ledger branch with a bootstrap row, and one checkout of it."""

    def setUp(self):
        super().setUp()
        self.boot_code, _ = pr.version_for_tag("android/v0.1.0")
        self.remote = self.dir / "remote.git"
        self.git(self.dir, "init", "-q", "--bare", "-b", BRANCH, str(self.remote))
        seed = self.clone("seed")
        self.git(seed, "checkout", "-q", "-B", BRANCH)
        boot = row(self.boot_code, "committed", tag="android/v0.1.0", bootstrap=True, verified=True)
        self.commit(seed, {f"ledger/{PKG}/{self.boot_code}.json": pr.Ledger.encode(boot).decode()})
        self.co = self.clone("co")

    def git(self, cwd, *args):
        cmd = [REAL_GIT, "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", *args]
        return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()

    def clone(self, name):
        self.git(self.dir, "clone", "-q", str(self.remote), name)
        return self.dir / name

    def commit(self, repo, files, push=True):
        for name, text in files.items():
            (repo / name).parent.mkdir(parents=True, exist_ok=True)
            (repo / name).write_text(text)
        self.git(repo, "add", "-A")
        self.git(repo, "commit", "-q", "-m", "x")
        if push:
            self.git(repo, "push", "-q", "origin", f"HEAD:{BRANCH}")

    def remote_head(self):
        return self.git(self.remote, "rev-parse", BRANCH)

    def helper(self, *args, cwd=None):
        return subprocess.run([HELPER, *args], cwd=cwd or self.co, capture_output=True, text=True)

    def write_row(self, state="uploading", code=7):
        data = pr.Ledger.encode(row(code, state))
        (self.co / "ledger" / PKG / f"{code}.json").write_bytes(data)
        return "sync", f"{PKG}/{code} {state}", hashlib.sha256(data).hexdigest()

    def fake_git(self, body):
        """Put a `git` first on PATH that runs `body` (shell; $sub is the subcommand) before the real one."""
        bin_dir = self.dir / "bin"
        bin_dir.mkdir(exist_ok=True)
        shim = bin_dir / "git"
        shim.write_text(
            f'#!/usr/bin/env bash\nsub=""\nskip=0\nfor a in "$@"; do\n  if [[ $skip == 1 ]]; then skip=0; continue; fi\n'
            f'  [[ $a == -c ]] && {{ skip=1; continue; }}\n  sub="$a"; break\ndone\nreal={REAL_GIT}\n{body}\nexec "$real" "$@"\n'
        )
        shim.chmod(0o755)
        patch = mock.patch.dict(os.environ, {"PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}"})
        patch.start()
        self.addCleanup(patch.stop)


class LedgerSyncHelper(Repo):
    def test_check_discards_local_state_and_adopts_the_remote(self):
        other = self.clone("other")
        self.commit(other, {"ledger/new": "n"})
        self.commit(self.co, {"ledger/unpushed": "u"}, push=False)
        (self.co / "junk").write_text("j")
        (self.co / ".git/info/exclude").write_text("ignored\n")
        (self.co / "ignored").write_text("i")
        done = self.helper("check")
        self.assertEqual((done.returncode, done.stdout.strip()), (0, self.remote_head()), done.stderr)
        self.assertEqual(sorted(os.listdir(self.co)), [".git", "ledger"])
        self.assertFalse((self.co / "ledger/unpushed").exists())

    def test_refuses_without_touching_the_wrong_checkout(self):
        (self.co / "junk").write_text("j")
        self.assertNotEqual(self.helper("check", cwd=self.co / "ledger").returncode, 0)
        self.git(self.co, "checkout", "-q", "-b", "main")
        self.assertNotEqual(self.helper("check").returncode, 0)
        self.assertTrue((self.co / "junk").exists())

    def test_inherited_git_dir_is_ignored(self):
        with mock.patch.dict(os.environ, {"GIT_DIR": str(self.outside), "GIT_WORK_TREE": str(self.outside)}):
            self.assertEqual(self.helper("check").returncode, 0)

    def test_hidden_index_flag_and_symlink_in_branch_are_refused(self):
        self.git(self.co, "update-index", "--skip-worktree", f"ledger/{PKG}/{self.boot_code}.json")
        self.assertNotEqual(self.helper("check").returncode, 0)
        other = self.clone("other")
        (other / "ledger/link").symlink_to("/etc")
        self.commit(other, {})
        self.assertNotEqual(self.helper("check", cwd=self.clone("co2")).returncode, 0)

    def test_fetch_reset_clean_status_failures_fail_closed(self):
        for failing in ("fetch", "reset", "clean", "status"):
            with self.subTest(failing):
                self.fake_git(f'[[ $sub == {failing} ]] && exit 9')
                done = self.helper("check")
                self.assertNotEqual(done.returncode, 0)
                self.assertEqual(done.stdout, "")

    def test_consecutive_rows_are_pushed(self):
        for state in ("uploading", "uploaded", "committed"):
            done = self.helper(*self.write_row(state))
            self.assertEqual((done.returncode, done.stdout.strip()), (0, self.remote_head()), done.stderr)
        self.assertEqual(self.git(self.remote, "rev-list", "--count", BRANCH), "4")

    def test_mixed_changes_are_never_committed(self):
        before = self.remote_head()
        for name in ("extra", "ledger/extra", f"ledger/{PKG}/{self.boot_code}.json"):
            with self.subTest(name):
                self.assertEqual(self.helper("check").returncode, 0)
                args = self.write_row()
                (self.co / name).write_text("mixed")
                self.assertNotEqual(self.helper(*args).returncode, 0)
                self.assertEqual(self.remote_head(), before)

    def test_bytes_other_than_expected_are_not_pushed(self):
        before = self.remote_head()
        args = self.write_row()
        (self.co / "ledger" / PKG / "7.json").write_text("swapped")
        self.assertNotEqual(self.helper(*args).returncode, 0)
        self.assertEqual(self.remote_head(), before)

    def test_moved_remote_is_refused(self):
        args = self.write_row()
        self.commit(self.clone("other"), {"ledger/new": "n"})
        before = self.remote_head()
        self.assertNotEqual(self.helper(*args).returncode, 0)
        self.assertEqual(self.remote_head(), before)

    def test_push_accepted_with_lost_acknowledgement_succeeds(self):
        args = self.write_row()
        self.fake_git('[[ $sub == push ]] && { "$real" "$@"; exit 9; }')
        done = self.helper(*args)
        self.assertEqual((done.returncode, done.stdout.strip()), (0, self.remote_head()), done.stderr)
        self.assertEqual(self.git(self.remote, "rev-list", "--count", BRANCH), "2")

    def test_rejected_push_resets_and_never_restores_the_row(self):
        before = self.remote_head()
        args = self.write_row()
        self.fake_git("[[ $sub == push ]] && exit 9")
        self.assertNotEqual(self.helper(*args).returncode, 0)
        self.assertEqual((self.remote_head(), self.git(self.co, "rev-parse", "HEAD")), (before, before))
        self.assertFalse((self.co / "ledger" / PKG / "7.json").exists())

    def test_indeterminate_push_fails_closed(self):
        args = self.write_row()
        flag = self.dir / "pushed"
        self.fake_git(f'[[ $sub == push ]] && {{ "$real" "$@"; touch {flag}; exit 0; }}\n[[ $sub == fetch && -e {flag} ]] && exit 9')
        done = self.helper(*args)
        self.assertNotEqual(done.returncode, 0)
        self.assertEqual(done.stdout, "")
        self.assertIn("push result unknown", done.stderr)


class CliContract(Repo):
    def main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = pr.main(list(args))
        return rc, out.getvalue(), err.getvalue()

    def publish_args(self, *extra, helper=HELPER, ledger=None):
        aab = self.dir / "app.aab"
        code, _ = pr.version_for_tag("android/v0.1.1")
        aab.write_bytes(f"fake-aab\ncode={code}\n".encode())
        return ("publish", "--manifest", str(base.FIXTURES / "manifest-v0.1.1.json"), "--aab", str(aab),
                "--ledger", str(ledger or self.co / "ledger"), "--ledger-sync", helper, *extra)

    def run_publish(self, *extra, play=None, **kw):
        tracks = {t: [{"versionCodes": [str(self.boot_code)]}] for t in ("qa", "tv:qa")}
        self.play = play or base.FakePlay(bundles={self.boot_code: "a" * 64}, tracks=tracks)
        with mock.patch.object(pr, "HttpPlayApi", lambda *a: self.play), mock.patch.object(pr, "access_token_from_env", lambda: "t"):
            return self.main(*self.publish_args(*extra, **kw))

    def test_only_the_packaged_absolute_helper(self):
        copy = self.dir / "ledger-sync.sh"
        copy.write_bytes(pr.LEDGER_HELPER.read_bytes())
        copy.chmod(0o755)
        link = self.dir / "link.sh"
        link.symlink_to(HELPER)
        for helper in ("ledger-sync.sh", str(copy), str(link), f"{HELPER} --x", "true"):
            with self.subTest(helper):
                rc, _, err = self.run_publish(helper=helper)
                self.assertEqual((rc, self.play.calls), (pr.EXIT_REFUSED, []), err)

    def test_ledger_must_be_in_a_real_checkout_root(self):
        link = self.dir / "linked"
        link.symlink_to(self.co)
        for ledger in (self.co / "ledger" / PKG, link / "ledger", self.dir / "none" / "ledger"):
            with self.subTest(str(ledger)):
                rc, _, err = self.run_publish(ledger=ledger)
                self.assertEqual((rc, self.play.calls), (pr.EXIT_REFUSED, []), err)

    def test_dry_run_with_verify_is_a_usage_error(self):
        with self.assertRaises(SystemExit) as ctx:
            self.run_publish("--dry-run", "--verify")
        self.assertEqual(ctx.exception.code, pr.EXIT_USAGE)

    def test_publish_pushes_each_state_and_writes_evidence(self):
        ev = self.dir / "evidence.json"
        rc, out, err = self.run_publish("--evidence", str(ev), "--unsigned-sha256", "1" * 64)
        self.assertEqual(rc, pr.EXIT_OK, err)
        self.assertEqual(json.loads(out), json.loads(ev.read_text()))
        self.assertEqual(self.git(self.remote, "rev-list", "--count", BRANCH), "4")

    def test_unusable_evidence_path_stops_before_any_write(self):
        before = self.remote_head()
        for path in (self.co / "e.json", self.dir / "none" / "e.json"):
            rc, _, err = self.run_publish("--evidence", str(path))
            self.assertEqual((rc, self.play.calls, self.remote_head()), (pr.EXIT_REFUSED, [], before), err)

    def test_stale_checkout_is_refreshed_before_reads(self):
        code, _ = pr.version_for_tag("android/v0.1.1")
        other = self.clone("other")
        self.commit(other, {f"ledger/{PKG}/{code}.json": pr.Ledger.encode(row(code, "committed")).decode()})
        rc, out, err = self.main("ledger-status", "--ledger", str(self.co / "ledger"), "--package", PKG, "--tag", "android/v0.1.1")
        self.assertEqual((rc, json.loads(out)["state"]), (pr.EXIT_OK, "committed"), err)

    def test_ledger_moved_during_the_run_stops_it(self):
        other = self.clone("other")
        tracks = {t: [{"versionCodes": [str(self.boot_code)]}] for t in ("qa", "tv:qa")}
        play = base.FakePlay(bundles={self.boot_code: "a" * 64}, tracks=tracks)
        insert = play.edit_insert
        play.edit_insert = lambda: (self.commit(other, {"ledger/new": "n"}), insert())[1]
        rc, _, err = self.run_publish(play=play)
        self.assertEqual((rc, play.writes()), (pr.EXIT_REFUSED, []), err)

    def test_seed_ledger_pushes_and_refuses_a_second_seed(self):
        args = ("seed-ledger", "--ledger", str(self.co / "ledger"), "--ledger-sync", HELPER, "--package", PKG,
                "--tag", "android/v0.1.1", "--sha256", "b" * 64, "--signer-sha256", ":".join(["AB"] * 32),
                "--tracks", "qa", "--console-state", "s", "--tv-same-code", "accepted")
        self.assertEqual(self.main(*args)[0], pr.EXIT_OK)
        head = self.remote_head()
        self.assertEqual(self.main(*args)[0], pr.EXIT_REFUSED)
        self.assertEqual(self.remote_head(), head)


class CommitRefusal(base.Base):
    def test_explicit_4xx_is_never_promoted_by_readback(self):
        for status, promoted in ((400, False), (403, False), (409, False), (408, True), (500, True)):
            with self.subTest(status):
                self.tearDown()
                self.setUp()
                play = self.boot_play()
                apply = play.edit_commit

                def commit(edit):
                    apply(edit)  # the readback would show the intended release either way
                    raise pr.PlayHttpError(status, "no")

                play.edit_commit = commit
                if promoted:
                    self.assertEqual(pr.publish(self.manifest, self.aab, self.ledger, play).status, "published")
                else:
                    with self.assertRaises(pr.Refused):
                        pr.publish(self.manifest, self.aab, self.ledger, play)
                    self.assertEqual(self.ledger.get(PKG, self.code)["state"], "uploaded")

    def test_dry_run_with_verify_is_refused(self):
        with self.assertRaises(pr.Refused):
            pr.publish(self.manifest, self.aab, self.ledger, self.boot_play(), dry_run=True, verify=True)


if __name__ == "__main__":
    unittest.main()
