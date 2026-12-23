"""Exercise the real Bash retry loop with synthetic fatal-mode observations only."""

import subprocess
import tempfile
import unittest
from pathlib import Path


class BoundedExitRetry(unittest.TestCase):
    def check_attempts(self, first, second, expected_attempts, expected_status):
        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "fake-engine"
            binary.write_text(
                '''#!/usr/bin/env bash
set -eu
work="${2%/*}"
echo attempt >> "$0.calls"
case $(wc -l < "$0.calls" | tr -d ' ') in
  1) wake=FIRST ;;
  2) wake=SECOND ;;
  *) exit 99 ;;
esac
mkdir -p "$work/.multiview"
echo running > "$work/.multiview/active.toml"
printf '#EXTM3U\\n#EXT-X-ENDLIST\\n' > "$work/hls/index.m3u8"
echo 'chaos: C exit handler loaded'
echo 'fatal encoded-output consumer failure: ticks behind the clock'
echo 'exit deadline armed; exit watchdog scheduling class'
echo 'stage="egress-joined"'
echo 'chaos: holding source teardown'
echo 'exit-time running-state persist written'
echo "teardown overran the deadline; exiting with code 1 fired_after_decision_ms=2000 worst_wake_late_ms=$wake max_wait_ms=20"
if [ "$wake" = bad ]; then exit 0; fi
exit 1
'''.replace("FIRST", first).replace("SECOND", second)
            )
            binary.chmod(0o700)
            result = subprocess.run(
                ["bash", Path(__file__).with_name("chaos-bounded-exit.sh"), binary, "1", "fatal"],
                env={"PATH": "/usr/bin:/bin:/usr/local/bin", "CHAOS_MAX_WAKE_LATE_MS": "200"},
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15,
            )
            self.assertEqual(result.returncode, expected_status, result.stdout)
            attempts = Path(root, "fake-engine.calls").read_text().splitlines()
            self.assertEqual(len(attempts), expected_attempts, result.stdout)

    def test_late_host_retries_once(self):
        self.check_attempts("239", "200", 2, 0)

    def test_second_late_host_fails(self):
        self.check_attempts("239", "201", 2, 1)

    def test_behavioral_failure_never_retries(self):
        self.check_attempts("bad", "0", 1, 1)

    def test_behavioral_failure_on_retry_still_fails(self):
        self.check_attempts("239", "bad", 2, 1)

    def test_bound_is_inclusive(self):
        self.check_attempts("200", "bad", 1, 0)


if __name__ == "__main__":
    unittest.main()
