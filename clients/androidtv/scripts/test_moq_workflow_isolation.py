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
        self.assertEqual(self.job["permissions"], {"contents": "read"})
        self.assertFalse(any("packages:" in line or "secrets." in line for line in self.text.splitlines()))

    def test_exact_source_recipe_is_checked_out_and_built_before_pr_code(self):
        recipe_sha = "48a6dc289903ded47bdfdee7a2132a1c52507e6a"
        recipe = next(step for step in self.steps if step.get("name") == "checkout pinned FFmpeg build recipe")
        build = next(step for step in self.steps if step.get("name") == "build pinned FFmpeg prefix from trusted source recipe")
        pr_checkout_i = next(i for i, step in enumerate(self.steps)
                             if step.get("uses", "").startswith("actions/checkout")
                             and step.get("with", {}).get("ref") == "${{ env.HEAD_SHA }}")
        self.assertEqual(recipe["with"]["ref"], "${{ env.FFMPEG_RECIPE_SHA }}")
        self.assertEqual(self.job["env"]["FFMPEG_RECIPE_SHA"], recipe_sha)
        self.assertFalse(recipe["with"]["persist-credentials"])
        build_i = self.steps.index(build)
        self.assertLess(self.steps.index(recipe), build_i)
        self.assertLess(build_i, pr_checkout_i)
        self.assertIn("--target export", build["run"])
        self.assertIn("--build-arg FF_HWACCEL=vaapi", build["run"])
        self.assertIn("--build-arg FF_LICENSE=lgpl", build["run"])
        self.assertIn("9.0.2-srt1.5.7-r2-lgpl", build["run"])
        self.assertEqual(self.job["env"]["FFMPEG_VERSION"], "9.0.2")
        self.assertEqual(self.job["env"]["LIBSRT_VERSION"], "1.5.7")
        self.assertIn("apt package revisions", self.text)
        self.assertIn("floating debian:trixie", self.text)
        self.assertIn("source-stage base are pinned", self.text)
        self.assertIn("not claimed byte-identical", self.text)

    def test_source_prefix_is_installed_at_canonical_path_and_checked_for_real(self):
        build = next(step for step in self.steps if step.get("name") == "build pinned FFmpeg prefix from trusted source recipe")
        self.assertIn("sudo docker cp \"$cid:$FFMPEG_PREFIX\" \"$FFMPEG_PREFIX\"", build["run"])
        receiver = next(step for step in self.steps if step.get("name") == "build the moq-ingest receiver")
        self.assertEqual(receiver["env"]["FFMPEG_PREFIX"], "/opt/multiview-ffmpeg")
        self.assertIn('pkg-config --variable=prefix libavcodec', receiver["run"])
        self.assertIn('pkg-config --variable=includedir libavcodec', receiver["run"])
        self.assertIn('pkg-config --variable=libdir libavcodec', receiver["run"])
        self.assertIn("libavcodec.so.63", receiver["run"])
        self.assertIn('LD_LIBRARY_PATH="$FFMPEG_PREFIX/lib" ldd target/release/examples/moq_ingest_receiver', receiver["run"])
        self.assertIn("ldd_output=", receiver["run"])
        self.assertIn("expected_avcodec=\"$FFMPEG_PREFIX/lib/libavcodec.so.63\"", receiver["run"])
        self.assertIn('resolved_avcodec=', receiver["run"])
        self.assertIn("receiver has unresolved shared libraries", receiver["run"])
        self.assertIn("ldd failed for moq_ingest_receiver", receiver["run"])

    def test_workflow_has_no_registry_credentials_or_writes(self):
        self.assertNotIn("docker/login-action", self.text)
        self.assertNotIn("docker pull", self.text)
        self.assertNotIn("secrets.", self.text)
        self.assertNotIn("packages:", self.text)
        self.assertNotIn("cache-to:", self.text)
        self.assertNotIn("docker push", self.text)

    def test_checkouts_do_not_persist_credentials_and_artifacts_never_contain_credentials(self):
        checkouts = [step for step in self.steps if step.get("uses", "").startswith("actions/checkout")]
        self.assertEqual(len(checkouts), 4)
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
