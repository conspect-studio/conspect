"""Workflow-level guardrails for Android release secret-bearing jobs."""

from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[4]
WORKFLOW = ROOT / ".github/workflows/android-release.yml"


class AndroidReleaseWorkflowSafetyTests(unittest.TestCase):
    def test_android_ci_requires_iso_host_checks_without_skips(self):
        job = yaml.safe_load(WORKFLOW.with_name('ci.yml').read_text(encoding='utf-8'))['jobs']['android-tv']
        checks = [s for s in job['steps'] if 'test_*iso*.py' in s.get('run', '')]
        self.assertEqual(len(checks), 1)
        step = checks[0]
        self.assertNotIn('if', step)
        self.assertFalse(step.get('continue-on-error', False))
        self.assertIn('apt-get install -y --no-install-recommends ffmpeg', step['run'])
        self.assertIn("discover('scripts', 'test_*iso*.py')", step['run'])
        self.assertIn('result.testsRun == 0', step['run'])
        self.assertIn('result.skipped', step['run'])
        self.assertIn('not result.wasSuccessful()', step['run'])

    def test_each_unsigned_build_checks_its_own_merged_manifest(self):
        guard = ('python3 -B scripts/inspect_iso_manifest.py < '
                 'app/build/intermediates/merged_manifest/release/processReleaseMainManifest/AndroidManifest.xml')
        for filename, job, count in (("ci.yml", "android-tv", 2), ("android-release.yml", "build", 1)):
            with self.subTest(workflow=filename):
                config = yaml.safe_load(WORKFLOW.with_name(filename).read_text(encoding="utf-8"))["jobs"][job]
                self.assertEqual(config["defaults"]["run"]["working-directory"], "clients/androidtv")
                builds = 0
                for step in config["steps"]:
                    lines = step.get("run", "").splitlines()
                    for index, line in enumerate(lines):
                        if line.strip().endswith("bundleRelease"):
                            builds += 1
                            self.assertEqual(lines[index + 1].strip(), guard)
                self.assertEqual(builds, count)

    def test_tagged_bundle_checks_elf_before_staging(self):
        steps = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["build"]["steps"]
        lines = next(s["run"] for s in steps if s.get("name") == "bundleRelease (unsigned)").splitlines()
        bundle = "app/build/outputs/bundle/release/app-release.aab"
        stage = lines.index(f'cp {bundle} "$RUNNER_TEMP/unsigned.aab"')
        self.assertEqual(lines[stage - 1], f"python3 -B scripts/check_elf_alignment.py {bundle}")

    def test_android_builds_require_existing_sdk_approval(self):
        for filename, job in (("ci.yml", "android-tv"), ("android-release.yml", "build")):
            with self.subTest(workflow=filename, job=job):
                steps = yaml.safe_load(WORKFLOW.with_name(filename).read_text(encoding="utf-8"))["jobs"][job]["steps"]
                scripts = [step.get("run", "") for step in steps]
                self.assertNotIn("--licenses", "\n".join(scripts))
                install, = [script for script in scripts if "sdkmanager" in script]
                self.assertNotRegex(install, r"\byes\s*\|")
                self.assertRegex(install, r'"\$sdkm" --install [^\n]+< /dev/null')
                for package in ("platforms/android-37.0", "build-tools/36.0.0"):
                    self.assertIn(package, install)
                self.assertIn('test -f "$ANDROID_HOME/$package/source.properties" ||', install)
                self.assertIn("exit 1", install)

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
                env={"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8", "LEDGER_KEY": key}, capture_output=True, text=True,
            )

        kind = "OPENSSH " + "PRIVATE KEY"
        begin, end = f"-----BEGIN {kind}-----", f"-----END {kind}-----"
        body = "bm90LWEtcmVhbC1rZXk="  # fixture text, not key material
        key = f"{begin}\n{body}\n{end}\n"
        # The action trims with JavaScript `trim()` and takes an empty result as "use the workflow token".
        # That removes U+FEFF and Unicode spaces too, so only the framing of a key is accepted.
        refused = [
            "", " ", "\n\t\n", "\ufeff", "\ufeff\n", " \ufeff ", "\u00a0", "\u1680", "\u2000", "\u2028", "\u2029",
            "\u202f", "\u3000", "not-a-real-key", begin, f"{begin}\n{end}\n", f"{begin}\n\ufeff\n{end}\n",
            f"{begin}\n{body}\n", f"{body}\n{end}\n", f"ssh-ed25519 {body}\n", f"\ufeff{key}", f"{key}trailing",
            key.replace("OPENSSH", "RSA"), key.replace("\n", " "),
        ]
        for value in refused:
            done = run(value)
            self.assertNotEqual(done.returncode, 0, repr(value))
            self.assertNotIn(body, done.stdout + done.stderr)
        for value in (key, key.rstrip("\n"), f"{begin}\n{body}\n{body}\n{end}\n"):
            done = run(value)
            self.assertEqual(done.returncode, 0, repr(value) + done.stderr)
            self.assertNotIn(body, done.stdout + done.stderr)

        # The format that the runbook's `ssh-keygen` command writes, from a throwaway key.
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{tmp}/k"], check=True)
            self.assertEqual(run(Path(f"{tmp}/k").read_text()).returncode, 0)


if __name__ == "__main__":
    unittest.main()
