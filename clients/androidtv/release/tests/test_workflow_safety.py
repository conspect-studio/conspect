"""Workflow-level guardrails for Android release secret-bearing jobs."""

from pathlib import Path
import subprocess
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[4]
WORKFLOW = ROOT / ".github/workflows/android-release.yml"


class AndroidReleaseWorkflowSafetyTests(unittest.TestCase):
    def test_release_runs_share_one_concurrency_group(self):
        workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        concurrency = workflow.get("concurrency")

        self.assertIsInstance(concurrency, dict, "release runs have no workflow-level concurrency group")
        group = concurrency.get("group")
        self.assertTrue(group, "the concurrency group has no name")
        # An expression (for example on github.ref) gives each tag its own group.
        self.assertNotIn("${{", group, "the group must be the same for every release run")

    def test_a_running_release_is_never_cancelled(self):
        workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        concurrency = workflow.get("concurrency")

        self.assertIsInstance(concurrency, dict, "release runs have no workflow-level concurrency group")
        self.assertIs(concurrency.get("cancel-in-progress"), False)

    def test_secret_bearing_jobs_are_disabled_at_job_level(self):
        workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
        jobs = workflow["jobs"]

        self.assertEqual(jobs["sign"]["if"], False)
        self.assertEqual(jobs["publish"]["if"], False)

        for name, job in jobs.items():
            has_secret = any("secrets." in str(step) for step in job.get("steps", []))
            enters_secret_environment = job.get("environment") == "play-internal"
            if has_secret or enters_secret_environment:
                self.assertIs(job.get("if"), False, f"{name} can access secrets without a job-level guard")

    def test_the_ledger_is_never_the_source_repository(self):
        jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
        pin = (ROOT / "clients/androidtv/release/ledger-remote.txt").read_text(encoding="utf-8").strip()
        ledger = []
        for name, job in jobs.items():
            self.assertNotEqual(job.get("permissions", {}).get("contents"), "write", name)
            for step in job.get("steps", []):
                self.assertNotIn("android-release-ledger", step.get("run", ""), f"{name} reads the ledger from source")
                if step.get("with", {}).get("ref") == "android-release-ledger":
                    ledger.append((name, step["with"]))
                elif "actions/checkout@" in step.get("uses", "") and name == "publish":
                    self.assertIs(step["with"]["persist-credentials"], False)

        self.assertEqual([name for name, _ in ledger], ["publish"])
        checkout = ledger[0][1]
        self.assertEqual(f"git@github.com:{checkout.get('repository')}.git", pin)
        self.assertEqual(checkout.get("ssh-key"), "${{ secrets.ANDROID_LEDGER_DEPLOY_KEY }}")
        self.assertNotIn("token", checkout)

    def test_an_absent_deploy_key_stops_before_the_ledger_checkout(self):
        # actions/checkout with an empty `ssh-key` silently uses the workflow token instead.
        steps = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["publish"]["steps"]
        names = [step.get("name") for step in steps]
        self.assertIn("require the ledger deploy key", names)
        preflight = names.index("require the ledger deploy key")
        checkout = names.index("check out the ledger repository")
        self.assertEqual(preflight + 1, checkout)
        for step in (steps[preflight], steps[checkout]):
            self.assertNotIn("if", step)
            self.assertNotIn("continue-on-error", step)
        self.assertEqual(steps[preflight]["env"], {"LEDGER_KEY": "${{ secrets.ANDROID_LEDGER_DEPLOY_KEY }}"})

        def run(key):
            return subprocess.run(
                ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", steps[preflight]["run"]],
                env={"PATH": "/usr/bin:/bin", "LEDGER_KEY": key}, capture_output=True, text=True,
            )

        # The action trims its inputs, so a blank key also means the workflow token.
        for key in ("", " ", "\n\t\n"):
            self.assertNotEqual(run(key).returncode, 0, repr(key))
        present = run("not-a-real-key")
        self.assertEqual(present.returncode, 0, present.stderr)
        self.assertNotIn("not-a-real-key", present.stdout + present.stderr)


if __name__ == "__main__":
    unittest.main()
