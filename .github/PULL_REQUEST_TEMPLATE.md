<!-- Use a Conventional Commit title and keep one concern per PR. -->

## Change and reason

<!-- Link the issue, relevant protocol sections and ADRs. Describe the failure or user-visible need. -->

## Verification

<!-- See CONTRIBUTING.md for scripts/check-fast.sh, scripts/check.sh and focused checks.
     List the commands and observed results, including a failure case where relevant.
     Identify any changes to tests, fixtures or acceptance criteria. Redact tokens and private URLs. -->

## Risks and gaps

<!-- What remains untested? Describe compatibility, recovery and rollback where relevant.
     For timing claims identify the devices, transport and measurement clock. -->

- [ ] Updated CHANGELOG.md under Unreleased.
- [ ] Reviewed timing changes for monotonic clock use (ADR-0005).
- [ ] Updated the protocol and golden vectors together for wire changes.
- [ ] Recorded new dependencies and architectural decisions where applicable.
