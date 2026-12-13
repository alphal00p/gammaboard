#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-core}"
case "$mode" in
    core|physics|deployment|container|all) (($# <= 1)) ;;
    recovery) (($# <= 2)) ;;
    *) echo 'usage: scripts/test_e2e.sh [core | recovery [SEEDS] | physics | deployment | container | all]' >&2; exit 2 ;;
esac
if [[ "$mode" == recovery ]]; then
    export GAMMABOARD_RECOVERY_SEEDS="${2:-${GAMMABOARD_RECOVERY_SEEDS:-17,41}}"
    [[ "$GAMMABOARD_RECOVERY_SEEDS" =~ ^[0-9]+(,[0-9]+)*$ ]] || { echo 'SEEDS must be comma-separated unsigned integers' >&2; exit 2; }
fi
profile="${GAMMABOARD_TEST_PROFILE:-dev-optim}"
export GAMMABOARD_PROCESS_PYTHON="${GAMMABOARD_PROCESS_PYTHON:-python3}"
export GAMMABOARD_E2E_OUTPUT="${GAMMABOARD_E2E_OUTPUT:-$PWD/target/e2e}"
if [[ "$mode" == core || "$mode" == recovery || "$mode" == all ]]; then
    "$GAMMABOARD_PROCESS_PYTHON" -m unittest discover -s tests/fixtures
fi
# The physics adapters run the native GammaLoop backend, which is off by default.
features=()
if [[ "$mode" == physics || "$mode" == all ]]; then features=(--features gammaloop); fi
# The integration harness invokes both workspace binaries, including the gb client.
cargo build --locked --profile "$profile" "${features[@]}" --workspace --bins
# An explicitly supplied database is external to the managed local deployment.
# E2Es create and migrate private databases on this server (CREATE DATABASE needed).
if [[ -z "${GAMMABOARD_TEST_DATABASE_URL:-}" ]]; then
    cargo run --locked -q --profile "$profile" "${features[@]}" --bin gammaboard -- --instance gammaboard.toml start db
    export GAMMABOARD_TEST_DATABASE_URL
    GAMMABOARD_TEST_DATABASE_URL=$(python3 -c 'import tomllib; from urllib.parse import quote; d=tomllib.load(open("gammaboard.toml","rb"))["database"]; print(d.get("url") or "postgresql://%s@%s:%s/%s" % (quote(d.get("user","postgres")), d.get("host","127.0.0.1"), d.get("port",5400), quote(d.get("name","gammaboard"))))')
fi
run_tests() {
    cargo test --locked --profile "$profile" "${features[@]}" --test full_stack_cli "$@" \
        -- --ignored --nocapture --test-threads="${GAMMABOARD_E2E_TEST_THREADS:-2}" "${exclusions[@]}"
}
exclusions=()
# --skip matches substrings, so no other e2e module name may end in "adapters".
case "$mode" in
    core) exclusions=(--skip adapters::); run_tests ;;
    recovery) run_tests recovery::recovery_state_machine ;;
    physics)
        exclusions=(--skip rust_apptainer)
        run_tests adapters:: ;;
    deployment)
        cargo test --locked --profile "$profile" "${features[@]}" --test local_instance_cli -- --include-ignored --test-threads=1
        ;;
    container) run_tests adapters::full_stack_cli_rust_apptainer ;;
    all) run_tests ;;
esac
if [[ "$mode" == core || "$mode" == all ]]; then
    cargo test --locked --profile "$profile" "${features[@]}" --test process_api -- --ignored --nocapture
fi
printf 'E2E evidence: %s\n' "$GAMMABOARD_E2E_OUTPUT"
