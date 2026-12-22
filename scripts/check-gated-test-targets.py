#!/usr/bin/env python3
"""Fail when a feature-gated integration test target runs in no workflow (#1017).

`cargo test` compiles such a file to nothing without its feature and still passes,
so a target nobody runs looks exactly like one that passes. This reads every
`cargo test` command in the workflows (expanding `matrix.include`), works out the
features it enables, and requires each gated target either to be reached by one of
them or to be listed, with a reason, in scripts/gated-test-targets.txt. A listed
target that now runs, or no longer exists, also fails.

Limits: it reads commands, not results. One `#[ignore]` among other tests (a
target whose tests are all ignored does count as unrun), `--skip`, name
filters, `cfg` inside a file, a test that returns early for want of a device, and
steps skipped at run time are not seen. Unknown forms (a matrix built from lists,
`--all-features`) count as not running the target, so they fail rather than hide.
"""
import itertools
import pathlib
import re
import shlex
import sys
import tomllib

import yaml

ALLOWLIST = 'scripts/gated-test-targets.txt'


class Crate:
    def __init__(self, manifest):
        config = tomllib.loads(manifest.read_text())
        self.name, self.features = config['package']['name'], config.get('features', {})
        self.targets, self.ignored = {}, set()
        required = {test.get('name'): test.get('required-features', []) for test in config.get('test', [])}
        for source in sorted((manifest.parent / 'tests').glob('*.rs')):
            text = source.read_text()
            tests = len(re.findall(r'^\s*#\[(?:\w+::)?test\b', text, re.MULTILINE))
            if not tests and 'proptest!' not in text:
                continue
            if tests and len(re.findall(r'^\s*#\[ignore\b', text, re.MULTILINE)) >= tests:
                self.ignored.add(source.stem)
            gates = [gate for gate in re.findall(r'^#!\[cfg\((.*?)\)\]\s*$', text, re.MULTILINE | re.DOTALL)]
            gates += [f'feature = "{name}"' for name in required.get(source.stem, [])]
            self.targets[source.stem] = gates

    def closure(self, names):
        """Every feature of this crate that `names` switch on, directly or not."""
        enabled, queue = set(), list(names)
        while queue:
            name = queue.pop()
            if name in self.features and name not in enabled:
                enabled.add(name)
                queue += self.features[name]
        return enabled


def satisfied(gate, features):
    """Evaluate a cfg expression; platform predicates count as true, since some
    runner has them and this check is about features."""
    tokens = re.findall(r'"[^"]*"|\w+|[(),=]', gate)

    def parse(at):
        name = tokens[at]
        if tokens[at + 1:at + 2] == ['(']:
            values, at = [], at + 2
            while tokens[at] != ')':
                value, at = parse(at)
                values.append(value)
                at += tokens[at] == ','
            known = [value for value in values if value is not None]
            if name == 'not':
                return (None if not known else not known[0]), at + 1
            return (all(known) if name == 'all' else (any(known) if len(known) == len(values) else True)), at + 1
        if tokens[at + 1:at + 2] == ['=']:
            return (tokens[at + 2].strip('"') in features if name == 'feature' else None), at + 3
        return None, at + 1

    return parse(0)[0] is not False


def commands(root):
    """What each `cargo test` command in the workflows selects; see parse_command."""
    for workflow in sorted((root / '.github/workflows').glob('*.yml')):
        for job in (yaml.safe_load(workflow.read_text()).get('jobs') or {}).values():
            matrix = (job.get('strategy') or {}).get('matrix')
            rows = (matrix.get('include') if isinstance(matrix, dict) else None) or [{}]
            for step, row in itertools.product(job.get('steps') or [], rows):
                script = re.sub(r'\$\{\{\s*matrix\.([\w-]+)\s*\}\}', lambda m: str(row.get(m[1], '')), step.get('run') or '')
                script = '\n'.join(line for line in script.replace('\\\n', ' ').splitlines()
                                   if not line.lstrip().startswith('#'))
                for line in re.findall(r'\bcargo test\b[^\n|;&]*', script):
                    yield parse_command(line)


def parse_command(line):
    """(packages, features, workspace, named targets, all targets?, runs ignored tests?)"""
    words = shlex.split(line, posix=True)[2:]
    ignored = '--ignored' in words or '--include-ignored' in words
    words = words[:words.index('--')] if '--' in words else words
    packages, features, named, narrowed, skip = [], [], [], False, False
    if '--no-default-features' not in words:
        features.append('default')
    for word, value in itertools.zip_longest(words, words[1:]):
        if skip:
            skip = False
            continue
        flag, _, inline = word.partition('=')
        if flag in ('-p', '--package', '-F', '--features', '--test'):
            skip = not inline
            argument = inline or value or ''
            if flag == '--test':
                named.append(argument)
            else:
                (packages if flag in ('-p', '--package') else features).extend(re.split(r'[ ,]+', argument))
        elif flag in ('--lib', '--bins', '--bin', '--example', '--examples', '--doc', '--manifest-path'):
            narrowed = True
    return packages, features, '--workspace' in words, named, not named and not narrowed, ignored


def reached(crates, root):
    found = set()
    for packages, features, workspace, named, everything, ignored in commands(root):
        for crate in crates:
            if not (workspace or crate.name in packages):
                continue
            asked = [feature.split('/', 1)[1] if '/' in feature else feature for feature in features
                     if '/' not in feature or feature.split('/', 1)[0] == crate.name]
            enabled = crate.closure(asked)
            for target, gates in crate.targets.items():
                if (everything or target in named) and (ignored or target not in crate.ignored) and all(satisfied(gate, enabled) for gate in gates):
                    found.add(f'{crate.name}/{target}')
    return found


def allowlist(root):
    listed, problems = set(), []
    for line in (root / ALLOWLIST).read_text().splitlines():
        if line.strip() and not line.startswith('#'):
            target, _, reason = line.partition(' ')
            listed.add(target)
            if not reason.strip():
                problems.append(f'{target}: listed without a reason')
    return listed, problems


def check(root):
    crates = [Crate(manifest) for manifest in sorted(root.glob('crates/*/Cargo.toml'))]
    gated = {f'{crate.name}/{target}' for crate in crates for target, gates in crate.targets.items()
             if not all(satisfied(gate, crate.closure(['default'])) for gate in gates)}
    runs = reached(crates, root)
    listed, problems = allowlist(root)
    problems += [f'{target}: no workflow runs it with its features. Add it to a CI step, or list it with a '
                 f'reason in {ALLOWLIST}' for target in sorted(gated - runs - listed)]
    problems += [f'{target}: a workflow runs it now; remove it from {ALLOWLIST}' for target in sorted(listed & runs)]
    problems += [f'{target}: listed, but not a feature-gated test target' for target in sorted(listed - gated)]
    return problems, len(gated), len(gated & runs)


if __name__ == '__main__':
    found, total, run = check(pathlib.Path(__file__).resolve().parent.parent)
    print(*found, sep='\n')
    print(f'{total} feature-gated test targets: {run} run in CI; {len(found)} problems')
    sys.exit(bool(found))
