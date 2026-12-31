# Contributing to ListenMesh

The [protocol](docs/protocol.md) defines the behavior of the reference
implementation. When tradeoffs arise, follow the
[design priorities](docs/protocol.md#14-design-priorities).

## Build and test

Run these commands from the repository root. Each row includes the previous
one. The scripts accept a Python executable as their first argument, for
example `scripts/check.sh python3.11`.

| Command | What it checks | Additional requirements |
|---|---|---|
| [`scripts/check-fast.sh`](scripts/check-fast.sh) | Local documentation links, independent wire codec and capacity report fixtures | Bash, Python 3.11+ and temporary storage. Works offline in a read-only source tree. |
| [`scripts/check-tools.sh`](scripts/check-tools.sh) | Capacity coordinator and metrics, audio checkers, CLI and SDK packaging, distribution and mobile test fixtures | Linux, Git, OpenSSL and loopback sockets. No device or Rust build needed. |
| [`scripts/check.sh`](scripts/check.sh) | Formatting, locked all-target build, workspace tests, all-feature Clippy and rustdoc with warnings denied | [Pinned Rust toolchain](rust-toolchain.toml) and Linux build dependencies below. |

On Ubuntu install the development packages used by [CI](.github/workflows/ci.yml).

```sh
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libasound2-dev libpipewire-0.3-dev libdbus-1-dev libclang-dev
```

Rustup selects the pinned toolchain. CI checks the minimum Rust version in
[`workspace.package.rust-version`](Cargo.toml) separately.

### Verify the affected behavior

For a bug fix, reproduce the failure and exercise the corrected behavior.
Use disposable state and fixture accounts. Redact credentials and private
URLs from evidence. See [SECURITY.md](SECURITY.md) for private reports.

| Change | Focused check |
|---|---|
| Rust crate | Start with a filtered test such as `cargo test --locked -p lmp-core clock`, then check the workspace. |
| Wire or decoder | [Compare Rust and Python with the canonical vectors](crates/lmp-conformance/README.md#validate-a-codec). To compare committed changes with the branch point, run `python3 -B crates/lmp-conformance/check_wire_change.py "$(git merge-base origin/main HEAD)" HEAD`. |
| Room, reconnect or storage | After the workspace build, run `target/debug/lmp-conformance target/debug/lmp target/debug/lmp` for QUIC and `bash tools/test_live_rooms.sh` for Linux recovery and mixed rooms. |
| Web | Run `node --test tools/test_web_protocol.mjs tools/test_web_audio.mjs`. After building the CLI, use `bash tools/test_web_browser.sh` for the [Chromium scenarios](web/README.md#loopback-verification). |
| Music service | Use the [two-account Navidrome fixture](docs/navidrome-fixture.md) to check access and denied reads. |
| Bindings or players | Run the applicable [SDK tests](sdk/README.md#run-the-language-tests) and [platform checks](sdk/README.md#build-mobile-packages-as-a-maintainer). |

CI runs additional platform and live interoperability tests. Report the
devices, clocks and transport actually measured when discussing playback.
The [roadmap](docs/roadmap.md) lists the physical tests still needed.

## Protocol and code changes

- Keep wall-clock time off the probe and timeline paths. Clock steps would
  corrupt playback scheduling ([ADR-0005](docs/adr/0005-monotonic-clocks-only.md)).
- New behavior starts as an ignorable `x.<vendor>.` extension (`x.lmp.` for
  this project). Follow [protocol §9](docs/protocol.md#9-versioning-and-evolution)
  for promotion and versioning. For intentional wire changes, regenerate the
  [golden vectors](crates/lmp-conformance/README.md#validate-a-codec) and
  update the specification in the same PR.
- Document public items. Workspace lints forbid unsafe code and deny
  `unwrap()` and `expect()` in library code. Tag unfinished `todo!()`
  code with its milestone and owning issue.
- Record new dependencies in the [stack](docs/stack.md). Architectural
  dependencies such as the runtime, storage engine or transport need an ADR.

## ADR process

Discuss the decision using the Architecture Decision Record issue template.
Add the next numbered file under [docs/adr/](docs/adr/) with status
`Proposed`, context, decision and consequences. Reflect normative changes
in the specification in the same PR. Record acceptance on merge. Preserve
accepted decisions except for typos. To change one, write a superseding
ADR and mark the old decision `Superseded by ADR-NNNN`.

## Commits and pull requests

Use [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/)
such as `fix(server): …` or `docs(spec): …`. Keep each PR focused on one
concern. Link the issue and affected specification sections, update
[Unreleased](CHANGELOG.md#unreleased), and include the commands, observed
results and any untested cases in the [PR](.github/PULL_REQUEST_TEMPLATE.md).

Maintainers preparing artifacts can follow [release verification](docs/releases.md).
Release packaging and publication are separate from PR validation.

## License and conduct

Contributions are dual-licensed under MIT OR Apache-2.0 without additional
terms. Participation follows the [Code of Conduct](CODE_OF_CONDUCT.md).
