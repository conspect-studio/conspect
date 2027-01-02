import subprocess
import unittest

import gradle_retry as gr

RATE = "> Could not GET 'https://repo.maven.apache.org/maven2/x.pom'. Received status code 429 from server: Too Many Requests\n"
COMPILE = "e: file:///app/src/main/kotlin/A.kt:3:5 Unresolved reference 'x'.\nFAILURE: Build failed with an exception.\n"


class GradleRetryTest(unittest.TestCase):
    def runs(self, outputs):
        calls, slept = [], []
        it = iter(outputs)

        def call(c):
            code, out = next(it)
            calls.append(c)
            return subprocess.CompletedProcess(c, code, out)
        return calls, slept, lambda: gr.run(['./gradlew', 'assembleDebug'], sleep=slept.append, call=call)

    def test_a_compile_error_fails_at_once(self):
        calls, slept, go = self.runs([(1, COMPILE)])
        self.assertEqual(1, go())
        self.assertEqual((1, []), (len(calls), slept))

    def test_429_then_success(self):
        calls, slept, go = self.runs([(1, RATE), (0, 'BUILD SUCCESSFUL\n')])
        self.assertEqual(0, go())
        self.assertEqual([30], slept)

    def test_at_most_three_attempts_30_then_90(self):
        bad = RATE.replace('429', '503')
        calls, slept, go = self.runs([(1, bad), (1, bad), (1, bad), (0, '')])
        self.assertEqual(1, go())
        self.assertEqual((3, [30, 90]), (len(calls), slept))

    def test_a_compile_error_after_a_429_is_not_retried(self):
        calls, slept, go = self.runs([(1, RATE), (1, COMPILE), (0, '')])
        self.assertEqual(1, go())
        self.assertEqual(2, len(calls))

    def test_only_repository_status_codes_count(self):
        self.assertTrue(gr.transient(RATE))
        self.assertFalse(gr.transient(COMPILE))
        self.assertFalse(gr.transient('expected 429 frames, got 500\n'))
        self.assertFalse(gr.transient('Received status code 404 from server: Not Found\n'))


if __name__ == '__main__':
    unittest.main()
