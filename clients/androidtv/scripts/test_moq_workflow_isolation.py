"""Security contracts for the separately isolated Android MoQ probe workflow."""

from pathlib import Path
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[3]
MOQ_PATH = ROOT / ".github/workflows/android-moq-probe.yml"
CAPTURE_PATH = ROOT / ".github/workflows/android-tv-capture.yml"


class MoqWorkflowIsolationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = MOQ_PATH.read_text()
        cls.workflow = yaml.safe_load(cls.text)
        cls.job = cls.workflow["jobs"]["moq-probe"]
        cls.steps = cls.job["steps"]

    def test_new_workflow_is_only_pr_label_gated_with_read_only_permissions(self):
        trigger = self.workflow.get("on", self.workflow.get(True))
        self.assertEqual(set(trigger), {"pull_request"})
        self.assertEqual(trigger["pull_request"]["types"], ["opened", "synchronize", "reopened", "labeled"])
        self.assertIn("android-moq-probe", self.job["if"])
        self.assertNotIn("pull_request_target", self.text)
        self.assertEqual(self.workflow["permissions"], {"contents": "read"})
        self.assertEqual(self.job["permissions"], {"contents": "read", "packages": "read"})

    def test_login_and_image_pull_precede_all_checkouts_and_code_execution(self):
        login_i = next(i for i, step in enumerate(self.steps) if "docker/login-action" in step.get("uses", ""))
        pull_i = next(i for i, step in enumerate(self.steps) if "docker pull" in step.get("run", ""))
        checkout_is = [i for i, step in enumerate(self.steps) if step.get("uses", "").startswith("actions/checkout")]
        self.assertLess(login_i, pull_i)
        self.assertTrue(checkout_is)
        self.assertLess(pull_i, min(checkout_is))
        self.assertFalse(any("${{ secrets." in step.get("run", "") for step in self.steps))

    def test_pinned_owner_image_fails_closed_and_credentials_are_removed_before_checkout(self):
        self.assertEqual(self.job["env"]["FFMPEG_IMAGE"],
                         "ghcr.io/conspect-studio/multiview-ffmpeg:9.0.2-srt1.5.7-r2-lgpl")
        self.assertNotIn("resolve-ffmpeg-image.sh", self.text)
        pull_i = next(i for i, step in enumerate(self.steps) if "docker pull" in step.get("run", ""))
        checkout_i = min(i for i, step in enumerate(self.steps) if step.get("uses", "").startswith("actions/checkout"))
        pull_step = self.steps[pull_i]
        self.assertIn("docker logout ghcr.io", pull_step["run"])
        self.assertIn("rm -rf -- \"$DOCKER_CONFIG\"", pull_step["run"])
        self.assertLess(pull_i, checkout_i)
        self.assertFalse(any("DOCKER_CONFIG" in (step.get("env", {}) or {}) for step in self.steps[checkout_i:]))

    def test_checkouts_do_not_persist_credentials_and_artifacts_never_contain_credentials(self):
        checkouts = [step for step in self.steps if step.get("uses", "").startswith("actions/checkout")]
        self.assertEqual(len(checkouts), 3)
        self.assertTrue(all(step["with"].get("persist-credentials") is False for step in checkouts))
        for step in self.steps:
            if "upload-artifact" in step.get("uses", ""):
                self.assertNotIn("DOCKER_CONFIG", str(step))
                self.assertNotIn("secrets.", str(step))

    def test_capture_and_shell_workflow_is_unchanged_and_has_no_moq_job(self):
        text = CAPTURE_PATH.read_text()
        workflow = yaml.safe_load(text)
        self.assertNotIn("moq-probe", workflow["jobs"])
        self.assertEqual(set(workflow["jobs"]), {"capture", "shell"})
        for job_name in ("capture", "shell"):
            self.assertNotIn("secrets.", yaml.safe_dump(workflow["jobs"][job_name]))
        self.assertEqual(len([p for p in (ROOT / ".github/workflows").glob("android-moq-probe.yml")]), 1)


if __name__ == "__main__":
    unittest.main()
