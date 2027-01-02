#!/usr/bin/env python3
"""Run one Gradle command, retrying only when a repository refused it for load (lead, run 51932433779: Maven
Central answered HTTP 429 before anything of ours was tested). Up to 3 attempts, 30 s then 90 s apart, and only
when the output says a repository returned 429 or a 5xx. Anything else, a compile error included, fails at once on
the first attempt. No mirror, no change to the repositories (release builds share settings.gradle.kts).

Usage: gradle_retry.py ./gradlew --no-daemon <tasks...>
"""
from __future__ import annotations

import re
import subprocess
import sys
import time

PAUSES_S = (30, 90)
# Gradle: "Could not GET 'https://...'. Received status code 429 from server: Too Many Requests" (or 502, 503...).
TRANSIENT = re.compile(r'Received status code (429|5\d\d) from server')


def transient(output: str) -> bool:
    """Pure: the failed attempt's output says a repository refused for load (429) or failed (5xx)."""
    return bool(TRANSIENT.search(output))


def run(cmd: list[str], sleep=time.sleep, call=None) -> int:
    """Runs [cmd], echoing its output; returns the exit code of the last attempt."""
    call = call or (lambda c: subprocess.run(c, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors='replace'))
    for attempt in range(len(PAUSES_S) + 1):
        p = call(cmd)
        sys.stdout.write(p.stdout)
        sys.stdout.flush()
        if p.returncode == 0:
            return 0
        if attempt == len(PAUSES_S) or not transient(p.stdout):
            return p.returncode
        print(f'::warning::gradle: a repository answered {TRANSIENT.search(p.stdout).group(1)}; '
              f'attempt {attempt + 2} of {len(PAUSES_S) + 1} in {PAUSES_S[attempt]} s', flush=True)
        sleep(PAUSES_S[attempt])
    return 1


if __name__ == '__main__':
    sys.exit(run(sys.argv[1:]))
