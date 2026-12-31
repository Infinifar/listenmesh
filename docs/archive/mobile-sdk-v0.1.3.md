# Mobile SDK history for v0.1.3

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

## Rehearsing the backfill

For v0.1.3, use a branch at the [PR #29 merge](https://github.com/Infinifar/listenmesh/commit/f0b6b0b8db7607a631d82acdc5a6cf8dd2ef10a9)
on both remotes and check out that tooling commit locally. The later
streaming and routing tests require the 0.1.4 adapter API.
Set `tag` to the existing GitHub release tag. The historical procedure
mirrored the tag into the GitLab test repository before starting the jobs.
With GitHub as `origin` and GitLab as
`gitlab-rocky`, run the following commands without force-pushing.

```sh
git fetch origin tag "${tag:?Set tag to the SDK release tag}"
git push gitlab-rocky "refs/tags/$tag:refs/tags/$tag"
```

Continue with the [release verification procedure](../releases.md#publish-mobile-sdks).
