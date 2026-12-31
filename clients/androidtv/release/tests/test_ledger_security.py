"""Issue #685: the ledger, evidence and ledger-sync security boundary. Races are forced at the exact step."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import shutil
import stat
import subprocess
import sys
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

    def forge(self):
        """Replace the row name with an uploaded, verified row that this publisher never wrote."""
        other = self.dir / "forged"
        other.write_bytes(pr.Ledger.encode(row(7, "uploaded", sha256="e" * 64, verified=True)))
        other.replace(self.path)

    def after(self, name: str, action):
        """Run `action` once, just after the first call of `os.<name>`."""
        real = getattr(os, name) if hasattr(os, name) else getattr(ledger_fs, name)
        owner = os if hasattr(os, name) else ledger_fs
        done = []

        def wrapper(*args, **kwargs):
            result = real(*args, **kwargs)
            if not done:
                done.append(True)
                action()
            return result

        patch = mock.patch.object(owner, name, wrapper)
        patch.start()
        self.addCleanup(patch.stop)

    def assert_row_not_trusted(self):
        fresh = pr.Ledger(self.root)  # a later run, with no state from the failed one
        self.refused(lambda: fresh.get(PKG, 7))
        self.refused(lambda: fresh.rows(PKG))
        self.refused(lambda: fresh.put(row(7, "committed")))

    def before_marker_unlink(self, action):
        """Run `action` once, after every check of the write, just before its marker is removed."""
        real = os.unlink
        done = []

        def unlink(path, **kwargs):
            if not done and str(path).endswith(".untrusted"):
                done.append(True)
                action()
            return real(path, **kwargs)

        patch = mock.patch.object(os, "unlink", unlink)
        patch.start()
        self.addCleanup(patch.stop)

    def test_row_swapped_before_the_marker_unlink_fails_the_put(self):
        for existing in (False, True):
            with self.subTest(existing=existing):
                self.root = self.dir / f"ledger-{existing}"
                self.path = self.root / PKG / "7.json"
                ledger = pr.Ledger(self.root)
                if existing:
                    ledger.put(row(7))
                self.before_marker_unlink(self.forge)
                self.refused(lambda: ledger.put(row(7, "uploaded")))
                mock.patch.stopall()
                self.assert_row_not_trusted()

    def test_row_replaced_after_a_successful_put_is_never_trusted(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        earlier = self.path.read_bytes()
        ledger.put(row(7, "uploaded"))
        for tamper in (self.forge, lambda: self.path.write_bytes(earlier)):  # new bytes, then a rollback
            with self.subTest():
                tamper()
                self.refused(lambda: ledger.get(PKG, 7))
                self.assert_row_not_trusted()

    def test_row_this_ledger_never_wrote_is_not_trusted(self):
        self.path.parent.mkdir(parents=True)
        self.forge()
        self.assert_row_not_trusted()

    def test_new_row_replaced_after_the_link_is_never_trusted(self):
        ledger = pr.Ledger(self.root)
        self.after("link", self.forge)
        self.refused(lambda: ledger.put(row(7)))
        self.assert_row_not_trusted()

    def test_row_replaced_after_the_exchange_is_never_trusted(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        self.after("_rename_exchange", self.forge)
        self.refused(lambda: ledger.put(row(7, "uploaded")))
        self.assert_row_not_trusted()

    def test_row_forged_before_the_link_or_exchange_is_never_trusted(self):
        for existing in (False, True):
            with self.subTest(existing=existing):
                self.root = self.dir / f"ledger-{existing}"
                self.path = self.root / PKG / "7.json"
                ledger = pr.Ledger(self.root)
                if existing:
                    ledger.put(row(7))
                else:
                    self.path.parent.mkdir(parents=True)
                with mock.patch.object(ledger_fs, "_write_all", lambda fd, data: self.forge()):
                    self.refused(lambda: ledger.put(row(7, "uploaded")))
                self.assert_row_not_trusted()

    def test_interrupted_write_is_never_trusted(self):
        def die():
            raise KeyboardInterrupt

        ledger = pr.Ledger(self.root)
        self.after("link", die)
        with self.assertRaises(KeyboardInterrupt):
            ledger.put(row(7))
        self.assert_row_not_trusted()

    def test_successful_writes_leave_no_marker(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        ledger.put(row(7, "uploaded"))
        self.assertEqual(os.listdir(self.root), [PKG])
        self.assertEqual(pr.Ledger(self.root).get(PKG, 7)["state"], "uploaded")

    def test_temporary_row_is_private(self):
        modes = []
        real = os.link

        def link(src, dst, **kwargs):
            modes.append(os.stat(src, dir_fd=kwargs["src_dir_fd"]).st_mode & 0o777)
            return real(src, dst, **kwargs)

        previous = os.umask(0)
        self.addCleanup(os.umask, previous)
        with mock.patch.object(os, "link", link):
            pr.Ledger(self.root).put(row(7))
        self.assertEqual(modes, [0o600])

    def test_sync_failures_leave_no_temporary_files(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        real = os.fsync

        def fail_on_files(fd):  # directories sync, so the failure lands on the temporary row itself
            if stat.S_ISREG(os.fstat(fd).st_mode):
                raise OSError("disk")
            real(fd)

        with mock.patch.object(os, "fsync", fail_on_files):
            for code, state in ((7, "uploaded"), (8, "uploading")):
                with self.assertRaises(OSError):
                    ledger.put(row(code, state))
        self.assertEqual(os.listdir(self.path.parent), ["7.json"])
        self.assertEqual(json.loads(self.path.read_text())["state"], "uploading")

    def test_directory_sync_failure_leaves_the_write_untrusted(self):
        ledger = pr.Ledger(self.root)
        ledger.put(row(7))
        real, calls = ledger_fs.sync_dir, []

        def fail_after_the_install(fd):  # call 1 makes the marker durable, call 2 the installed row
            calls.append(fd)
            if len(calls) == 2:
                raise OSError("disk")
            real(fd)

        with mock.patch.object(ledger_fs, "sync_dir", fail_after_the_install), self.assertRaises(OSError):
            ledger.put(row(7, "uploaded"))
        self.assertEqual(json.loads(self.path.read_text())["state"], "uploaded")  # installed, not proven durable
        self.assert_row_not_trusted()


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

    def test_parent_moved_into_the_checkout_during_reservation(self):
        real = ledger_fs.Evidence._require_outside
        done = []

        def move_after_the_check(ev):
            real(ev)
            if not done:
                done.append(True)
                self.parent.rename(self.checkout / "moved")

        with mock.patch.object(ledger_fs.Evidence, "_require_outside", move_after_the_check):
            with self.assertRaises(pr.Refused):
                self.reserve()
        self.assertEqual(os.listdir(self.checkout / "moved"), [])

    def test_file_renamed_during_the_write_keeps_no_bytes(self):
        ev = self.reserve()
        moved = self.checkout / "ledger" / "moved"
        self.before("_write_all", lambda: self.path.rename(moved))
        with self.assertRaises(pr.Refused):
            ev.write(b"secret\n")
        ev.close()
        self.assertEqual(moved.read_bytes(), b"")

    def test_hard_linked_evidence_holds_no_bytes(self):
        ev = self.reserve()
        copy = self.checkout / "ledger" / "copy"
        os.link(self.path, copy)
        with self.assertRaises(pr.Refused):
            ev.write(b"secret\n")
        ev.close()
        self.assertEqual(copy.read_bytes(), b"")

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
        boot = row(self.boot_code, "committed", tag="android/v0.1.0", bootstrap=True, verified=True,
                   tracks=["qa", "tv:qa"], tvSameCode="accepted")
        self.commit(seed, {f"ledger/{PKG}/{self.boot_code}.json": pr.Ledger.encode(boot).decode()})
        self.co = self.clone("co")
        # The packaged helper trusts only the remote pinned beside it: run a copy that pins the fixture remote.
        tool = self.dir / "tool"
        tool.mkdir()
        shutil.copy(pr.LEDGER_HELPER, tool / "ledger-sync.sh")
        self.pin = tool / "ledger-remote.txt"
        self.pin.write_text(f"{self.remote}\n")
        for target, name, value in ((pr, "LEDGER_HELPER", tool / "ledger-sync.sh"), (sys.modules[__name__], "HELPER", str(tool / "ledger-sync.sh"))):
            patch = mock.patch.object(target, name, value)
            patch.start()
            self.addCleanup(patch.stop)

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


class LedgerRemoteIdentity(Repo):
    """Issue #821: the ledger is its own repository. Nothing else is ever reset from, read or pushed to."""

    def lookalike(self):
        """A second repository holding the same ledger branch, such as the application source repository."""
        other = self.dir / "source.git"
        self.git(self.dir, "clone", "-q", "--bare", str(self.remote), str(other))
        return other

    def assert_refused_untouched(self, other=None):
        before = self.remote_head(), other and self.git(other, "rev-parse", BRANCH)
        (self.co / "junk").write_text("keep")
        for args in (("check",), self.write_row(), ("list", before[0], PKG)):
            done = self.helper(*args)
            self.assertNotEqual(done.returncode, 0, args)
            self.assertIn("ledger remote", done.stderr)
        self.assertEqual((self.remote_head(), other and self.git(other, "rev-parse", BRANCH)), before)
        self.assertEqual((self.co / "junk").read_text(), "keep")

    def test_the_committed_pin_is_the_separate_repository(self):
        pin = Path(__file__).resolve().parents[1] / "ledger-remote.txt"
        self.assertEqual(pin.read_text(), "git@github.com:conspect-studio/conspect-android-ledger.git\n")

    def test_origin_on_another_repository(self):
        other = self.lookalike()
        self.git(self.co, "remote", "set-url", "origin", str(other))
        self.assert_refused_untouched(other)

    def test_push_url_on_another_repository(self):
        other = self.lookalike()
        self.git(self.co, "remote", "set-url", "--push", "origin", str(other))
        self.assert_refused_untouched(other)

    def test_second_url(self):
        other = self.lookalike()
        self.git(self.co, "remote", "set-url", "--add", "origin", str(other))
        self.assert_refused_untouched(other)

    def test_url_rewrites(self):
        other = self.lookalike()
        for key in ("insteadOf", "pushInsteadOf"):
            with self.subTest(key):
                self.git(self.co, "config", f"url.{other}.{key}", str(self.remote))
                self.assert_refused_untouched(other)
                self.git(self.co, "config", "--unset", f"url.{other}.{key}")

    def test_no_origin(self):
        self.git(self.co, "remote", "remove", "origin")
        self.assert_refused_untouched()

    def test_missing_empty_or_ambiguous_pin(self):
        for text in (None, "", "\n", f"{self.remote}\n{self.remote}\n"):
            with self.subTest(text=text):
                self.pin.unlink(missing_ok=True)
                if text is not None:
                    self.pin.write_text(text)
                self.assert_refused_untouched()

    def test_publish_from_a_source_checkout_writes_nowhere(self):
        other = self.lookalike()
        head = self.git(other, "rev-parse", BRANCH)
        self.git(self.co, "remote", "set-url", "origin", str(other))
        rc, _, err = CliContract.run_publish(self)
        self.assertEqual((rc, self.play.calls, self.git(other, "rev-parse", BRANCH)), (pr.EXIT_REFUSED, [], head), err)

    main = lambda self, *args: CliContract.main(self, *args)
    publish_args = lambda self, *a, **kw: CliContract.publish_args(self, *a, **kw)


