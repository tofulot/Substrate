# Development and releases

## Getting started

On macOS, install Node.js 22.12 or newer (CI uses Node.js 24), a stable Rust toolchain, Git, and ripgrep. Install ripgrep with `brew install ripgrep` and the Xcode Command Line Tools with `xcode-select --install` if needed. Install Python 3 to run the integration tests and context evaluations.

```sh
npm ci
npm run dev
```

`npm run dev` builds the debug Rust server and starts Electron with Vite. In **Settings**, save a Subquadratic API key with access to SubQ Savant. **Test connection** checks the models available to that key. For development, the harness also accepts `SUBQ_API_KEY` and `BRAVE_SEARCH_API_KEY` from the environment.

## Build commands

| Command | Output |
| --- | --- |
| `npm run build` | Electron bundles in `out/` and the release Rust server in `target/release/` |
| `npm run package:mac` | An unpacked macOS app in `release/` |
| `npm run dist:mac` | A macOS DMG in `release/` |

Run the packaging commands on the target Mac architecture. The app bundle includes the Rust server and ripgrep. Packaging copies the ripgrep named by `SUBSTRATE_RG`, or else the first `rg` on your PATH, and fails if it links to anything other than macOS system libraries. Homebrew's ripgrep links to Homebrew's PCRE2, so for local distribution builds on Apple Silicon use the same portable upstream binary as CI, verified by checksum:

```sh
bash scripts/install-ci-ripgrep.sh
SUBSTRATE_RG="$PWD/.cache/substrate-ripgrep/ripgrep-15.2.0-aarch64-apple-darwin/rg" npm run dist:mac
```

The app is unsigned and unnotarized with the current packaging configuration.

On Apple Silicon, open the unpacked app with `open release/mac-arm64/Substrate.app`.

## Tests

```sh
npm run check
npm test
node --test tests/release.test.mjs
npx --no-install electron-vite build
npm run test:desktop
```

`npm run check` checks Electron import boundaries, Rust formatting, Clippy, and TypeScript. `npm test` runs Rust unit tests and Python integration tests against the real Rust server. The desktop smoke test starts Electron and the Rust server and saves screenshots under `test-results/`. To smoke-test a packaged build, set `SUBSTRATE_TEST_EXECUTABLE` to the executable inside its app bundle.

These tests use local HTTP fixtures for SubQ streaming and the Decisions API. They exercise the provider contract, context selection, tool approvals, cancellation, persistence, and desktop IPC without an API key.

The [pull request workflow](../.github/workflows/pr-checks.yml) runs source and harness checks and the release metadata tests on every PR. It skips the Electron build and desktop smoke test when changes are limited to `README.md`, `docs/`, and `.github/readme/`. Failed desktop runs upload any screenshots they captured.

## Dependency advisories

The [Rust advisories workflow](../.github/workflows/rust-advisories.yml) checks the checked-in `Cargo.lock` against the [RustSec advisory database](https://rustsec.org/) with `cargo audit`. It runs on pull requests that change Cargo manifests, the lockfile or the audit setup, on pushes to `main`, and every Monday, because new advisories are published against lockfiles that have not changed. The release workflow runs the same check before it builds. Run it locally with:

```sh
bash scripts/audit-rust.sh
```

Vulnerabilities, unmaintained crates, unsound crates and yanked versions all fail the check. When it fails:

1. Update the affected crate with `cargo update -p <crate>`, or move the direct dependency that pulls it in to a release that no longer uses the affected version. Raise the version requirement in `Cargo.toml` when an older version must not be selected again.
2. For an unmaintained crate, replace it with a maintained alternative or remove the use.
3. Only if no fix is available yet, and the advisory has been reviewed for reachability in Substrate, add its ID to `ignore` in [`.cargo/audit.toml`](../.cargo/audit.toml). Give it a comment with the reason, who reviewed it, and the issue that tracks removing the exception.

## Context evaluation

Run the scripted evaluation locally or use **Actions → Context evaluation → Run workflow** on GitHub.

```sh
npm run eval:context
npm run --silent eval:context -- --live --modes local snap auto --repeats 3 > context-report.json
npm run --silent eval:context -- --generator codex --model MODEL_ID --modes local --repeats 3 --jobs 3 --timeout 240 > codex-report.json
```

The scripted evaluation exercises retrieval, promotion of files missed by context selection, and edit approval. Live SubQ evaluation uses `SUBQ_API_KEY` and API credits. For the Codex comparison, use an authenticated Codex CLI and replace `MODEL_ID` with the Codex model to evaluate. The CLI supplies structured generation turns from a temporary directory with its built-in shell and web tools disabled. Substrate runs the same tasks with its local selector and tool approval rules. The desktop app uses Subquadratic.

The suite runs three lookups and two edits on small and large fixture repositories. Each run starts with a fresh workspace and conversation. The report tracks answer or file correctness, verification after the last edit, retrieval stages, calls, timing, and provider-reported input tokens.

## GitHub releases

The [Release macOS workflow](../.github/workflows/release.yml) publishes an Apple Silicon DMG, ZIP, and `SHA256SUMS.txt` for a matching version tag. It runs release metadata tests and version validation before building, then runs source checks, Rust and integration tests, a packaged-app smoke test, and installer integrity checks before publishing.

Set the same version in `package.json`, `package-lock.json`, and `[workspace.package]` in `Cargo.toml`. For example, to prepare version `0.4.0`:

```sh
npm version 0.4.0 --no-git-tag-version
# Set workspace.package.version to "0.4.0" in Cargo.toml.
cargo check --workspace
node scripts/release-info.mjs
```

`cargo check` updates crate versions in `Cargo.lock`. Commit the four version files, tag the commit `v0.4.0`, and push the commit and tag. Prerelease tags such as `v0.4.0-rc.1` publish GitHub prereleases. The workflow can resume an interrupted draft on a rerun and leaves published releases intact. Publishing uses GitHub's built-in token.

For a build without publishing, run **Actions → Release macOS → Run workflow** or `gh workflow run release.yml --ref main`. Manual runs save build artifacts for 14 days. Failed desktop tests upload available diagnostics.
