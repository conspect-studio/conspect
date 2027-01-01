#!/usr/bin/env python3
"""Resource mistakes aapt2 rejects (or silently mangles), checked without the Android SDK.

Run 51887119310 never built: two strings had an unescaped apostrophe and mergeDebugResources failed after 13 minutes
of runner time. This catches that class before a push:
  - an apostrophe outside a double-quoted span that has no backslash (aapt2: build error);
  - a bare double quote not wrapping the whole text (aapt2 strips it: the text shown loses it);
  - a backslash escape aapt2 does not know, or a \\u not followed by four hex digits (aapt2: build error);
  - more than one unnumbered % placeholder in a formatted, translatable string (aapt2: build error);
  - a resource name defined twice in the same type (aapt2: build error);
  - R.string / R.drawable references in Kotlin with no such resource (compile error the local Kotlin rig stubs away).

Usage: check_android_resources.py <app/src>   (exit 1 and one line per problem)
"""
from __future__ import annotations

import pathlib
import re
import sys
import xml.etree.ElementTree as ET

ESCAPES = set('\'"\\nt@?#')
UNNUMBERED = re.compile(r'%(?!\d+\$)[-#+ 0,(]*\d*(?:\.\d+)?[a-zA-Z]')


def text_problems(text: str) -> list[str]:
    """Problems in one string's text after XML decoding (the form aapt2 sees)."""
    out = []
    quoted = False
    body = text.strip()
    wrapped = len(body) >= 2 and body[0] == '"' and body[-1] == '"' and '"' not in body[1:-1].replace('\\"', '')
    i = 0
    while i < len(text):
        c = text[i]
        if c == '\\':
            nxt = text[i + 1] if i + 1 < len(text) else ''
            if nxt == 'u':
                if not re.fullmatch(r'[0-9a-fA-F]{4}', text[i + 2:i + 6]):
                    out.append(f'bad unicode escape {text[i:i + 6]!r}')
                i += 6
                continue
            if nxt not in ESCAPES:
                out.append(f'unknown escape {text[i:i + 2]!r}')
            i += 2
            continue
        if c == '"':
            quoted = not quoted
            # A pair wrapping the whole text is aapt2's quoting (keeps spaces and apostrophes); any other quote is
            # removed from what is shown.
            if not wrapped:
                out.append('bare double quote (aapt2 drops it; write \\")')
        elif c == "'" and not quoted:
            out.append("unescaped apostrophe (write \\')")
        i += 1
    return out


def placeholder_problems(text: str) -> list[str]:
    bare = UNNUMBERED.findall(text.replace('%%', ''))
    return [f'{len(bare)} unnumbered placeholders {bare} (number them %1$s, %2$s)'] if len(bare) > 1 else []


def check(src: pathlib.Path) -> list[str]:
    problems: list[str] = []
    defined: dict[str, set[str]] = {'string': set(), 'drawable': set()}
    for res in sorted(src.glob('*/res')):
        for d in sorted(res.glob('drawable*')):
            defined['drawable'] |= {p.name.split('.')[0] for p in d.iterdir() if p.is_file()}
        for values in sorted(res.glob('values*')):
            seen: dict[tuple[str, str], str] = {}
            for f in sorted(values.glob('*.xml')):
                rel = f.relative_to(src)
                try:
                    root = ET.parse(f).getroot()
                except ET.ParseError as e:
                    problems.append(f'{rel}: XML does not parse: {e}')
                    continue
                for el in root:
                    name = el.get('name')
                    if name is None:
                        continue
                    kind = 'id' if el.tag == 'item' and el.get('type') == 'id' else el.tag
                    if kind == 'item' and el.get('type'):
                        kind = el.get('type')
                    key = (kind, name)
                    if key in seen:
                        problems.append(f'{rel}: {kind} {name!r} defined twice (also in {seen[key]})')
                    seen[key] = str(rel)
                    if el.tag == 'drawable':
                        defined['drawable'].add(name)
                    if el.tag not in ('string', 'plurals', 'string-array'):
                        continue
                    if el.tag == 'string':
                        defined['string'].add(name)
                    texts = [''.join(el.itertext())] if el.tag == 'string' else [''.join(i.itertext()) for i in el.findall('item')]
                    for t in texts:
                        for p in text_problems(t):
                            problems.append(f'{rel}: {el.tag} {name!r}: {p}')
                        if el.get('formatted') != 'false' and el.get('translatable') != 'false':
                            for p in placeholder_problems(t):
                                problems.append(f'{rel}: {el.tag} {name!r}: {p}')
    ref = re.compile(r'(?<![\w.])R\.(string|drawable)\.([A-Za-z0-9_]+)')
    for kt in sorted(src.glob('*/kotlin/**/*.kt')):
        for n, line in enumerate(kt.read_text(encoding='utf-8').split('\n'), 1):
            code = line.split('//', 1)[0]
            for kind, name in ref.findall(code):
                if name not in defined[kind]:
                    problems.append(f'{kt.relative_to(src)}:{n}: R.{kind}.{name} does not exist')
    return problems


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 2
    problems = check(pathlib.Path(argv[1]))
    for p in problems:
        print(p)
    print(f'android resources: {len(problems)} problem(s)')
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
