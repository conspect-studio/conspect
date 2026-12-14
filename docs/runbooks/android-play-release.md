# Android Play release (ADR-0115 slice 0)

The CI path that prepares `studio.conspect.cast.tv` for a future Google Play **internal**-track release (`qa`,
`tv:qa`), and the one-time Console bootstrap it depends on. CI currently performs unsigned read-only preparation only. The `sign` and `publish` jobs are unconditionally disabled
at job level, so they cannot enter `play-internal` or access Play secrets; no CI job has a credential to write the release ledger. Decision: [ADR-0115](../decisions/ADR-0115-conspect-android-app.md),
"Release decision" and "Browser bootstrap runbook".

## Resources

| Resource | Where | Notes |
|---|---|---|
| Upload keystore | 1Password `Aperim` / `Conspect Android Upload Keystore (ADR-0115, studio.conspect.cast.tv)` (id `xo5u3zzoqs4bydoignmw54un6u`) | Fields `keystore_base64`, `store_password` (= key password), `key_alias` (`upload`), `upload_cert_sha256`, `upload_cert_pem`. RSA 4096, PKCS12. Upload key only; Play App Signing holds the distinct distribution key. |
| Upload certificate SHA-256 | public | `24:D2:C3:CD:91:02:C0:2B:3E:EF:59:80:A0:55:6B:B0:C7:BE:96:38:25:48:9E:CE:0C:37:09:4A:77:56:1B:73` |
| GitHub environment `play-internal` | `conspect-studio/conspect` | Deployment policy: tags `android/v*` only, so pull-request jobs never see it. Secrets `PLAY_UPLOAD_KEYSTORE_B64`, `PLAY_UPLOAD_KEYSTORE_PASSWORD`, `PLAY_SERVICE_ACCOUNT_JSON` (**not yet set**, step 6). Variables `PLAY_UPLOAD_KEY_ALIAS`, `PLAY_UPLOAD_CERT_SHA256`. |
| Release ledger | branch `android-release-ledger`, `ledger/<package>/<versionCode>.json` | Existing rows are read by CI; current workflow writes nothing. Future reviewed tooling may write only after an isolated durable ledger credential is verified. |
| `BASE` | `clients/androidtv/release/version-base.txt` = `100000000` | Fixed forever after the first upload. |
| Workflow | `.github/workflows/android-release.yml` | Tag `android/vX.Y.Z` on main, or `gh workflow run android-release.yml --ref android/vMAJOR.MINOR.PATCH` (dispatch on the tag ref; there is no tag input). |
| Publisher | `clients/androidtv/release/play_release.py` | Play Developer API v3, standard library only. Tests: `python3 -m unittest discover -s clients/androidtv/release/tests`. |

## Release identity

`versionCode = 100000000 + MAJOR*1_000_000 + MINOR*1_000 + PATCH` from the tag `android/vMAJOR.MINOR.PATCH`
(`MINOR`, `PATCH` 0–999, ceiling 2,100,000,000). `check-tag` refuses a tag that is not on `main`, reuses a code,
or sits on a descendant of a higher-code tag. Untagged builds keep code 1 and can never reach Play.

```sh
python3 clients/androidtv/release/play_release.py version --tag android/v0.1.1   # {"versionCode": 100001001, ...}
```

## How a release runs

**Release writes are disabled.** CI currently performs unsigned read-only preparation only. The `sign` and `publish`
jobs have literal `if: false` job-level guards, so neither can enter `play-internal` or access Play secrets. No CI job
has a credential to write the ledger. Before enabling signing or publishing, move the ledger to an isolated store or
provision and verify an independently scoped credential that cannot write arbitrary repository branches.

1. Add `clients/androidtv/release/manifests/android-vX.Y.Z.json` (tracks `qa` and/or `tv:qa` only, status
   `completed`) on main. A tag without a manifest is a no-op: build and compare are conditional on the manifest.
