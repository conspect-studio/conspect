#!/usr/bin/env bash
# Local plain-compile check of every Kotlin source set, before an emulator round (lead, run 51993534014).
# Same compiler as the Gradle build (kotlinc 2.4.20, gradle/libs.versions.toml) at its defaults: the build sets no
# extra Kotlin flags, so none are added here. main + debug compile as one module against the API 36 framework
# (android-all) and the declared libraries' class jars; test and androidTest compile as friends of that module, as
# Gradle does. R and BuildConfig are generated from res/ (ids only; values are not checked). Not compiled: nothing.
# Not checked here: resources and manifest (check_android_resources.py), lint, API 24 use (local_api24_check.sh).
# Exit 1 on any error; prints them.
set -uo pipefail
S=${ANDROID_SHIP_SCRATCH:?local tool dir with kotlinc, cp/*.jar and cp-ext/*.jar}
export JAVA_HOME=${JAVA_HOME:?}
W=${1:-$PWD}
T=$(mktemp -d) || exit 1
trap 'rm -rf "$T"' EXIT
CP="$(ls $S/cp/*.jar $S/cp-ext/*.jar | tr '\n' ':')"
python3 - "$W" "$T" <<'PY' || exit 1
import re, sys, pathlib
w, t = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
kinds = {}
for root in (w / 'main/res', w / 'debug/res'):
    if not root.exists(): continue
    for d in root.iterdir():
        kind = d.name.split('-')[0]
        for f in d.iterdir():
            if kind != 'values': kinds.setdefault(kind, set()).add(f.stem)
            txt = f.read_text(errors='replace') if f.suffix == '.xml' else ''
            kinds.setdefault('id', set()).update(re.findall(r'@\+id/([A-Za-z0-9_]+)', txt))
            if kind == 'values':
                kinds['id'].update(re.findall(r'<item\s+name="([^"]+)"\s+type="id"', txt))
                for k, n in re.findall(r'<(string|color|dimen|integer|bool|style|plurals|array|string-array|attr)\s+name="([^"]+)"', txt):
                    kinds.setdefault('array' if k == 'string-array' else k, set()).add(n.replace('.', '_'))
n, out = 0x7f000001, ['package studio.conspect.cast.tv', 'object R {']
for k in sorted(kinds):
    out.append(f'    object {k} {{')
    for name in sorted(kinds[k]): out.append(f'        const val {name} = {n}'); n += 1
    out.append('    }')
(t / 'R.kt').write_text('\n'.join(out + ['}']) + '\n')
(t / 'BuildConfig.kt').write_text('package studio.conspect.cast.tv\nobject BuildConfig { const val DEBUG = true; '
    'const val VERSION_NAME = "0"; const val VERSION_CODE = 1; const val APPLICATION_ID = "studio.conspect.cast.tv"; '
    'const val BUILD_TYPE = "debug" }\n')
PY
K=$S/kotlinc/kotlinc/bin/kotlinc
fail=0
run() { # name, log, args...
  local name=$1 log=$T/$1.log; shift
  if "$K" -nowarn -jvm-target 17 -module-name app_debug "$@" > "$log" 2>&1; then
    echo "compile $name: OK"
  else
    local status=$?
    echo "compile $name: compiler exited $status" >&2
    # Launcher and JVM failures need not contain a Kotlin diagnostic.
    sed "s|^.*/app/src/||; s/^/  /; 40q" "$log" >&2
    fail=1
  fi
}
run main -cp "$CP" -d "$T/main" "$W/main/kotlin" "$W/debug/kotlin" "$T/R.kt" "$T/BuildConfig.kt"
# The test sets need main's classes: after a main error they would only repeat it.
[ $fail = 0 ] || { echo "compile test, androidTest: skipped (main failed)"; exit 1; }
run test -Xfriend-paths="$T/main" -cp "$T/main:$CP" -d "$T/test" "$W/test/kotlin"
run androidTest -Xfriend-paths="$T/main" -cp "$T/main:$CP" -d "$T/androidTest" "$W/androidTest/kotlin"
exit $fail
