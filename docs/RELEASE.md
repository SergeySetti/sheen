# Making a release

1. Set the new version in `Cargo.toml` (`[workspace.package]` and the `sheen-*` lines under
   `[workspace.dependencies]`), run `cargo check`, and merge that to `master` with green CI.
2. Trial run: `cargo publish --workspace --dry-run`.
3. Tag the merged commit and push the tag: `git tag v0.1.0 && git push origin v0.1.0`.
   `.github/workflows/release.yml` builds the 5 targets, tries each binary on generated dirty data,
   and creates the GitHub release with the archives, `SHA256SUMS` and `sheen.rb`.
4. Copy `sheen.rb` from the release to `Formula/sheen.rb` and merge it: this repository is its own
   Homebrew tap.
5. Publish to crates.io (needs `cargo login`; a published version can only be yanked, never
   replaced): `cargo publish --workspace`.
