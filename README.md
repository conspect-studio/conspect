# Android release ledger (ADR-0115)

Durable record written only by `.github/workflows/android-release.yml` and by the bootstrap `seed-ledger`
step. One JSON row per `ledger/<package>/<versionCode>.json`. Never edit a committed row by hand: a code is
bound to one tag, one unsigned digest and one signed digest forever. The publisher refuses to write to Play
until the verified bootstrap row (runbook step 5) exists here.
