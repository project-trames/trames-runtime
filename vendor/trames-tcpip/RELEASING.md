# Publishing the workspace

Run **Actions → Publish crates → Run workflow** on `main` with `dry_run` checked
(the default). This tests the workspace and verifies both packaged crates
without requesting a publishing token. To run the same checks locally, use
stable Rust from a clean checkout.

```sh
RUSTUP_TOOLCHAIN=stable python3 .github/check-release.py
cargo +stable test --workspace --locked
cargo +stable publish --workspace --locked --dry-run
```

Before tagging, verify the API job on the same commit. To run it locally
use a checkout with the `v0.20.1` tag and follow the [API check](docs/api.md).
The job covers default and all-feature builds separately.

## First publication only

[Trusted Publishing](https://crates.io/docs/trusted-publishing) requires an
existing crate. After approving the first release, a maintainer should use
`cargo login` locally with a crates.io API token authorized to publish new
crates, then run `cargo +stable publish --workspace --locked` from the verified
commit. Cargo publishes `trames-tcpip-wire` before `trames-tcpip-core`.
Revoke the temporary token after use. Do not store it in GitHub Actions.

Configure a GitHub trusted publisher in the crates.io settings of **each**
crate. Use repository owner `project-trames`, repository `trames-tcpip`,
workflow filename `publish.yml` and environment `release`.
Do not push a release tag for a version already uploaded manually.

## Subsequent releases

1. Bump the workspace version in `Cargo.toml` and the exact wire dependency
   in `crates/trames-tcpip-core/Cargo.toml`. Run `cargo +stable check --workspace`
   to refresh `Cargo.lock`. Commit the changes together.
2. Verify the commit on `main` with the manual dry run above.
3. Push a tag named `v<workspace-version>` at that commit. The workflow checks
   the tag, tests and packages both crates, then uses a short-lived crates.io
   token to publish them. Alternatively, run the workflow on `main` with
   `dry_run` unchecked to publish directly. Choose one trigger per version.
