"""Workflow-level guardrails for Android release secret-bearing jobs."""

from pathlib import Path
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


if __name__ == "__main__":
    unittest.main()
