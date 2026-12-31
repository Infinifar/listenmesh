# Release verification

Use this procedure for an authorized release. Routine changes go through
[GitHub pull requests](../CONTRIBUTING.md#commits-and-pull-requests).
The packaging jobs below require a separate [GitLab pipeline](../.gitlab-ci.yml)
and [GitHub Actions](../.github/workflows/ci.yml) for iOS.

## Verify release candidates

GitLab's `lmp-core-package` job uses `cargo package --locked` to build an archive
that records the source commit. It tests the crate outside the workspace on the
pinned Rust version and the MSRV. A fresh Cargo consumer runs the packaged
README example against the exact archive through a temporary registry. The
artifact includes the archive, SHA-256 checksum, source commit, and test logs.
Use the GitLab artifact from the same commit as the GitHub release tag.

The `linux-build` and `windows-build` jobs also produce x86-64 CLI release
candidates. The Linux tarball contains `lmp` and `lmp-conformance`. The Windows
ZIP contains `lmp.exe`. Each includes both licenses and a `manifest.json` with
the build target, full source commit and file checksums. Verify the archive's
companion `.sha256` and match the manifest commit to the GitHub release tag
before uploading the archive and checksum together. The Linux job also runs
the QUIC interoperability scenarios with the programs extracted from its
release archive.

GitLab's `windows-build` job cross-compiles the x64 MSVC workspace on Rocky
and packages the test executables with a commit-bound SHA-256 manifest.
Set `LISTENMESH_WINDOWS_NATIVE=1` on a pipeline with a `listenmesh-windows`
PowerShell runner available to run that bundle on native Windows and archive
the suite results. The job verifies the release ZIP and runs CLI integration
tests against its `lmp.exe`. The results identify the ZIP, binary hash and
completed crash recovery and shard migration scenarios.

With the native job enabled, GitLab collects the two CLI archives and the
`lmp-core` crate in the `release-candidate` job after the pipeline checks pass.
It verifies the full source revision inside each archive and matches the
Windows test receipt to the exact ZIP and executable.

## Prepare GitHub release assets

Download the artifact ZIP from the successful `release-candidate` job. From
the ListenMesh checkout, fetch the release tag from GitHub and stage the ZIP
with Python 3.11 or later.

```sh
tag=$(python3 -c 'import tomllib; print("v" + tomllib.load(open("crates/lmp-core/Cargo.toml", "rb"))["package"]["version"])')
git fetch origin tag "$tag"
python3 -B tools/stage_github_release.py gitlab-release-candidate.zip \
  target/listenmesh-github-release "$tag"
```

The command checks the tag's commit and crate version, all archive checksums,
the embedded source revisions and the native Windows test receipt. It creates
the output directory once all checks pass. Attach its files to the GitHub
release for the same tag.

## Publish mobile SDKs

For a new release, tag the tested commit that contains both the SDK and
the packaging tools. Point the GitLab branch pipeline and GitHub Actions
at that same commit. Leave the source overrides empty. The GitLab pipeline
runs on branches. Pushing only a tag does not start it.

Collect the Android and iOS archives from the jobs below. For an older tag,
read the [v0.1.3 packaging history](archive/mobile-sdk-v0.1.3.md) before
choosing compatible tooling.

| Job | Old release input | Tested artifact |
|---|---|---|
| GitLab `android-sdk` | Set pipeline variable `ANDROID_SOURCE_TAG` on the tooling branch. The job fetches the mirrored tag from the CI project. | `target/listenmesh-android-dist/` |
| GitHub Actions `iOS SDK application` | Dispatch `ci.yml` on the same tooling ref with `ios_source_tag`. | Extract `listenmesh-ios` into `target/listenmesh-ios-dist/` |

The SDK source revision supplies the generator, bindings, native library and adapters.
The tooling checkout supplies the Android library project, Xcode 16.4
framework project, consumer apps and verification scripts. Each successful
job records the **source_revision**, **tooling_revision**, platform, version
and archive SHA-256 in `provenance.json`. Keep that file and `SHA256SUMS`
with the archive. Only use artifacts from successful jobs.

Stage in a clean checkout of the recorded tooling commit with Python 3.11+
and the release tag available locally. Use a new output directory.

```sh
git fetch origin tag "${tag:?Set tag to the SDK release tag}"
python3 -B tools/stage_mobile_sdk.py target/listenmesh-android-dist \
  target/listenmesh-ios-dist target/mobile-release "$tag"
(cd target/mobile-release && shasum -a 256 -c SDK-SHA256SUMS)
```

The staging tool checks both source revisions against the tag and both
tooling revisions against the current checkout. It verifies each archive's
checksum, CRCs, paths and expected files, including the nested Kotlin JAR,
Swift package manifest, module maps, headers and both framework versions.
Publish the AAR, Swift ZIP, `SDK-PROVENANCE.json` and `SDK-SHA256SUMS`
together. Keep the CLI and crate checksum file separate. Update the
[SDK downloads](../sdk/README.md#install-a-mobile-sdk) for the new version.

See [versioned mobile distribution](mobile-distribution.md) to prepare the
Maven repository, Swift package and checksums from a verified staging directory.
