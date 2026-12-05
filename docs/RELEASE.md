# Release checklist

This is the human process for cutting a tagged build. The automated part lives in
`.github/workflows/release.yml`; [CI.md](CI.md) describes the workflow itself. A release
is not done when the workflow turns green: the draft still has to be reviewed, smoke
tested and published by hand.

## Before you start

- You are on `main` with a clean working tree and the CI workflow green for the commit
  you are about to release.
- You can push a tag and edit GitHub releases.
- The version has not been used before. Tags are `v<semver>` and are never moved or
  reused.

## 1. Bump the version

1. Update both version fields in the root `Cargo.toml`:
   - `[package].version`
   - `[workspace.package].version`

   Before 1.0, a minor bump may contain breaking changes; call them out in the
   changelog. A patch release must not change a public API.
2. Refresh the lockfile so the workspace packages carry the new version:

   ```bash
   cargo update -w
   ```

3. Confirm the diff only contains the version fields and the expected lockfile package
   versions. Do not bump dependency versions in a release commit unless that is part of
   the release.

## 2. Write the changelog

1. Move the entries that ship in this release from `[Unreleased]` into a new
   `## [<version>] - YYYY-MM-DD` section in [CHANGELOG.md](../CHANGELOG.md).
2. Leave a fresh, empty `[Unreleased]` section at the top.
3. Add the comparison links at the bottom:
   - `[Unreleased]` against the new tag
   - the new tag against the previous tag
4. Check that user-visible changes mention migration notes, removed features and known
   limitations. Keep it readable for a user, not a commit log.

## 3. Run the gate locally

From the repository root:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --workspace --locked
cargo doc --workspace --no-deps --locked
cargo deny check licenses advisories
```

If a command is too heavy for the local machine, let CI run it, but do not skip the
release because of a local-only failure. CI runs the same commands on Windows and
Linux, with rustdoc on Linux.

Also verify by hand:

- [ ] No `unsafe` outside the pinned platform/UI glue.
- [ ] No `todo!`, `unimplemented!`, mock or stub in non-test code.
- [ ] No secret, token or `.env` contents in the tree or history.
- [ ] Archive/path-traversal, hash-mismatch and processor-policy tests are present and
      green.
- [ ] Offline launch of a fully installed instance still works.
- [ ] `README.md`, `CONTRIBUTING.md`, `SECURITY.md`, `LICENSE` and `CHANGELOG.md` are
      current, and `docs/` links resolve.
- [ ] No editor state, build output or other local-only files are tracked.

## 4. Commit and tag

1. Commit the version bump and changelog with a Conventional Commit subject, for example:

   ```text
   chore(release): 0.2.0
   ```

2. Push the commit to `main` and wait for CI to pass on that exact commit.
3. Create an annotated tag and push it:

   ```bash
   git tag -a v0.2.0 -m "Clyro Launcher 0.2.0"
   git push origin v0.2.0
   ```

Pushing the tag starts the release workflow. Alternatively, push the tag first and run
the workflow manually with the existing tag name; the workflow checks that the tag
exists and starts with `v`.

## 5. Watch the build and artifacts

The workflow builds `clyro-launcher` on Ubuntu and Windows with `--release --locked` and
packages:

- `clyro-launcher-v<version>-windows-x86_64.zip`
- `clyro-launcher-v<version>-linux-x86_64.tar.gz`

Each archive contains the binary plus `LICENSE`, `README.md` and `CHANGELOG.md`. Open the
workflow run and confirm both build jobs passed, both archives exist, and the artifact
size is plausible for a gpui binary.

## 6. Review the draft release

The publish job creates a **draft** GitHub release with generated notes and the two
archives attached. Re-running the job refreshes the assets of an existing draft; it will
not modify a published release.

1. Open the draft and check the tag and target commit.
2. Replace or edit the generated notes so they match the changelog. Keep the generated
   commit list below the human-written summary if you want it.
3. Confirm both platform archives are attached and no build log or extra file leaked in.
4. Mark it as a pre-release if this is an alpha or beta.

## 7. Smoke test the artifacts

Do this from the downloaded archives, not from a local `cargo run`:

1. Extract the archive for your platform and start the binary.
2. Confirm the first-run window opens, the data root is created and the launcher does
   not report a startup error.
3. Create an offline profile, create a vanilla instance and let it install.
4. Launch it once with a compatible Java runtime; confirm the process starts and the log
   tail appears.
5. Open Diagnostics, take a metrics snapshot and export a support bundle. Check that the
   bundle contains no token, authorization header or signed URL.
6. On Windows, confirm a normal window close shuts the launcher down without leaving a
   game or installer process behind.
7. Repeat the first-run check on the other platform if you have access to it; otherwise
   state in the release notes which platform was smoke tested.

## 8. Publish

1. Publish the draft release in the GitHub UI.
2. Confirm the release page shows the tag, notes and both assets.
3. If the release is broken, do not delete and recreate the tag silently. Publish a
   follow-up patch release and note the problem in the changelog.

## 9. After the release

- Update the supported-version table in [SECURITY.md](../SECURITY.md) if the release
  changes the support window.
- Add the release to any package-manager or distribution channel the project uses.
- Keep the previous tag available for reproducibility; do not rewrite release history.
