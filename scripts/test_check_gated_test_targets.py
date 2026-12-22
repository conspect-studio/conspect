"""Tests for the gated-test-target guard: each builds a tiny repository."""
import importlib.util
import pathlib
import tempfile
import textwrap
import unittest

spec = importlib.util.spec_from_file_location(
    'gated_targets', pathlib.Path(__file__).resolve().parent / 'check-gated-test-targets.py')
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

GATED = '#![cfg(feature = "net")]\n#[test]\nfn works() {}\n'


class GatedTargets(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.write('crates/a/Cargo.toml', """
            [package]
            name = "a"
            [features]
            default = []
            net = []
            all-net = ["net"]
            gpu = []
            """)
        self.write('crates/a/tests/wire.rs', GATED)
        self.write(guard.ALLOWLIST, '')

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(textwrap.dedent(text))

    def problems(self, run, matrix=''):
        body = textwrap.indent(textwrap.dedent(run).strip(), ' ' * 10)
        self.write('.github/workflows/ci.yml',
                   f'jobs:\n  t:\n{matrix}    steps:\n      - run: |\n{body}\n')
        return guard.check(self.root)[0]

    def assert_runs(self, run, **kwargs):
        self.assertEqual(self.problems(run, **kwargs), [])

    def assert_unrun(self, run, **kwargs):
        self.assertEqual([line.split(':')[0] for line in self.problems(run, **kwargs)], ['a/wire'])

    def test_a_workspace_run_without_the_feature_does_not_count(self):
        self.assert_unrun('cargo test --workspace')

    def test_a_crate_run_with_the_feature_counts(self):
        for command in ('cargo test -p a --features net', 'cargo test --package=a --features=gpu,net',
                        'cargo test -p a -F "gpu net"', 'cargo test -p a -p b --features a/net,b/x',
                        'cargo test \\\n  -p a \\\n  --features net 2>&1 | tee log',
                        'cargo test -p a --features net --test wire -- --test-threads=1'):
            with self.subTest(command):
                self.assert_runs(command)

    def test_a_feature_that_enables_the_gate_counts(self):
        self.assert_runs('cargo test -p a --features all-net')

    def test_near_misses_do_not_count(self):
        for command in ('cargo test -p b --features net', 'cargo test -p a --features gpu',
                        'cargo test -p a --test wire', 'cargo test -p a --features net --lib',
                        'cargo test -p a --features net --test other', 'cargo test -p a --features b/net',
                        'cargo clippy -p a --features net', '# cargo test -p a --features net',
                        'cargo test -p a -- --features net'):
            with self.subTest(command):
                self.assert_unrun(command)

    def test_matrix_rows_are_expanded(self):
        matrix = ('    strategy:\n      matrix:\n        include:\n'
                  '          - {crate: a, feature: gpu}\n          - {crate: %s, feature: net}\n')
        command = 'cargo test -p ${{ matrix.crate }} --features ${{ matrix.feature }}'
        self.assert_runs(command, matrix=matrix % 'a')
        self.assert_unrun(command, matrix=matrix % 'b')

    def test_every_part_of_a_compound_gate_is_needed(self):
        self.write('crates/a/tests/wire.rs',
                   '#![cfg(all(\n    unix,\n    feature = "net",\n    any(feature = "gpu", feature = "tpu")\n))]\n'
                   '#[tokio::test]\nasync fn works() {}\n')
        self.assert_unrun('cargo test -p a --features net')
        self.assert_runs('cargo test -p a --features net,gpu')

    def test_required_features_are_a_gate(self):
        self.write('crates/a/tests/wire.rs', '#[test]\nfn works() {}\n')
        self.assert_runs('cargo test --workspace')
        manifest = self.root / 'crates/a/Cargo.toml'
        manifest.write_text(manifest.read_text() + '[[test]]\nname = "wire"\nrequired-features = ["net"]\n')
        self.assert_unrun('cargo test --workspace')

    def test_a_target_whose_tests_are_all_ignored_is_unrun_unless_asked_for(self):
        ignored = '#[test]\n#[ignore = "needs a device"]\nfn live() {}\n'
        self.write('crates/a/tests/wire.rs', '#![cfg(feature = "net")]\n' + ignored)
        self.assert_unrun('cargo test -p a --features net')
        self.assert_runs('cargo test -p a --features net --test wire -- --ignored')
        self.write('crates/a/tests/wire.rs', GATED + ignored)
        self.assert_runs('cargo test -p a --features net')

    def test_targets_that_need_no_opt_in_are_ignored(self):
        for gate in ('not(feature = "net")', 'target_os = "linux"', 'any(feature = "net", not(feature = "net"))'):
            with self.subTest(gate):
                self.write('crates/a/tests/wire.rs', f'#![cfg({gate})]\n#[test]\nfn works() {{}}\n')
                self.assert_runs('cargo test --workspace')

    def test_an_exemption_needs_a_reason_and_goes_stale(self):
        self.write(guard.ALLOWLIST, '# why\na/wire needs a device\n')
        self.assert_runs('cargo test --workspace')
        self.assertIn('a workflow runs it now', self.problems('cargo test -p a --features net')[0])
        self.write(guard.ALLOWLIST, 'a/wire\n')
        self.assertIn('without a reason', self.problems('cargo test --workspace')[0])
        self.write(guard.ALLOWLIST, 'a/wire needs a device\na/gone removed long ago\n')
        self.assertIn('a/gone: listed, but not', self.problems('cargo test --workspace')[0])


if __name__ == '__main__':
    unittest.main()
