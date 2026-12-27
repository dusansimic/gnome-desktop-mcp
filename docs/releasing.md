# Releasing

A release starts when you push a tag. GitHub Actions tests the commit, builds the binary and makes a GitHub release. The workflow is `.github/workflows/release.yml`.

## Version rules

| Tag | GitHub release | Notes list the changes since |
| --- | --- | --- |
| `v0.1.0-alpha.1` | Pre-release | the last tag of any kind |
| `v0.1.0-beta.1` | Pre-release | the last tag of any kind |
| `v0.1.0-rc.1` | Pre-release | the last tag of any kind |
| `v0.1.0` | Stable, can be "Latest" | the last stable tag |

- The number after `alpha.`, `beta.` or `rc.` starts at 1.
- The tag must be `v` plus the version in `Cargo.toml` and `Cargo.lock`. If it is not, the `meta` job fails.
- Other tags that start with `v` and a digit fail with a message. Examples: `v1.2`, `v1.2.3-rc1`, `v1.2.3-dev.1`.
- `releases/latest` does not exist until the first stable release. Before that, users must pick a tag.
- Release stable `v0.1.0` only after the live mode checks in [manual-checks.md](manual-checks.md) are done on a real desktop.

## Release steps

1. Update `main`:

   ```
   git switch main && git pull
   ```

2. Set the version (no `v`) in `Cargo.toml`. Then write it to `Cargo.lock`:

   ```
   cargo update --workspace --offline
   ```

3. Check the tag and read the notes:

   ```
   just release-check v0.1.0-alpha.1
   ```

4. Commit and push. Wait until CI on `main` is green:

   ```
   git commit -am "chore(release): v0.1.0-alpha.1" && git push
   ```

5. Tag and push the tag. This starts the release:

   ```
   git tag -a v0.1.0-alpha.1 -m v0.1.0-alpha.1
   git push origin v0.1.0-alpha.1
   ```

The workflow runs these jobs:

1. `meta` checks the version and writes the notes.
2. `test` runs `ci.yml` again, because a tag can point at any commit.
3. `build` makes `gnome-desktop-mcp_<tag>_linux_amd64.tar.gz` in a Fedora 44 container.
4. `publish` writes `checksums.txt`, attests the archive and makes the release. It starts only if all other jobs pass.

## Test run

1. In GitHub, open Actions, then Release, then Run workflow.
2. Select a branch and start it.
3. The workflow runs all jobs except `publish`. No release is made.
4. Get the archive from the artifacts of the run.

The version comes from `Cargo.toml` in this case.

## If something fails

| Problem | What to do |
| --- | --- |
| A test fails by chance | Select "Re-run failed jobs" in GitHub. |
| The tag does not match `Cargo.toml`, or the code has a bug, and no release exists | Delete the tag. Correct the code on `main`. Tag again. |
| The release exists and is bad | Do not change it. Release the next number, for example `alpha.2` or `v0.1.1`. |
| Only the attest step fails | SHA-256 repositories are a public preview on GitHub. Remove the attest step, its permissions `id-token` and `attestations`, and the attestation text in the README. |

## Extension version

If a release changes a file in `extension/`, also increase `version` in `extension/metadata.json`. If you do not, `doctor` cannot see that the installed extension is old.