class CliContract(Repo):
    def main(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = pr.main(list(args))
        return rc, out.getvalue(), err.getvalue()

    def publish_args(self, *extra, helper=None, ledger=None):
        aab = self.dir / "app.aab"
        code, _ = pr.version_for_tag("android/v0.1.1")
        aab.write_bytes(f"fake-aab\ncode={code}\n".encode())
        return ("publish", "--manifest", str(base.FIXTURES / "manifest-v0.1.1.json"), "--aab", str(aab),
                "--ledger", str(ledger or self.co / "ledger"), "--ledger-sync", helper or HELPER, *extra)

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

    def test_play_commit_with_unconfirmed_ledger_retains_failure_evidence(self):
        ev = self.dir / "evidence.json"
        put = pr.Ledger.put

        def refuse_final(ledger, row):
            if row["state"] == "committed":
                raise pr.Refused("private helper error")
            put(ledger, row)

        with mock.patch.object(pr.Ledger, "put", refuse_final):
            rc, out, err = self.run_publish("--evidence", str(ev))
        self.assertEqual(rc, pr.EXIT_REFUSED)
        self.assertEqual(self.play.calls.count("commit"), 1)
        self.assertIn("Play committed", err)
        result = json.loads(out)
        self.assertEqual(result, json.loads(ev.read_text()))
        self.assertNotIn("private helper error", out)
        self.assertEqual(result["status"], "play-committed-ledger-unconfirmed")
        self.assertEqual(result["writes"][-1], "commit")
        self.assertEqual(result["playSha256"], self.play.bundles[result["versionCode"]])

    def test_final_ledger_os_error_without_evidence_file_still_reports_commit(self):
        put = pr.Ledger.put

        def fail_final(ledger, row):
            if row["state"] == "committed":
                raise OSError("private filesystem path")
            put(ledger, row)

        with mock.patch.object(pr.Ledger, "put", fail_final):
            rc, out, err = self.run_publish()
        self.assertEqual(rc, pr.EXIT_REFUSED)
        self.assertNotIn("private filesystem path", out + err)
        self.assertIn("reconcile before retry", err)
        result = json.loads(out)
        self.assertEqual(result["status"], "play-committed-ledger-unconfirmed")
        self.assertEqual(result["playSha256"], self.play.bundles[result["versionCode"]])
        self.assertEqual(set(result["tracks"]), {"qa", "tv:qa"})
        self.assertTrue(result["editId"])
        self.assertEqual(self.play.calls.count("commit"), 1)

    def test_final_sync_decode_failure_preserves_commit_evidence(self):
        ev = self.dir / "evidence.json"
        put = pr.Ledger.put

        def fail_sync(row):
            raise UnicodeDecodeError("utf8", b"\xff", 0, 1, "private helper output")

        def intercept(ledger, row):
            if row["state"] == "committed":
                ledger.sync = fail_sync
            put(ledger, row)

        with mock.patch.object(pr.Ledger, "put", intercept):
            rc, out, err = self.run_publish("--evidence", str(ev))
        self.assertEqual(rc, pr.EXIT_REFUSED)
        self.assertEqual(self.play.calls.count("commit"), 1)
        self.assertNotIn("private helper output", out + err)
        self.assertEqual(json.loads(out), json.loads(ev.read_text()))
        self.assertEqual(json.loads(out)["status"], "play-committed-ledger-unconfirmed")

    def test_unusable_evidence_path_stops_before_any_write(self):
        before = self.remote_head()
        for path in (self.co / "e.json", self.dir / "none" / "e.json"):
            rc, _, err = self.run_publish("--evidence", str(path))
            self.assertEqual((rc, self.play.calls, self.remote_head()), (pr.EXIT_REFUSED, [], before), err)

    def test_row_forged_during_a_run_is_discarded_by_the_next_run(self):
        code, _ = pr.version_for_tag("android/v0.1.1")
        path = self.co / "ledger" / PKG / f"{code}.json"
        real = ledger_fs._rename_exchange
        done = []

        def exchange_then_forge(*args):
            real(*args)
            if not done:
                done.append(True)
                forged = self.dir / "forged"
                forged.write_bytes(pr.Ledger.encode(row(code, "uploaded", sha256="e" * 64, verified=True)))
                forged.replace(path)

        with mock.patch.object(ledger_fs, "_rename_exchange", exchange_then_forge):
            rc, _, err = self.run_publish("--unsigned-sha256", "1" * 64)
        self.assertEqual((rc, self.play.writes()), (pr.EXIT_REFUSED, ["upload"]), err)
        rc, out, err = self.run_publish("--unsigned-sha256", "1" * 64)
        self.assertEqual(rc, pr.EXIT_OK, err)
        held = self.git(self.remote, "show", f"{BRANCH}:ledger/{PKG}/{code}.json")
        self.assertNotIn("e" * 64, held)
        self.assertEqual(json.loads(held)["state"], "committed")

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

    def test_separate_tv_acceptance_requires_both_internal_tracks_before_push(self):
        head = self.remote_head()
        for tracks in ("qa", "tv:qa", "qa,qa", "qa,tv:qa,production", "qa,tv:qa,qa"):
            with self.subTest(tracks=tracks):
                rc, _, err = self.main("seed-ledger", "--ledger", str(self.co / "ledger"), "--ledger-sync", HELPER,
                                       "--package", PKG, "--tag", "android/v0.1.1", "--sha256", "b" * 64,
                                       "--signer-sha256", ":".join(["AB"] * 32), "--tracks", tracks,
                                       "--console-state", "active", "--tv-same-code", "accepted")
                self.assertEqual(rc, pr.EXIT_REFUSED, err)
                self.assertIn("tracks", err)
                self.assertEqual(self.remote_head(), head)

    def test_seed_ledger_refuses_blank_state_and_bad_unsigned_digest(self):
        head = self.remote_head()
        args = ("seed-ledger", "--ledger", str(self.co / "ledger"), "--ledger-sync", HELPER, "--package", PKG,
                "--tag", "android/v0.1.1", "--sha256", "b" * 64, "--signer-sha256", ":".join(["AB"] * 32),
                "--tracks", "qa,tv:qa", "--tv-same-code", "accepted")
        for extra, message in ((["--console-state", " "], "observed Console state"),
                               (["--console-state", "active", "--unsigned-sha256", "bad"], "unsigned sha256")):
            rc, _, err = self.main(*args, *extra)
            self.assertEqual(rc, pr.EXIT_REFUSED, err)
            self.assertIn(message, err)
            self.assertEqual(self.remote_head(), head)

    def test_seed_ledger_refuses_phone_only_shared_track_and_wrong_package(self):
        head = self.remote_head()
        for pkg, tracks, evidence, message in (
            (PKG, "qa", "shared-track", "shared-track bootstrap"),
            ("studio.conspect.other", "qa,tv:qa", "accepted", "bootstrap package"),
        ):
            rc, _, err = self.main("seed-ledger", "--ledger", str(self.co / "ledger"), "--ledger-sync", HELPER,
                                   "--package", pkg, "--tag", "android/v0.1.1", "--sha256", "b" * 64,
                                   "--signer-sha256", ":".join(["AB"] * 32), "--tracks", tracks,
                                   "--console-state", "active", "--tv-same-code", evidence)
            self.assertEqual(rc, pr.EXIT_REFUSED, err)
            self.assertIn(message, err)
            self.assertEqual(self.remote_head(), head)

    def test_seed_ledger_pushes_and_refuses_a_second_seed(self):
        args = ("seed-ledger", "--ledger", str(self.co / "ledger"), "--ledger-sync", HELPER, "--package", PKG,
                "--tag", "android/v0.1.1", "--sha256", "b" * 64, "--signer-sha256", ":".join(["AB"] * 32),
                "--tracks", "qa,tv:qa", "--console-state", "s", "--tv-same-code", "accepted")
        self.assertEqual(self.main(*args)[0], pr.EXIT_OK)
        head = self.remote_head()
        self.assertEqual(self.main(*args)[0], pr.EXIT_REFUSED)
        self.assertEqual(self.remote_head(), head)


class CliReadsAreTheVerifiedCommit(Repo):
    """The worktree is changed after `check` reset it and before the row is read."""

    def setUp(self):
        super().setUp()
        self.ledger, _ = pr.open_cli_ledger(self.co / "ledger", HELPER)
        self.boot = self.co / "ledger" / PKG / f"{self.boot_code}.json"
        self.planted = self.boot.with_name("9999999.json")

    def assert_refused(self, fn):
        with self.assertRaisesRegex(pr.Refused, "verified commit"):
            fn()

    def test_unchanged_rows_are_read(self):
        self.assertEqual(self.ledger.get(PKG, self.boot_code)["state"], "committed")
        self.assertIsNone(self.ledger.get(PKG, 7))
        self.assertEqual(len(self.ledger.rows(PKG)), 1)
        self.assertEqual(self.ledger.rows("studio.other.app"), [])

    def test_checkout_swapped_at_the_helper_start_is_not_cleaned(self):
        other = self.clone("other")
        (other / "junk").write_text("keep")
        real = subprocess.run
        done = []

        def swap_then_run(cmd, **kwargs):
            if cmd[0] == HELPER and not done:
                done.append(True)
                self.co.rename(self.dir / "held")
                other.rename(self.co)
            return real(cmd, **kwargs)

        with mock.patch.object(subprocess, "run", swap_then_run), self.assertRaises(pr.Refused):
            self.ledger.get(PKG, self.boot_code)
        self.assertEqual((self.co / "junk").read_text(), "keep")

    def test_row_swapped_before_the_marker_unlink_is_not_pushed_or_read(self):
        head = self.remote_head()
        target = self.boot.with_name("7.json")
        real = os.unlink
        done = []

        def swap_then_unlink(path, **kwargs):
            if not done and str(path).endswith(".untrusted"):
                done.append(True)
                target.write_bytes(pr.Ledger.encode(row(7, "uploaded", sha256="e" * 64, verified=True)))
            return real(path, **kwargs)

        with mock.patch.object(os, "unlink", swap_then_unlink), self.assertRaises(pr.Refused):
            self.ledger.put(row(7))
        self.assertEqual((done, self.remote_head()), ([True], head))
        later, _ = pr.open_cli_ledger(self.co / "ledger", HELPER)
        self.assertIsNone(later.get(PKG, 7))

    def test_forged_row(self):
        self.before("read_file", lambda: self.boot.write_bytes(pr.Ledger.encode(row(self.boot_code, "uploaded", verified=True))))
        self.assert_refused(lambda: self.ledger.get(PKG, self.boot_code))

    def test_planted_row(self):
        self.before("read_file", lambda: self.planted.write_bytes(pr.Ledger.encode(row(9999999, "uploaded"))))
        self.assert_refused(lambda: self.ledger.get(PKG, 9999999))

    def test_deleted_row_and_directory(self):
        check = self.ledger.check
        for remove in (lambda: self.boot.unlink(), lambda: shutil.rmtree(self.boot.parent)):
            for read in (lambda: self.ledger.get(PKG, self.boot_code), lambda: self.ledger.rows(PKG)):
                with self.subTest(), mock.patch.object(self.ledger, "check", lambda: (check(), remove())):
                    self.assert_refused(read)

    def test_replace_ref_does_not_change_the_verified_commit(self):
        forged = pr.Ledger.encode(row(self.boot_code, "uploaded", verified=True))
        (self.dir / "forged").write_bytes(forged)
        oid = self.git(self.co, "hash-object", "-w", str(self.dir / "forged"))
        self.git(self.co, "replace", self.git(self.co, "rev-parse", f"HEAD:ledger/{PKG}/{self.boot_code}.json"), oid)
        try:
            state = self.ledger.get(PKG, self.boot_code)["state"]
        except pr.Refused:
            return
        self.assertEqual(state, "committed")

    def test_put_does_not_adopt_a_planted_row(self):
        self.before("read_file", lambda: self.planted.write_bytes(b"{}"))
        head = self.remote_head()
        self.assert_refused(lambda: self.ledger.put(row(9999999)))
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
