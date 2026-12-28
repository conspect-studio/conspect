"""Executable security and isolation contracts for Android capture workflows."""

from pathlib import Path
import unittest

import yaml


WORKFLOW_PATH = Path(__file__).resolve().parents[3] / ".github/workflows/android-tv-capture.yml"


class WorkflowContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW_PATH.read_text()
        cls.workflow = yaml.safe_load(cls.text)
        cls.jobs = cls.workflow["jobs"]

    def test_only_moq_job_has_a_secret_expression_and_default_permissions_are_read_only(self):
        for job_name in ("capture", "shell"):
            self.assertNotIn("secrets.", yaml.safe_dump(self.jobs[job_name]))
        self.assertEqual(self.workflow["permissions"], {"contents": "read"})
        self.assertEqual(self.jobs["moq-probe"]["permissions"], {"contents": "read", "packages": "read"})

    def test_capture_and_shell_remain_manual_or_label_gated_and_publish_success_only(self):
        capture = self.jobs["capture"]
        shell = self.jobs["shell"]
        self.assertIn("android-tv-capture", capture["if"])
        self.assertIn("workflow_dispatch", capture["if"])
        self.assertIn("workflow_dispatch", shell["if"])
        self.assertIn("inputs.shell_form != 'none'", shell["if"])
        for job_name in ("capture", "shell"):
            uploads = [step for step in self.jobs[job_name]["steps"]
                       if "upload-artifact" in step.get("uses", "")]
            self.assertEqual([step["if"] for step in uploads], ["success()", "failure()"])

    def test_moq_job_is_pr_label_gated_and_token_use_is_job_scoped(self):
        job = self.jobs["moq-probe"]
        self.assertIn("android-moq-probe", job["if"])
        self.assertNotIn("workflow_dispatch", job["if"])
        self.assertEqual(job["permissions"], {"contents": "read", "packages": "read"})
        login = next(step for step in job["steps"] if "docker/login-action" in step.get("uses", ""))
        self.assertEqual(login["if"], "env.RECEIVER_SHA != ''")
        self.assertEqual(login["with"]["password"], "${{ secrets.GITHUB_TOKEN }}")
        self.assertEqual(login["with"]["registry"], "ghcr.io")
        checkout_steps = [step for step in job["steps"] if step.get("uses", "").startswith("actions/checkout")]
        self.assertTrue(checkout_steps)
        self.assertTrue(all(step["with"].get("persist-credentials") is False for step in checkout_steps))


if __name__ == "__main__":
    unittest.main()
