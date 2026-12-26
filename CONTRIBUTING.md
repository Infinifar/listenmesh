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

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
```

CI runs the workspace checks and includes an MSRV job, a wire conformance job
and Linux interoperability scenarios.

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
tag=v0.1.3
git fetch origin tag "$tag"
python3 -B tools/stage_github_release.py gitlab-release-candidate.zip \
  target/listenmesh-github-release "$tag"
```

The command checks the tag's commit and crate version, all archive checksums,
the embedded source revisions and the native Windows test receipt. It creates
the output directory once all checks pass. Attach its files to the GitHub
release for the same tag.

### Publish mobile SDKs

Use the **same source revision** for both platforms. The files for the
[mobile installation guide](sdk/README.md#install-a-mobile-sdk) have their
own checksum list so they can ship alongside the CLI and crate.

1. Use the successful GitLab `android-sdk` artifact. Extract
   `target/listenmesh-android-dist/` including its `revision` and
   `SHA256SUMS`. The job builds the AAR and installs a separate R8-minified
   app using only that binary on the Android emulator matrix.
2. Use the `listenmesh-ios` artifact from the successful GitHub Actions
   `iOS SDK application` job. Extract it into `target/listenmesh-ios-dist/`.
   The job builds a Swift framework per platform with library evolution
   enabled, combines the two frameworks and runs the device link and
   simulator tests against the extracted ZIP. For a previously tagged
   version, dispatch CI with `ios_source_tag` set to the tag and a tooling
   ref that supports it.
3. In a checkout with the release tag, stage both tested artifacts using
   Python 3.11 or later. Check that the tag points to the intended commit.
   Review the three generated files and attach them together to that
   GitHub release. Keep the existing CLI and crate checksums intact.

```sh
python3 -B tools/stage_mobile_sdk.py target/listenmesh-android-dist \
  target/listenmesh-ios-dist target/mobile-release v0.1.3
(cd target/mobile-release && sha256sum -c SDK-SHA256SUMS)
```

The tool checks both recorded commits against the tag, reads the tagged
crate version, verifies both checksums and rejects missing slices or
unexpected source files. Use a fresh staging directory for each attempt.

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
