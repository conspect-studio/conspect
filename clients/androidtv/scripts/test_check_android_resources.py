import pathlib
import subprocess
import sys
import tempfile
import unittest

import check_android_resources as cr

HERE = pathlib.Path(__file__).resolve().parent


def tree(strings: str, kotlin: str = '', drawables=('ic_mic',)) -> tempfile.TemporaryDirectory:
    tmp = tempfile.TemporaryDirectory()
    src = pathlib.Path(tmp.name)
    (src / 'main/res/values').mkdir(parents=True)
    (src / 'main/res/drawable').mkdir(parents=True)
    for d in drawables:
        (src / f'main/res/drawable/{d}.xml').write_text('<vector/>')
    (src / 'main/res/values/strings.xml').write_text(f'<?xml version="1.0" encoding="utf-8"?>\n<resources>\n{strings}\n</resources>\n')
    (src / 'main/kotlin/x').mkdir(parents=True)
    (src / 'main/kotlin/x/A.kt').write_text(kotlin)
    return tmp


class ResourceCheckTest(unittest.TestCase):
    def problems(self, strings: str, kotlin: str = '') -> list[str]:
        with tree(strings, kotlin) as t:
            return cr.check(pathlib.Path(t))

    def test_the_two_strings_that_broke_run_51887119310(self):
        bad = self.problems('<string name="a">Check the phone\'s free space.</string>\n'
                            '<string name="b">did not pass the app\'s check</string>')
        self.assertEqual(len(bad), 2)
        self.assertTrue(all('unescaped apostrophe' in p for p in bad))
        self.assertEqual(self.problems("<string name=\"a\">Check the phone\\'s free space.</string>"), [])

    def test_apostrophe_inside_a_quoted_string_is_fine(self):
        self.assertEqual(self.problems('<string name="a">"it\'s fine"</string>'), [])

    def test_bare_double_quote(self):
        self.assertTrue(any('double quote' in p for p in self.problems('<string name="a">say "hi</string>')))
        self.assertEqual(self.problems('<string name="a">say \\"hi\\"</string>'), [])

    def test_escapes(self):
        self.assertEqual(self.problems(r'<string name="a">\#42</string>'), [])
        self.assertEqual(self.problems('<string name="a">a\\u00A0b\\nc\\@d\\?e</string>'), [])
        self.assertTrue(any('unknown escape' in p for p in self.problems('<string name="a">a\\qb</string>')))
        self.assertTrue(any('unicode' in p for p in self.problems('<string name="a">a\\u00Gb</string>')))

    def test_placeholders(self):
        self.assertEqual(self.problems('<string name="a">%1$s and %2$d, 100%%</string>'), [])
        self.assertEqual(self.problems('<string name="a">just %s</string>'), [])
        self.assertTrue(any('unnumbered' in p for p in self.problems('<string name="a">%s and %d</string>')))
        self.assertEqual(self.problems('<string name="a" formatted="false">%s and %d</string>'), [])
        self.assertEqual(self.problems('<string name="a" translatable="false">%s and %d</string>'), [])

    def test_duplicate_names(self):
        self.assertTrue(any('defined twice' in p for p in self.problems('<string name="a">x</string><string name="a">y</string>')))

    def test_missing_references_in_kotlin(self):
        bad = self.problems('<string name="a">x</string>',
                            'val s = R.string.a\nval t = R.string.gone\nval d = R.drawable.ic_mic\nval e = R.drawable.ic_nope\n'
                            'val f = android.R.string.ok // platform resource\n// R.string.commented')
        self.assertEqual(bad, ['main/kotlin/x/A.kt:2: R.string.gone does not exist',
                               'main/kotlin/x/A.kt:4: R.drawable.ic_nope does not exist'])

    def test_the_app_resources_pass(self):
        src = HERE.parent / 'app' / 'src'
        out = subprocess.run([sys.executable, '-B', str(HERE / 'check_android_resources.py'), str(src)],
                             capture_output=True, text=True)
        self.assertEqual(out.returncode, 0, out.stdout)


if __name__ == '__main__':
    unittest.main()
