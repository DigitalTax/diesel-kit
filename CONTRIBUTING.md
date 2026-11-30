# Contributing

## Workflow: issue → development → PR → release

Every change starts from an **issue** that states the problem and when it is done. Work happens on a branch named
after it (`feat/12-short-name`), the pull request links it with `Closes #12`, CI must be green, and it is
squash-merged. release-plz then opens the release PR; merging that one publishes. The only PRs without an issue are
the automated ones (Dependabot and release-plz).

Tests are written by someone other than the author of the change whenever possible, and they try to break it (edge
cases, hostile input, differential checks against drizzle-kit), not only to confirm it.

## Checks

`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must pass. Commit titles follow
Conventional Commits; they drive the changelog and the version.

## Releasing

[release-plz](https://release-plz.dev) opens a release PR on every merge to `main`; merging it tags `vX.Y.Z`, creates
the GitHub release and publishes to crates.io with trusted publishing from `.github/workflows/release-plz.yml` in the
`release` environment. Publishing is disabled (`publish = false`) until 0.1.
