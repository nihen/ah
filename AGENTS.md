# ah — Agent History

Treat `README.md` as the source of truth for usage and output specifications.

## Verification

CI runs `cargo fmt --check`, `cargo clippy --all-targets --all-features --locked -- -D warnings`, and `cargo test --locked`. On a pull request it only lints the macOS code, on Linux; the tests run on macOS after the merge and daily (`.github/workflows/macos.yml`). For a change that may behave differently on macOS, run them before the merge with `gh workflow run macos.yml --ref <branch>`. Run `make install` when verifying behavior with the installed CLI. If a change affects search performance, also benchmark representative `ah -a log` and `ah -a -q <query> log` commands.

## Design constraints

Keep search and parsing in-process. Remote aggregation runs `ah` over SSH on the host where the data lives.

To support an agent whose format an existing parser already reads, use `[agents.<name>]` in `~/.ahrc` instead of adding code. Add a parser under `src/agents/` only for a new format.

## Pull requests

- Merge a pull request from a feature branch into `main` by squashing (`gh pr merge --squash`), and confirm afterwards that CI on `main` passed.
- Merge a release pull request (`release/*`), or any pull request that bundles other pull requests, with a merge commit (`gh pr merge --merge`). Never squash it.

## Release

Only perform release work when explicitly requested. Create a `release/vX.Y.Z` branch from the latest `origin/main`, update the version in `Cargo.toml`, and open a PR targeting `main`. After the PR is merged into `main`, the workflows create the tag and GitHub Release, publish to crates.io (trusted publishing), and update the Homebrew tap. The publishing jobs run in the `release` environment and wait for the maintainer's approval in GitHub.
