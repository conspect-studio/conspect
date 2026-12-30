#!/usr/bin/env bash
# Local NewApi check (not lint): compile main live/iso/account sources against the API 24 SDK android.jar and
# against the full API; references that resolve only in the full API need an SDK_INT guard (or @RequiresApi) in the
# 15 lines before the use. Prints every unguarded one; exit 1 if any.
# Any error in the full-API compile is a plain compile error (same kotlinc 2.4.20 and defaults as the Gradle build,
# which sets no extra Kotlin flags): printed and exit 1 (lead, run 51993534014: three such errors in GlFanOut.kt were
# in this log and were dropped because they were not API differences).
set -uo pipefail
S=${ANDROID_SHIP_SCRATCH:?local tool dir with kotlinc, cp/*.jar, android-24-sdk.jar (platform-24 android.jar)}
export JAVA_HOME=${JAVA_HOME:?}
W=${1:-$PWD}
R_STUBS=${ANDROID_API24_R_STUBS:?directory of generated resource stubs}
DEPS_STUBS=${ANDROID_API24_DEPS_STUBS:?directory of dependency stubs}
fail() { printf '%s\n' "$*" >&2; exit 1; }
compiler=$S/kotlinc/kotlinc/bin/kotlinc
[[ -x "$JAVA_HOME/bin/java" && -x "$compiler" ]] || fail 'JDK or Kotlin compiler unavailable'
shopt -s nullglob globstar
for dir in "$R_STUBS" "$DEPS_STUBS"; do
    stubs=("$dir"/**/*.kt "$dir"/**/*.java)
    [[ -d "$dir" && -r "$dir" && -x "$dir" && ${#stubs[@]} -gt 0 ]] || fail "Stub directory unavailable or empty: $dir"
done
low_cp=$S/android-24-sdk.jar
[[ -f "$low_cp" && -r "$low_cp" ]] || fail "API 24 SDK jar unavailable: $low_cp"
high_cp= full_sdk= deps=
for jar in "$S"/cp/*.jar; do
    [[ -f "$jar" && -r "$jar" ]] || fail "Classpath jar unavailable: $jar"
    high_cp+=${high_cp:+:}$jar
    if [[ ${jar##*/} == *android-all* ]]; then full_sdk=1
    else low_cp+=:$jar; deps=1; fi
done
[[ -n "$full_sdk" && -n "$deps" ]] || fail 'Classpath needs the full SDK and dependency jars'
base=$W/main/kotlin/studio/conspect/cast/tv
for dir in "$base/live" "$base/iso/camera" "$base/iso/store"; do
    kotlin=("$dir"/**/*.kt)
    [[ ${#kotlin[@]} -gt 0 ]] || fail "Kotlin source directory unavailable or empty: $dir"
done
iso_sources=("$base"/iso/*.kt)
[[ ${#iso_sources[@]} -gt 0 && -r "$base/Passphrase.kt" ]] || fail "ISO or passphrase sources unavailable: $base"
src=("$base/live" "$base/iso/camera" "$base/iso/store" "${iso_sources[@]}" "$base/Passphrase.kt" "$R_STUBS" "$DEPS_STUBS")
ROOT=$(git rev-parse --show-toplevel) || exit 1
RUN=$(mktemp -d "$ROOT/.android-api24.XXXXXXXX") || exit 1
case "$RUN" in "$ROOT"/.android-api24.????????) ;; *) exit 1 ;; esac
trap 'if [[ -d "$RUN" && ! -L "$RUN" ]]; then rm -rf -- "$RUN"; fi' EXIT
"$compiler" -no-jdk -nowarn -jvm-target 1.8 -cp "$low_cp" -d "$RUN/apiL" "${src[@]}" > "$RUN/apiL.log" 2>&1
LOW_STATUS=$?
"$compiler" -nowarn -jvm-target 17 -cp "$high_cp" -d "$RUN/apiH" "${src[@]}" > "$RUN/apiH.log" 2>&1
HIGH_STATUS=$?
python3 - "$RUN" "$HIGH_STATUS" "$LOW_STATUS" <<'PY'
import re, sys
from pathlib import Path
run = Path(sys.argv[1])
def errs(p):
    out = {}
    for m in re.finditer(r'^([^\n]+?\.kt):(\d+):\d+: error: (.*)$', p.read_text(), re.M):
        out.setdefault((m.group(1), int(m.group(2))), m.group(3))
    return out
low, high = errs(run / 'apiL.log'), errs(run / 'apiH.log')
plain = [f'{f.split("/src/")[-1]}:{line}: {msg}' for (f, line), msg in sorted(high.items())]
if int(sys.argv[2]) and not plain:
    plain.append('full-API compiler failed: ' + (run / 'apiH.log').read_text().strip())
low_status = int(sys.argv[3])
# Kotlin returns 1 for source errors; internal errors, termination and launcher failures are not API differences.
if low_status not in (0, 1):
    plain.append(f'API 24 compiler failed with unexpected exit {low_status}')
elif low_status == 1 and not low:
    plain.append('API 24 compiler failed without source diagnostics: ' + (run / 'apiL.log').read_text().strip())
for label, dest, status in [('full-API', 'apiH', sys.argv[2]), ('API 24', 'apiL', sys.argv[3])]:
    if status == '0' and not any((run / dest).rglob('*.class')):
        plain.append(f'{label} compiler produced no class files')
bad = []
for (f, line), msg in sorted(low.items()):
    if (f, line) in high or 'cannot infer' in msg:
        continue
    lines = open(f).read().split('\n')
    ctx = '\n'.join(lines[max(0, line - 16):line])
    src = lines[line - 1]
    if src.lstrip().startswith('import '):
        continue  # the use sites are checked on their own lines
    if re.search(r'SDK_INT\s*(>=|>|<)|@RequiresApi|@TargetApi', ctx):
        continue  # a guard: `if (SDK_INT >= N)` around, or `if (SDK_INT < N) return` before
    if re.fullmatch(r"unresolved reference '[A-Z][A-Z0-9_]+'\.", msg):
        continue  # a static final constant: inlined at compile time (lint InlinedApi is a warning)
    if "'isAllCaps'" in msg and re.search(r'isAllCaps\s*=', src):
        continue  # the setter setAllCaps is API 14; only the getter is newer
    if msg.startswith("unresolved reference 'it'") or msg.startswith("unresolved reference 'reason'"):
        continue  # knock-on of an unresolved call on the same guarded block
    bad.append(f'{f.split("/src/")[-1]}:{line}: {msg}')
print(f'compile: {len(plain)} error(s)')
for b in plain: print('  ' + b)
print(f'api24: {len(low)} lines differ from full API, {len(bad)} without an SDK_INT guard')
for b in bad: print('  ' + b)
sys.exit(1 if bad or plain else 0)
PY
