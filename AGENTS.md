# ListenMesh

- Use [the protocol](docs/protocol.md) for wire behavior. A wire change needs
  matching vectors and spec text. Regenerate fixtures only for intentional changes.
- Run `scripts/check-fast.sh` for offline checks and `scripts/check.sh` for
  the Linux workspace. Choose the [affected behavior checks](CONTRIBUTING.md#verify-the-affected-behavior)
  for live rooms, web or mobile. Report commands, results and gaps.
- Keep room state and credentials in disposable fixtures. A shared digital
  clock or separate simulator runs cannot establish cross-device audio timing.
- GitHub is the primary review path. GitLab is a backup with separate
  packaging jobs. Push, publish or change remote settings only when requested.