2. Push a protected tag `android/vX.Y.Z` on that main commit.
3. With a manifest, the workflow builds the unsigned AAB on two clean runners and checks that both SHA-256 digests
   and native libraries match. It performs unsigned read-only preparation only.
4. The `sign` and `publish` jobs are job-level disabled (`if: false`), so neither can enter `play-internal` or access
   its secrets. CI cannot sign, publish, or write the ledger.
5. Re-running the same tag remains read-only: zero signing operations, uploads, edits, or ledger commits. Any future
   signing/publishing and ledger synchronization described in ADR-0115 is hypothetical until an isolated durable
   ledger credential and a further reviewed enabling change exist.

### Ledger and evidence safety contract

- `publish` and `seed-ledger` need `--ledger-sync` with the absolute path of the `ledger-sync.sh` beside
  `play_release.py`. Any other command is refused. `ledger-status` uses the same helper.
- `--ledger` is the `ledger/` directory of a dedicated checkout of `android-release-ledger` (branch checked out,
  remote `origin`, no symlink anywhere in the path). **Every ledger command resets that checkout to the remote and
  deletes all other files in it**, including ignored files and unpushed commits. Do not keep work there.
- The helper checks the checkout before every read and write, commits exactly one row, and accepts a push only
  when a new fetch shows the remote at that commit. A moved ledger or an unknown result stops the run. Run again.
- `--evidence` names a new file, outside the ledger checkout, in an existing directory with no symlink in its path.
  It is reserved before any ledger or Play write. A failed evidence write empties the file.
- A ledger write that does not verify leaves a `.<package>.<code>.untrusted` marker. Reads of that row are refused.
  The next `check` removes the marker and the unpushed bytes. CLI reads must match the verified commit.
- A directory cannot prove its own rows: POSIX has no lock or compare-and-swap that stops another writer. Trust is
  decided on the bytes read. The CLI accepts only bytes of the verified commit, and pushes only the bytes it wrote.
  A `Ledger` without that commit authority (library and tests) accepts only bytes that the same process wrote.
- Replacing a row needs Linux (`renameat2`); other systems refuse.
- `--dry-run` and `--verify` exclude each other.

These checks do not protect against another process that runs as the publisher's user during a command. Run the
publisher on a runner that no other job shares. The workflow runs each job on a GitHub-hosted runner, which is a
separate virtual machine for each job. Its `concurrency` group, with `cancel-in-progress: false`, lets only one
release run be active at a time and does not cancel that run for a newer one. Only one run waits: a newer run
cancels and replaces an older waiting run, so re-run that tag if it is still needed. The group does not cover a
publisher command that runs outside the workflow. These windows remain open:

- A file placed at a temporary row name or at the evidence name between the identity check and the unlink is removed.
- An evidence parent that moves into the ledger checkout and back between two checks is not detected. Any process can
  move or replace the evidence file after the command exits.
- A bind mount of a checkout subdirectory hides it from the evidence location check.
- `git` resolves paths inside the checkout itself. A change there while the helper runs is outside these checks.
- A row can be replaced on disk at any time, also after a write succeeds. It is refused at the next read or push.
  A process that can rewrite `.git` in the checkout, or the memory of the publisher, can defeat this.

Roll back the publisher by disabling the workflow (`gh workflow disable android-release.yml`). A bad build is
fixed by a higher code; never re-use a code.

## Rotation

Upload key: generate a new PKCS12, request an upload-key reset in Play Console → App integrity, update the
1Password item fields and the two `play-internal` secrets plus `PLAY_UPLOAD_CERT_SHA256`. Service-account key:
create a new key, update 1Password and `PLAY_SERVICE_ACCOUNT_JSON`, delete the old key.

## Bootstrap state (2026-12-01)

