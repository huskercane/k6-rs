# Publishing k6-rs

## Release checks

Start from the reviewed default branch after the runtime and packaging changes have merged. Check that the workspace and local dependency versions in Cargo.toml match the intended tag. Add notes at `docs/releases/vX.Y.Z.md`. Run these checks in a clean checkout with the pinned Rust toolchain.

```sh
cargo test --locked --workspace
cargo test --locked --release -p k6-rs --test http_pool -- --include-ignored
cargo build --locked --release -p k6-rs
target/release/k6-rs --version
target/release/k6-rs run examples/quickstart.js
cargo package --workspace --exclude k6-conformance
```

Confirm six passing checks. Use a fresh target directory when verifying multiple builds of the same version to avoid stale local registry dependencies.

## Distribution

1. Push the reviewed release tag. The Release workflow builds five archives, `SHA256SUMS` and a Homebrew formula for stable versions. Check the public release notes and all digests.
2. In a clean [tap checkout](https://github.com/huskercane/homebrew-tap), download the generated formula with `gh release download v0.6.0 --repo huskercane/k6-rs --pattern k6-rs.rb --dir Formula --clobber` using the new tag. Inspect the diff and test the formula before committing and pushing to the tap. Verify `brew install huskercane/tap/k6-rs` on a clean system.
3. The Container workflow tests Linux arm64 and amd64 and pushes a versioned image to GHCR for release tags. Check package visibility and confirm an anonymous pull before advertising the registry. Run the example from the repository root.

   ```sh
   docker run --rm --read-only --network none -v "$PWD/examples:/scripts:ro" ghcr.io/huskercane/k6-rs:0.6.0 run quickstart.js
   ```

4. For crates.io, confirm name availability or ownership and sign in as the intended publisher. Publish the packages in dependency order with `cargo publish --locked -p k6-core`, then `k6-js`, then `k6-rs`, waiting for each dependency to be indexed. Verify `cargo install --locked k6-rs` from an empty install root before adding it to the quick start. The conformance harness stays private.
5. Update the version references in the README and guides. Keep historical benchmark versions pinned to the tested commits.

## Documentation

Serve a preview with `python3 -m http.server 8080 --bind 127.0.0.1 --directory site`. Check internal links, the offline script and the sitemap. Run `scripts/publish-site.sh` from the reviewed checkout to publish the committed site directory to the gh-pages branch. Verify the [homepage](https://huskercane.github.io/k6-rs/), [article](https://huskercane.github.io/k6-rs/blog/) and [sitemap](https://huskercane.github.io/k6-rs/sitemap.xml) after the Pages build succeeds.
