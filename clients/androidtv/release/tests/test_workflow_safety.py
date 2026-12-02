"""Workflow-level guardrails for Android release secret-bearing jobs."""

from pathlib import Path
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[4]
WORKFLOW = ROOT / ".github/workflows/android-release.yml"


class AndroidReleaseWorkflowSafetyTests(unittest.TestCase):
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
