# Contributing to ListenMesh

Thanks for your interest! ListenMesh is a **protocol first** project: the
specification in [`docs/protocol.md`](docs/protocol.md) is the product, and the
Rust crates are its reference implementation. Changes are judged against the
project priorities, in order:

1. Correctness of time alignment
2. Media-source agnosticism
3. Resilience
4. Performance
5. Evolvability

## Build and test

Requirements: a Rust toolchain. The pinned development toolchain is declared in
[`rust-toolchain.toml`](rust-toolchain.toml) (rustup picks it up
automatically); the minimum supported Rust version (MSRV) is
`workspace.package.rust-version` in [`Cargo.toml`](Cargo.toml).

Run `scripts/check-fast.sh` for an offline check of the wire vectors and
capacity report fixtures. It needs only Bash, Python 3.11+ and temporary
storage. The source checkout can be read-only.

Run `scripts/check.sh` for the Linux workspace checks used in GitLab.
It includes the fast checks, formatting, all-target builds, workspace tests,
all-feature Clippy, rustdoc and local capacity tests. The scripts accept a
Python executable as their first argument. For example, use
`scripts/check.sh python3.11` to match the Linux runner.

CI separately checks the MSRV, live interoperability and platform packages.
Confirm playback on physical devices before reporting cross-device timing
or audio quality.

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

### Prepare GitHub release assets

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

### Publish mobile SDKs

For a new release, tag the tested commit that contains both the SDK and
the packaging tools. Point the GitLab branch pipeline and GitHub Actions
at that same commit. Leave the source overrides empty. The GitLab pipeline
runs on branches. Pushing only a tag does not start it.

To package an **older** release, choose a single packaging commit for
both jobs and check out that commit locally. The consumer tests must match
the target SDK's API. For v0.1.3, use a branch at the [PR #29 merge](https://github.com/Infinifar/listenmesh/commit/f0b6b0b8db7607a631d82acdc5a6cf8dd2ef10a9)
on both remotes. The current Android job detects older SDKs before Gradle
because the streaming and routing checks require the 0.1.4 adapter API.
Set `tag` to the existing
GitHub release tag. Mirror the tag into the GitLab test repository before
starting the jobs. For example, with GitHub as `origin` and GitLab as
`gitlab-rocky`, run the following commands without force-pushing.

```sh
git fetch origin tag "${tag:?Set tag to the SDK release tag}"
git push gitlab-rocky "refs/tags/$tag:refs/tags/$tag"
```

| Job | Old release input | Tested artifact |
|---|---|---|
| GitLab `android-sdk` | Set pipeline variable `ANDROID_SOURCE_TAG` on the tooling branch. The job fetches the mirrored tag from the CI project. | `target/listenmesh-android-dist/` |
| GitHub Actions `iOS SDK application` | Dispatch `ci.yml` on the same tooling ref with `ios_source_tag`. | Extract `listenmesh-ios` into `target/listenmesh-ios-dist/` |

The tag supplies the SDK generator, bindings, native library and adapters.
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
[SDK downloads](sdk/README.md#install-a-mobile-sdk) for the new version.

### Mobile SDK history for v0.1.3

The [v0.1.3 tag](https://github.com/Infinifar/listenmesh/tree/v0.1.3)
at `b22600e` predates the binary packaging tools. Its original CI could
generate bindings and native libraries. The two mobile release assets
were built later and added without moving the tag.

- **Android** used a clean checkout of the tag on Rocky and the packaging
  changes in [`36d1766`](https://github.com/Infinifar/listenmesh/commit/36d1766efc2db21fc15f775a2af7b8710a60ee25).
  Its AAR matched the branch build from GitLab pipeline 216 byte for byte.
  The published file retains the original `listenmesh-android-smoke` Kotlin
  module name. Later tooling uses `listenmesh-android`.
- **iOS** used [GitHub Actions run 51959465666](https://github.com/Infinifar/listenmesh/actions/runs/51959465666)
  with `ios_source_tag=v0.1.3` and packaging tools at
  [`19ec912`](https://github.com/Infinifar/listenmesh/commit/19ec912f8667cf692373c10af1a6dda1f949a141).

The [original checksums](https://github.com/Infinifar/listenmesh/releases/download/v0.1.3/SDK-SHA256SUMS)
identify those two downloads. That release has no provenance JSON.
Rebuilding with newer packaging tools can change the bytes. Keep the
published files intact when testing the backfill workflow.

### Golden vectors

The [conformance vectors](crates/lmp-conformance/vectors/) hold the canonical
envelopes and their language-neutral descriptions. Regenerate the fixtures for
an intentional wire or decoder validation change.

```sh
LMP_BLESS=1 cargo test --locked -p lmp-conformance --test wire
python3 -B crates/lmp-conformance/validate.py
```

Update `docs/protocol.md` in the same pull request. The wire gate checks the
layout, reference validation digest and existing QUIC and envelope vectors.

## Code rules

- `#![forbid(unsafe_code)]` in every crate (until an ADR says otherwise).
- No `unwrap()` / `expect()` in library code (enforced by clippy; tests may).
- **Never** use `SystemTime` / wall-clock time on the timeline path
  ([ADR-0005](docs/adr/0005-monotonic-clocks-only.md)).
- No new dependencies without updating [`docs/stack.md`](docs/stack.md);
  architectural dependencies (async runtime, storage, transport) need an ADR.
- Unimplemented code is `todo!()` with a marker that names the milestone and
  the owning issue, e.g. `// TODO(M1, #4): derive position from Timeline`.
- Public items are documented (`missing_docs` is on).

## Commits and pull requests

- [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):
  `feat(core): …`, `fix(server): …`, `docs(spec): …`, `build: …`, `ci: …`,
  `test(core): …`, `chore: …`. Scopes are crate short names (`core`, `server`,
  `client`, `conformance`, `cli`) or `spec`, `adr`.
- Small commits; **one pull request per concern**.
- Link the issue (`Closes #N` / `Refs #N`) and the spec section you touch.
- Update [`CHANGELOG.md`](CHANGELOG.md) under `Unreleased`.

## ADR process

Architecture Decision Records live in [`docs/adr/`](docs/adr/).

1. Open an issue with the **Architecture Decision Record** template to discuss.
2. Open a PR adding `docs/adr/NNNN-short-title.md` (next free number) with
   status `Proposed`, using the same structure as existing ADRs
   (Context / Decision / Consequences).
3. On merge the status becomes `Accepted`. Accepted ADRs are immutable except
   for typo fixes; to change a decision, write a new ADR that **supersedes** it
   and mark the old one `Superseded by ADR-NNNN`.
4. Normative consequences must be reflected in `docs/protocol.md` in the same PR.

## Protocol changes and extensions

- The core message set is closed. New behaviour starts life as an extension in
  the `x.<vendor>.` namespace (the project itself uses `x.lmp.`), and must be
  safely ignorable by peers that do not understand it.
- Promotion of an extension into the core set follows the versioning policy in
  [`docs/protocol.md` §9](docs/protocol.md#9-versioning-and-evolution).

## License

By contributing, you agree that your contributions are dual-licensed under
MIT OR Apache-2.0, without any additional terms or conditions, as described in
the README.

## Code of conduct

Participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md).

See [versioned mobile distribution](docs/mobile-distribution.md) to prepare the Maven repository, Swift package and checksums from a verified staging directory.