| Step (ADR runbook) | State |
|---|---|
| Upload key, 1Password item, `play-internal` secrets, ledger branch | provisioned, but unused while release writes are disabled |
| 1. Console account facts | **blocked: Google login.** The headless browser has no session for `troy@aperim.com`; `https://play.google.com/console/u/0/developers` redirects to the public `https://google.play/business/`. |
| 2. Find or create `studio.conspect.cast.tv` | pending (needs step 1) |
| 3. Store listing, TV form factor opt-in | pending; needs store copy, graphics, legal/contact input |
| 4. App content declarations | pending; legal attestations are human decisions |
| 5. App signing enrolment, upload cert, bootstrap AAB `android/v0.1.0` in Internal testing, `seed-ledger` | pending |
| 6. GCP project, Play Developer API, service account, Play user invite, `PLAY_SERVICE_ACCOUNT_JSON` | pending. `https://console.cloud.google.com/` needs the same login; no Google Cloud credential in 1Password can create service accounts (the `aperim-fs` keys have IAM disabled). |

### Remaining browser steps, in order

1. Sign in as `troy@aperim.com` in a browser profile the agent can drive (persistent Chromium `userDataDir`
   or exported cookies), then record **Developer account → Account details**: account type, developer ID,
   creation date vs 2023-11-13, verification status and the production-access banner.
2. **All apps**: search `studio.conspect.cast.tv`. Reuse if present; otherwise **Create app** (“Conspect”,
   app, free, declarations). Owned elsewhere → transfer blocker.
3. **Grow users → Store presence → Main store listing**: copy, icon, feature graphic, phone/tablet and TV
   screenshots, TV banner, contacts. **Setup → Advanced settings → Form factors**: opt in to Android TV.
4. **Policy and programs → App content**: privacy policy, app access, ads, target audience, content rating,
   data safety.
5. Build the bootstrap AAB locally from tag `android/v0.1.0` (code `100001000`) and sign it with
   `release/sign-aab.sh`. In **Test and release → App integrity** enrol in Play App Signing (Google-generated
   key) and register `upload_cert_pem`. Under **Testing → Internal testing** (phone, then the TV form factor)
   create a release with that AAB, add a tester list, roll out. Read back both tracks and record “same code
   accepted” or stop. Then:

   ```sh
   python3 clients/androidtv/release/play_release.py seed-ledger --ledger <ledger checkout>/ledger \
     --ledger-sync "$PWD/clients/androidtv/release/ledger-sync.sh" \
     --package studio.conspect.cast.tv --tag android/v0.1.0 --sha256 <signed aab sha256> \
     --unsigned-sha256 <unsigned sha256> --signer-sha256 24:D2:...:1B:73 --tracks qa,tv:qa \
     --console-state "<observed state>" --tv-same-code accepted
   ```

   `seed-ledger` commits and pushes the row to `android-release-ledger`.
6. **Google Cloud Console**: choose the release project, enable **Google Play Android Developer API**,
   create service account `conspect-play-publisher`, create a JSON key, store it in 1Password `Aperim` /
   `Conspect Play Developer API Service Account` field `credentials_json`, then
   `op read ... | gh secret set PLAY_SERVICE_ACCOUNT_JSON -R conspect-studio/conspect --env play-internal`.
   In **Play Console → Users and permissions → Invite new users** add the service-account email, app access
   only to this package, testing-track release and read permissions; no production, admin or finance. Validate:
   `PLAY_SERVICE_ACCOUNT_FILE=<file> python3 clients/androidtv/release/play_release.py inventory --package studio.conspect.cast.tv`
   (read-only, disposable edit deleted).
Tip for step 5: tag `android/v0.1.0` has a bootstrap manifest, so the workflow performs an unsigned, read-only build and artifact comparison only; it does not sign or publish. A tag without a manifest runs the tag check and then no-ops without building or comparing artifacts. There is no signed artifact to upload automatically. A future enabling change may add that behavior only after the isolated durable ledger credential is provisioned and reviewed.

7. After that credential and reviewed enabling change are in place, merge the `android-v0.1.1` manifest (already in the repo), tag `android/v0.1.1` on main, and validate the then-enabled workflow's publication and idempotent re-run behavior. Until the prerequisite is met, keep runs read-only and do not expect a Play install.
