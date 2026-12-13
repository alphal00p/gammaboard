#!/usr/bin/env bash
set -euo pipefail
package="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$package/../../.." && pwd)"
output=""
forward=()
while (($#)); do
  case "$1" in
    --output) output="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: ./reproduce.sh [--output DIR] [--samples N] [--mode both|padded|explicit] [--seed N] [--keep-instance]"
      exit 0 ;;
    *) forward+=("$1"); shift ;;
  esac
done
if [[ -z "$output" ]]; then output="$package/results/$(date -u +%Y%m%dT%H%M%SZ)-$$"; fi
mkdir -p "$output"
output="$(cd "$output" && pwd)"
if [[ -n "$(ls -A "$output")" ]]; then echo "Output must be empty: $output" >&2; exit 2; fi
cd "$package"
for program in cargo rustc python3 cc make m4 pkg-config; do
  command -v "$program" >/dev/null || { echo "Missing native prerequisite: $program" >&2; exit 2; }
done
if ! command -v pg_ctl >/dev/null && command -v pg_config >/dev/null; then
  export PATH="$(pg_config --bindir):$PATH"
fi
command -v pg_ctl >/dev/null || { echo "Add PostgreSQL's bin directory to PATH (pg_ctl and initdb required)." >&2; exit 2; }
[[ "$(rustc --version)" == 'rustc 1.99.0 '* ]] || { echo "Use Rust 1.99.0, as pinned in rust-toolchain.toml." >&2; exit 2; }
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
# Explicit local build directories also avoid global Cargo cache-layout overrides.
CARGO_TARGET_DIR="$package/target/adapter" CARGO_BUILD_BUILD_DIR="$package/target/build-adapter" \
  cargo test --manifest-path "$package/Cargo.toml" --locked --release
CARGO_TARGET_DIR="$package/target/adapter" CARGO_BUILD_BUILD_DIR="$package/target/build-adapter" \
  cargo build --manifest-path "$package/Cargo.toml" --locked --release
CARGO_TARGET_DIR="$package/target/service" CARGO_BUILD_BUILD_DIR="$package/target/build-service" \
  cargo build --manifest-path "$root/Cargo.toml" --locked --release --workspace --bins --no-default-features
if [[ ! -x "$package/.venv/bin/python" ]]; then python3 -m venv "$package/.venv"; fi
"$package/.venv/bin/python" -m pip install --disable-pip-version-check -r "$package/requirements.txt"
# The checker imports the Python SDK from this checkout; -e builds its Rust module there.
"$package/.venv/bin/python" -m pip install --disable-pip-version-check -e "$root/process_api/python"
exec "$package/.venv/bin/python" "$package/reproduce.py" --output "$output" "${forward[@]}"
