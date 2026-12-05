#!/usr/bin/env bash
# Check the checked-in Cargo.lock against the RustSec advisory database.
# Vulnerabilities, unmaintained crates and yanked versions all fail the check.
# Justified exceptions go in .cargo/audit.toml; see docs/development.md.
set -euo pipefail

CARGO_AUDIT_VERSION=0.23.0

if [[ "$(cargo audit --version 2>/dev/null || true)" != "cargo-audit-audit ${CARGO_AUDIT_VERSION}" ]]; then
  cargo install cargo-audit --locked --version "${CARGO_AUDIT_VERSION}"
fi

# --deny warnings turns unmaintained, unsound and yanked findings into failures.
cargo audit --deny warnings --file Cargo.lock
