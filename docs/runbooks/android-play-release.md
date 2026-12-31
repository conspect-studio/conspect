# Android Play release (ADR-0115 slice 0)

The CI path that prepares `studio.conspect.cast.tv` for a future Google Play **internal**-track release (`qa`,
`tv:qa`), and the one-time Console bootstrap it depends on. CI currently performs unsigned read-only preparation only. The `sign` and `publish` jobs are unconditionally disabled
at job level, so they cannot enter `play-internal` or access Play secrets; no CI job has a credential to write the release ledger. Decision: [ADR-0115](../decisions/ADR-0115-conspect-android-app.md),
"Release decision" and "Browser bootstrap runbook".

Before a first user release, require [physical ISO and concurrent sharing qualification](../operations/android-iso-qualification.md)
for #860. Unsigned preparation and internal testing do not establish device support.

## Resources

| Resource | Where | Notes |
|---|---|---|
| Upload keystore | 1Password `Aperim` / `Conspect Android Upload Keystore (ADR-0115, studio.conspect.cast.tv)` (id `xo5u3zzoqs4bydoignmw54un6u`) | Fields `keystore_base64`, `store_password` (= key password), `key_alias` (`upload`), `upload_cert_sha256`, `upload_cert_pem`. RSA 4096, PKCS12. Upload key only; Play App Signing holds the distinct distribution key. |
| Upload certificate SHA-256 | public | `24:D2:C3:CD:91:02:C0:2B:3E:EF:59:80:A0:55:6B:B0:C7:BE:96:38:25:48:9E:CE:0C:37:09:4A:77:56:1B:73` |
| GitHub environment `play-internal` | `conspect-studio/conspect` | Deployment policy: tags `android/v*` only, so pull-request jobs never see it. Secrets `PLAY_UPLOAD_KEYSTORE_B64`, `PLAY_UPLOAD_KEYSTORE_PASSWORD`, `PLAY_SERVICE_ACCOUNT_JSON` (**not yet set**, step 6). Variables `PLAY_UPLOAD_KEY_ALIAS`, `PLAY_UPLOAD_CERT_SHA256`. |
| Release ledger | repository `conspect-studio/conspect-android-ledger` (**not yet created**), branch `android-release-ledger`, `ledger/<package>/<versionCode>.json` | Pinned in `clients/androidtv/release/ledger-remote.txt`. No enabled CI job reads or writes it. See [Ledger repository](#ledger-repository). |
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
has a credential to write the ledger. Before enabling signing or publishing, provision and verify the
[ledger repository](#ledger-repository) with an isolated write credential and a dedicated publisher runner.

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

- Verify [ruleset 30188435](https://github.com/conspect-studio/conspect/rules/30188435) before a tagged release.
  It blocks updates and deletions for `refs/tags/android/v*`. It does not restrict creation or require signed tags.
  `check-tag` validates the tag name and ancestry, not the signer's identity. Do not treat either check as approval
  to enable the disabled signing or publication jobs.
- `publish` and `seed-ledger` need `--ledger-sync` with the absolute path of the `ledger-sync.sh` beside
  `play_release.py`. Any other command is refused. `ledger-status` uses the same helper.
- `--ledger` is the `ledger/` directory of a dedicated checkout of the ledger repository (`android-release-ledger`
  checked out, remote `origin`, no symlink anywhere in the path). **Every ledger command resets that checkout to the remote and
  deletes all other files in it**, including ignored files and unpushed commits. Do not keep work there.
- `origin` must fetch from and push to exactly the one URL in `ledger-remote.txt`, after `insteadOf` and
  `pushInsteadOf` rewrites. Any other remote, a second URL or an unreadable pin stops the run before any reset,
  read or push. There is no option or environment variable that changes the pin, and no fallback to the source
  repository.
- The helper checks the checkout before every read and write, commits exactly one row, and accepts a push only
   when a new fetch shows the remote at that commit. A moved ledger or an unknown result stops the run. Run again.
- A ledger push retry is not a Play upload retry. If Play does not list a bundle for the recorded code, the publisher
  refuses to upload a differently signed bundle and preserves the ledger digest. If Play later lists the recorded
  bundle, a retry with the same unsigned build can adopt it without uploading again. If Play lists a different
  signed digest, stop even if it matches the local retry artifact. With a ledger row, only the recorded signed digest
  qualifies for live-track recovery or edit-based adoption. Without a row, Play must match the local signed bundle.
  A retry with the original signed bundle retains the recorded unsigned digest even without `--unsigned-sha256`.
  Preserve the original signed
  artifact and reconcile the Play version code and digest against the authoritative ledger before retrying.
  Do not edit the ledger row to force a match. Signing and publishing remain disabled.
- `--evidence` names a new file, outside the ledger checkout, in an existing directory with no symlink in its path.
  It is reserved before any ledger or Play write. A failed evidence write empties the file.
  If Play commits but the final ledger write raises an exception, the CLI exits refused and reports
  `play-committed-ledger-unconfirmed` on stdout and in the reserved evidence file if writable. This is not a
  successful publication. A crash or evidence failure can still leave no record. Retain the failed job reference
  and reconcile both target tracks and the bundle digest in Play with the authoritative ledger before another write.
- A ledger write that does not verify leaves a `.<package>.<code>.untrusted` marker. Reads of that row are refused.
  The next `check` removes the marker and the unpushed bytes. CLI reads must match the verified commit.
- A directory cannot prove its own rows: POSIX has no lock or compare-and-swap that stops another writer. Trust is
  decided on the bytes read. The CLI accepts only bytes of the verified commit, and pushes only the bytes it wrote.
  A `Ledger` without that commit authority (library and tests) accepts only bytes that the same process wrote.
- Replacing a row needs Linux (`renameat2`); other systems refuse.
- `--dry-run` and `--verify` exclude each other. Use `--dry-run` for a Play summary without an edit. It cannot
  verify halt status or the remote bundle digest. An ordinary `noop` with `digestSource: committed-ledger` reports
  the recorded `playSha256`, not a fresh digest from Play.
- **`publish --verify` is not a read-only command.** For a matching release it opens a disposable edit to check
  halt status, notes and the remote digest. This can invalidate another open edit. It can also recover a missing
  ledger commit. If the tracks do not match and no committed row protects the code, the normal publication path
  can upload a signed bundle and commit track changes. Do not use this flag for a read-only audit.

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

## Ledger repository

The workflow token and any `contents: write` credential on `conspect-studio/conspect` can write every branch there.
Use a separate private ledger repository. Verify that the publisher cannot write to the source repository or other repositories.
Keep writes disabled until the credential and runner meet [#821](https://github.com/conspect-studio/conspect/issues/821).

### Historical deploy-key proposal (do not execute)

The following provisioning and rotation examples describe the previous design, not an approved bootstrap path.
Do not create a deploy key, set its secret, or enable the publisher with these examples.

```sh
set -euo pipefail
src=conspect-studio/conspect
ledger=conspect-studio/conspect-android-ledger
umask 077
work="$(mktemp -d)"; cd "$work"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
slot="Conspect Android Ledger Deploy Key $stamp"   # one 1Password document per key; never overwritten
echo "work directory: $work"
echo "backup document: $slot"

# 1. Create the repository and move the existing branch with its history. Never force-push.
gh repo create "$ledger" --private --disable-wiki --disable-issues
git clone --bare --single-branch --branch android-release-ledger "git@github.com:$src.git" seed.git
git -C seed.git push "git@github.com:$ledger.git" android-release-ledger:android-release-ledger
# Both lookups must succeed and return a commit ID. Two failed lookups must never compare as equal.
tip() {
  local out
  out="$(git ls-remote --exit-code "git@github.com:$1.git" refs/heads/android-release-ledger)" || return 1
  out="${out%%$'\t'*}"
  [[ "$out" =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || return 1
  printf '%s\n' "$out"
}
src_tip="$(tip "$src")" || { echo "no ledger branch commit read from $src"; exit 1; }
ledger_tip="$(tip "$ledger")" || { echo "no ledger branch commit read from $ledger"; exit 1; }
[ "$src_tip" = "$ledger_tip" ] || { echo "ledger tips differ: $src_tip $ledger_tip"; exit 1; }

# 2. Create the deploy key and register it on the ledger repository only.
ssh-keygen -q -t ed25519 -N '' -C conspect-android-ledger -f key
gh repo deploy-key add key.pub -R "$ledger" --title "conspect-release $stamp" --allow-write

# 3. Verify the scope. The greeting must name exactly the ledger repository (ssh exits 1 here).
only='ssh -i key -o IdentitiesOnly=yes -o IdentityAgent=none -F /dev/null'
greeting="$($only -T git@github.com 2>&1 || true)"
grep -F "Hi $ledger!" <<<"$greeting"
# The same key must read the ledger and must not reach the source repository.
GIT_SSH_COMMAND="$only" git ls-remote "git@github.com:$ledger.git" >/dev/null
if GIT_SSH_COMMAND="$only" git ls-remote "git@github.com:$src.git"; then echo "key reaches $src"; exit 1; fi

# 4. Back up the private key in 1Password, read the backup back, then store the environment secret.
op document create key --vault Aperim --title "$slot" >/dev/null
op document get "$slot" --vault Aperim | cmp - key
gh secret set ANDROID_LEDGER_DEPLOY_KEY -R "$src" --env play-internal < key
echo "backup verified; the local key is still in $work"
```

### Delete the local key copy

This is a separate command that you start yourself, never a part of the provisioning or rotation blocks. Run it only
after such a block ended with `backup verified`. It reads the 1Password backup again and deletes only if the bytes are equal and
you type `delete`. If it refuses, keep the files and repair the backup first.

```sh
(
  set -euo pipefail
  cd "${work:?set work to the directory that the block printed}"
  op document get "${slot:?set slot to the backup document that the block printed}" --vault Aperim | cmp - key
  read -r -p "The 1Password backup equals $work/key. Type delete to remove the local copy: " answer
  [ "$answer" = delete ]
  rm -- key key.pub
)
```

The ledger repository uses ruleset `30955811` for `refs/heads/android-release-ledger` only. Verify its scope and
effective rules without a test push:

```sh
repo=repos/conspect-studio/conspect-android-ledger
gh api "$repo/rulesets/30955811" --jq '{enforcement,conditions,bypass_actors}'
gh api "$repo/rules/branches/android-release-ledger" --jq '.[] | {ruleset_id,type}'
```

Require active enforcement, the exact branch with no exclusions, an explicit empty bypass list, and both `deletion`
and `non_fast_forward` from that ruleset. Stop if the API omits the bypass list or either rule. On a replacement
repository, restore those rules with no bypass and verify the new ID before any publisher write.
Keep the old `android-release-ledger` branch of the source repository as history. No tool reads it.

To verify a checkout without a write (the ledger commands reset it, so use a new one):

```sh
export GIT_SSH_COMMAND='ssh -i <key file> -o IdentitiesOnly=yes'
git clone --branch android-release-ledger git@github.com:conspect-studio/conspect-android-ledger.git <ledger checkout>
python3 clients/androidtv/release/play_release.py ledger-status --ledger <ledger checkout>/ledger \
   --package studio.conspect.cast.tv --tag android/v0.1.1   # null before seed-ledger
```

A global `url.*.insteadOf` rule that rewrites the SSH URL (for example to HTTPS) is refused; remove it for this
shell with `GIT_CONFIG_GLOBAL=/dev/null`.

## Rotation

Upload key: generate a new PKCS12, request an upload-key reset in Play Console → App integrity, update the
1Password item fields and the two `play-internal` secrets plus `PLAY_UPLOAD_CERT_SHA256`. Service-account key:
create a new key, update 1Password and `PLAY_SERVICE_ACCOUNT_JSON`, delete the old key. Ledger deploy key: see
[Ledger deploy key rotation](#ledger-deploy-key-rotation).

### Ledger deploy key rotation

**Historical only.** Do not provision a replacement deploy key for the current release path. See #821.

The old and the new key stay registered and backed up, each in its own 1Password document, until the new secret is
verified. Never write a new key into an existing document. No release run may be active. These steps change no
workflow gate. Before you start, record the old document name and the old deploy key ID in the issue:

```sh
op item list --vault Aperim --categories Document
gh repo deploy-key list -R conspect-studio/conspect-android-ledger --json id,title
```

**1. Prepare the new key.** Save as a file and run with `bash`. It changes neither the secret nor the old key.

```sh
set -euo pipefail
ledger=conspect-studio/conspect-android-ledger
umask 077
work="$(mktemp -d)"; cd "$work"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
slot="Conspect Android Ledger Deploy Key $stamp"
echo "work directory: $work"
echo "backup document: $slot"
ssh-keygen -q -t ed25519 -N '' -C conspect-android-ledger -f key
gh repo deploy-key add key.pub -R "$ledger" --title "conspect-release $stamp" --allow-write
only='ssh -i key -o IdentitiesOnly=yes -o IdentityAgent=none -F /dev/null'
greeting="$($only -T git@github.com 2>&1 || true)"
grep -F "Hi $ledger!" <<<"$greeting"
GIT_SSH_COMMAND="$only" git ls-remote "git@github.com:$ledger.git" >/dev/null
op document create key --vault Aperim --title "$slot" >/dev/null
op document get "$slot" --vault Aperim | cmp - key
echo "backup verified; the local key is still in $work"
```

**2. Cut over.** With `work` set to the printed directory:

```sh
gh secret set ANDROID_LEDGER_DEPLOY_KEY -R conspect-studio/conspect --env play-internal < "${work:?}/key"
gh secret list -R conspect-studio/conspect --env play-internal --json name,updatedAt
```

**3. Verify the new secret.** GitHub cannot read a secret back, and a new `updatedAt` proves only that it was written.
The proof is a release run, started after step 2, whose step `check out the ledger repository` succeeded. While
`publish` is `if: false` no run can give that proof: stop here and keep both deploy keys and both documents. Do not
enable a job to test a key.

**4. Revoke the old key**, only after step 3 succeeded:

```sh
gh repo deploy-key delete <old key ID> -R conspect-studio/conspect-android-ledger
gh repo deploy-key list -R conspect-studio/conspect-android-ledger --json id,title   # the old ID is gone
op document delete "<old document name>" --vault Aperim --archive
```

**Failed cutover: roll back.** If step 2 failed or left an unknown result, or the checkout in step 3 failed, put the
old key back from its document. The block reads it into a file first, so a failed read never writes the secret. It
stops if the old key no longer reaches the ledger.

```sh
(
  set -euo pipefail
  umask 077
  cd "$(mktemp -d)"
  op document get "${old_slot:?set old_slot to the old document name}" --vault Aperim --out-file old-key
  GIT_SSH_COMMAND='ssh -i old-key -o IdentitiesOnly=yes -o IdentityAgent=none -F /dev/null' \
    git ls-remote git@github.com:conspect-studio/conspect-android-ledger.git >/dev/null
  gh secret set ANDROID_LEDGER_DEPLOY_KEY -R conspect-studio/conspect --env play-internal < old-key
  echo "old key restored; delete $PWD/old-key after you checked the secret list"
)
```

Then revoke the replacement key. Take its ID from
`gh repo deploy-key list -R conspect-studio/conspect-android-ledger --json id,title`: it is the key titled
`conspect-release <stamp>`, with the stamp at the end of the new document name. The block refuses any other key.

```sh
(
  set -euo pipefail
  ledger=conspect-studio/conspect-android-ledger
  : "${new_id:?set new_id to the replacement deploy key ID}" "${stamp:?set stamp to the replacement key stamp}"
  keys="$(gh repo deploy-key list -R "$ledger" --json id,title --jq '.[] | "\(.id) \(.title)"')"
  grep -qxF "$new_id conspect-release $stamp" <<<"$keys" || { echo "$new_id is not the replacement key"; exit 1; }
  gh repo deploy-key delete "$new_id" -R "$ledger" || echo "delete result unknown; reading the list"
  ids="$(gh repo deploy-key list -R "$ledger" --json id --jq '.[].id')"
  if grep -qxF "$new_id" <<<"$ids"; then echo "deploy key $new_id is still registered"; exit 1; fi
  echo "deploy key $new_id is absent"
)
```

Start again at step 1 only after `deploy key <ID> is absent`. Keep the replacement document until the cause is known.

**Compromised old key.** Do not wait and do not roll back to it. First run
`gh repo deploy-key delete <old key ID> -R conspect-studio/conspect-android-ledger`, check that
`gh repo deploy-key list -R conspect-studio/conspect-android-ledger --json id,title` succeeds and no longer shows that
ID, then run steps 1 and 2.
Until the new secret works, a release run fails at the ledger checkout and writes nothing.

## Bootstrap state (2026-12-23 Console readback)

[Issue #821](https://github.com/conspect-studio/conspect/issues/821) records an active phone/tablet internal release for two listed testers, not a TV release or a verified install.
The signed bundle SHA-256 `5d9f37d89104b0e6befe6d26ee3869d7af4b02d5a7a63b41e29b4b4cb5f9de14` is a local pre-upload check, not a Play digest.
The tag workflow only verified unsigned bundles. Do not repeat the phone upload or reuse its version code for a new build.

| Step (ADR runbook) | State |
|---|---|
| Upload key, 1Password item, `play-internal` secrets, ledger branch | provisioned, but unused while release writes are disabled |
| Release ledger | Verify isolated write access before seeding the row. Do not use a deploy key for this step (see #821). |
| 1. Console account facts | Verify account details before further changes. |
| 2. Find or create `studio.conspect.cast.tv` | The app exists. Select the existing package. |
| 3. Store listing, TV form factor opt-in | pending; needs store copy, graphics, legal/contact input |
| 4. App content declarations | pending; legal attestations are human decisions |
| 5. Bootstrap AAB `android/v0.1.1` | Phone/tablet internal track active, code `100001001`. TV acceptance and the ledger row remain unverified. |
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
5. Play rejected `android/v0.1.0` (code `100001000`) because automatic protection requires API 24.
   Never reuse that tag or code. Verify both unsigned artifacts from the protected `android/v0.1.1`
   tag (code `100001001`) match. Verify the original signed bundle against the digest above and confirm the existing
   upload certificate in **Test and release → App integrity**. Under **Testing → Internal testing**, select the existing
   bundle for the TV form factor only. Read back both tracks. Stop unless both show `100001001` on `qa` and `tv:qa`.
   The phone-only readback does not qualify. `seed-ledger` trusts the operator's evidence and writes a verified row;
    it does not query Play. Use only an isolated ledger checkout with the approved repository-scoped credential and
    no personal Git credentials. From the source repository root, check the existing row first:

    ```sh
    python3 clients/androidtv/release/play_release.py ledger-status --ledger "${LEDGER_CHECKOUT:?}/ledger" \
      --package studio.conspect.cast.tv --tag android/v0.1.1
    ```

    Proceed with the seed only if the command succeeds and returns `null`. If it returns a row, do not seed again.
    Check that the row is committed and verified and matches the Play evidence. If it does not, stop and send
    the discrepancy to the ledger owner for a reviewed correction. Do not delete the row, rewrite ledger history,
    or allocate a new code to get past this check. Run the seed with all four evidence variables set:

   ```sh
   python3 clients/androidtv/release/play_release.py seed-ledger --ledger "${LEDGER_CHECKOUT:?}/ledger" \
     --ledger-sync "$PWD/clients/androidtv/release/ledger-sync.sh" \
     --package studio.conspect.cast.tv --tag android/v0.1.1 --sha256 "${SIGNED_SHA256:?}" \
     --unsigned-sha256 "${UNSIGNED_SHA256:?}" --signer-sha256 "${SIGNER_SHA256:?}" --tracks qa,tv:qa \
     --console-state "${CONSOLE_STATE:?}" --tv-same-code accepted
   ```

   `LEDGER_CHECKOUT` is the absolute path to the [ledger repository](#ledger-repository) checkout. `seed-ledger` commits and pushes
   the row to its `android-release-ledger` branch.
6. **Google Cloud Console**: choose the release project, enable **Google Play Android Developer API**,
   create service account `conspect-play-publisher`, create a JSON key, store it in 1Password `Aperim` /
   `Conspect Play Developer API Service Account` field `credentials_json`, then
   `op read ... | gh secret set PLAY_SERVICE_ACCOUNT_JSON -R conspect-studio/conspect --env play-internal`.
   In **Play Console → Users and permissions → Invite new users** add the service-account email, app access
   only to this package, testing-track release and read permissions; no production, admin or finance. Validate:
   `PLAY_SERVICE_ACCOUNT_FILE=<file> python3 clients/androidtv/release/play_release.py inventory --package studio.conspect.cast.tv`
   (read-only, disposable edit deleted).
Tip for step 5: `android/v0.1.1` is bootstrap-only. CI compares unsigned artifacts; it does not sign or publish. A tag without a manifest runs only the tag check.

7. Only after isolated ledger credentials, a verified bootstrap row and a reviewed enabling change, use a new manifest and a higher tag on main for the first automated update. Validate publication and idempotent retry. Until then keep CI read-only.
