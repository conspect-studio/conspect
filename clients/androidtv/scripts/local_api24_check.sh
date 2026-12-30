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
OTHER=$(ls $S/cp/*.jar | grep -v android-all | tr '\n' ':')
SRC="$W/main/kotlin/studio/conspect/cast/tv/live $W/main/kotlin/studio/conspect/cast/tv/iso/camera $W/main/kotlin/studio/conspect/cast/tv/iso/store $(ls $W/main/kotlin/studio/conspect/cast/tv/iso/*.kt) $W/main/kotlin/studio/conspect/cast/tv/Passphrase.kt /tmp/rstub /tmp/stubs3"
ROOT=$(git rev-parse --show-toplevel) || exit 1
RUN=$(mktemp -d "$ROOT/.android-api24.XXXXXXXX") || exit 1
case "$RUN" in "$ROOT"/.android-api24.????????) ;; *) exit 1 ;; esac
trap 'if [[ -d "$RUN" && ! -L "$RUN" ]]; then rm -rf -- "$RUN"; fi' EXIT
"$S/kotlinc/kotlinc/bin/kotlinc" -no-jdk -nowarn -jvm-target 1.8 -cp "$S/android-24-sdk.jar:$OTHER" -d "$RUN/apiL" $SRC > "$RUN/apiL.log" 2>&1
"$S/kotlinc/kotlinc/bin/kotlinc" -nowarn -jvm-target 17 -cp "$(ls $S/cp/*.jar | tr '\n' ':')" -d "$RUN/apiH" $SRC > "$RUN/apiH.log" 2>&1
HIGH_STATUS=$?
python3 - "$RUN" "$HIGH_STATUS" <<'PY'
import re, sys
from pathlib import Path
run = Path(sys.argv[1])
def errs(p):
    out = {}
    for m in re.finditer(r'^(\S+?\.kt):(\d+):\d+: error: (.*)$', open(p).read(), re.M):
        out.setdefault((m.group(1), int(m.group(2))), m.group(3))
    return out
low, high = errs(run / 'apiL.log'), errs(run / 'apiH.log')
plain = [f'{f.split("/src/")[-1]}:{line}: {msg}' for (f, line), msg in sorted(high.items())]
if int(sys.argv[2]) and not plain:
    plain.append('full-API compiler failed: ' + (run / 'apiH.log').read_text().strip())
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
print(f'compile: {len(plain)} error(s) against the full API')
for b in plain: print('  ' + b)
print(f'api24: {len(low)} lines differ from full API, {len(bad)} without an SDK_INT guard')
for b in bad: print('  ' + b)
sys.exit(1 if bad or plain else 0)
PY
