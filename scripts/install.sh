#!/usr/bin/env sh
set -eu
command -v cargo >/dev/null || { echo 'Install Rust/Cargo first.' >&2; exit 1; }
command -v git >/dev/null || { echo 'Install Git first.' >&2; exit 1; }
command -v gh >/dev/null || { echo 'Install GitHub CLI first.' >&2; exit 1; }
cargo install --path crates/gitpilot-cli --force --locked
echo 'Next: gitpilot auth login'
echo 'Then: gitpilot'
