#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# Gate for the open source build of Mononoke. In the checkout this script is
# in, it type-checks the workspace, runs the unit tests, then builds the
# binaries and runs the default group of integration tests against them. It
# prints one summary and exits non-zero if any step had a failure.
#
# The getdeps scratch path must already hold the dependencies and the Sapling
# client:
#
#   getdeps.py --scratch-path DIR build --only-deps --src-dir=. mononoke_integration
#
# Nothing is written there. Build output goes to the cargo target directory
# and logs to its oss-gate subdirectory. The tests run in a new directory under
# OSS_GATE_TMPDIR (default: TMPDIR, else /tmp), which must not be inside a
# repository: Sapling would adopt that repository as the tests' own.

set -u -o pipefail

usage() {
    cat <<EOF
Usage: $0 [options] GETDEPS_SCRATCH_PATH

  -j, --jobs N         parallel jobs for cargo (default: cargo's own)
  --test-jobs N        integration tests to run in parallel (default: 32, or
                       the number of CPUs if that is lower)
  --offline            pass --offline to cargo
  --dev                run the integration tests against a dev build instead
                       of a release build
  --skip-check         skip the type check
  --skip-unit          skip the unit tests
  --skip-integration   skip the integration tests

The integration tests use the git, git-lfs and other tools found on PATH
after the tools getdeps built.
EOF
}

cargo_jobs=()
cargo_offline=()
test_jobs=$(nproc 2>/dev/null || echo 32)
if [[ $test_jobs -gt 32 ]]; then test_jobs=32; fi
profile=release
run_check=1
run_unit=1
run_integration=1
scratch=

while [[ $# -gt 0 ]]; do
    case "$1" in
        -j | --jobs)
            cargo_jobs=(-j "$2")
            shift 2
            ;;
        --test-jobs)
            test_jobs="$2"
            shift 2
            ;;
        --offline)
            cargo_offline=(--offline)
            shift
            ;;
        --dev)
            profile=debug
            shift
            ;;
        --skip-check)
            run_check=0
            shift
            ;;
        --skip-unit)
            run_unit=0
            shift
            ;;
        --skip-integration)
            run_integration=0
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        -*)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            scratch="$1"
            shift
            ;;
    esac
done

if [[ -z "$scratch" ]]; then
    usage >&2
    exit 2
fi

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
mononoke="$repo/eden/mononoke"
getdeps=(python3 "$repo/build/fbcode_builder/getdeps.py" --scratch-path "$scratch")
cargo=("$mononoke/scripts/getdeps_cargo.py" --scratch-path "$scratch")
target="${CARGO_TARGET_DIR:-$mononoke/target}"
gate="$target/oss-gate"
logs="$gate/logs"
mkdir -p "$logs"

check_result="skipped"
unit_result="skipped"
integration_result="skipped"
failed=0

if [[ $run_check -eq 1 ]]; then
    echo "oss-gate: checking the workspace (log: $logs/check.log)"
    if "${cargo[@]}" check --workspace --all-targets --locked \
        "${cargo_jobs[@]}" "${cargo_offline[@]}" >"$logs/check.log" 2>&1; then
        check_result="ok"
    else
        check_result="FAILED, $(grep -c '^error' "$logs/check.log") errors"
        failed=1
    fi
fi

if [[ $run_unit -eq 1 ]]; then
    echo "oss-gate: running the unit tests (log: $logs/unit.log)"
    "${cargo[@]}" test --workspace --no-fail-fast --locked \
        "${cargo_jobs[@]}" "${cargo_offline[@]}" >"$logs/unit.log" 2>&1
    unit_status=$?
    unit_result="$(awk '/^test result:/ { p += $4; f += $6; i += $8 }
        END { printf "%d passed, %d failed, %d ignored", p, f, i }' "$logs/unit.log")"
    if [[ $unit_status -eq 0 ]]; then
        unit_result="ok, $unit_result"
    else
        unit_result="FAILED, $unit_result"
        failed=1
    fi
fi

# Print the names the test runner lists after its "Failed N tests" lines.
failed_tests() {
    awk '/^(Failed|Errored) [0-9]+ tests/ { on = 1; next }
        /^# Ran / { on = 0 }
        on && /^  test-/ { print $1 }' "$1" | sort -u | tr '\n' ' '
}

# Succeeds if the directory or one of its parents is a git or Sapling repository.
inside_repository() {
    local dir
    dir="$(cd "$1" && pwd -P)" || return 0
    while [[ "$dir" != / ]]; do
        if [[ -e "$dir/.git" || -e "$dir/.sl" || -e "$dir/.hg" ]]; then
            return 0
        fi
        dir="$(dirname "$dir")"
    done
    return 1
}

integration() {
    local build_args=(build --workspace --locked "${cargo_jobs[@]}" "${cargo_offline[@]}")
    if [[ "$profile" == release ]]; then build_args+=(--release); fi
    echo "oss-gate: building the binaries (log: $logs/build.log)"
    if ! "${cargo[@]}" "${build_args[@]}" >"$logs/build.log" 2>&1; then
        integration_result="FAILED, the binaries did not build"
        return 1
    fi
    if [[ ! -x "$scratch/installed/sapling/bin/hg" ]]; then
        integration_result="FAILED, no Sapling client in $scratch/installed/sapling"
        return 1
    fi

    local tmp_parent="${OSS_GATE_TMPDIR:-${TMPDIR:-/tmp}}"
    if inside_repository "$tmp_parent"; then
        integration_result="FAILED, not run: $tmp_parent is inside a repository (set OSS_GATE_TMPDIR)"
        return 1
    fi
    local tests_tmp
    tests_tmp="$(mktemp -d "$tmp_parent/oss-gate.XXXXXX")" || return 1

    # The layout run_tests_getdeps.py expects of a getdeps install directory.
    local stage="$gate/installed"
    rm -rf "$stage"
    mkdir -p "$stage/mononoke"
    ln -s "$target/$profile" "$stage/mononoke/bin"
    ln -s "$scratch/installed/sapling" "$stage/sapling"

    echo "oss-gate: running the integration tests (log: $logs/integration.log)"
    (
        eval "$("${getdeps[@]}" env --src-dir="$repo" mononoke_integration 2>/dev/null)"
        # The tests only talk to localhost.
        unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY
        export TMPDIR="$tests_tmp" GETDEPS_BUILD=1
        PYTHON_SYS_EXECUTABLE="$(python3 "$repo/eden/scm/contrib/pick_python.py" python3)"
        export PYTHON_SYS_EXECUTABLE
        cd "$mononoke/tests/integration" || exit 1
        rm -f "$repo"/eden/scm/tests/.test*
        "$PYTHON_SYS_EXECUTABLE" ./run_tests_getdeps.py local "$stage" \
            --jobs "$test_jobs" >"$logs/integration.log" 2>&1 && exit 0
        # As the getdeps test target does, give the failed tests one more run.
        "$PYTHON_SYS_EXECUTABLE" ./run_tests_getdeps.py local "$stage" \
            --jobs "$test_jobs" --rerun-failed >"$logs/integration-rerun.log" 2>&1
    )
    local status=$?
    # The tests run from the checkout and leave bytecode caches next to them.
    find "$mononoke/tests/integration" -name __pycache__ -type d -prune -exec rm -rf {} +
    if [[ $status -eq 0 ]]; then
        rm -rf "$tests_tmp"
    else
        echo "oss-gate: test files kept in $tests_tmp"
    fi
    local first
    first="$(grep -E '^# Ran [0-9]+ tests' "$logs/integration.log" | tail -1)"
    if [[ -z "$first" ]]; then
        integration_result="FAILED, the test runner did not finish (see the log)"
        return 1
    fi
    integration_result="${first#\# }"
    if [[ $status -eq 0 ]]; then
        if [[ -f "$logs/integration-rerun.log" ]]; then
            integration_result="ok, $integration_result all passed when run again: $(failed_tests "$logs/integration.log")"
        else
            integration_result="ok, $integration_result"
        fi
        return 0
    fi
    integration_result="FAILED, $integration_result still failing when run again: $(failed_tests "$logs/integration-rerun.log")"
    return 1
}

if [[ $run_integration -eq 1 ]]; then
    rm -f "$logs/integration.log" "$logs/integration-rerun.log"
    integration || failed=1
fi

echo
echo "== Mononoke open source gate: $(git -C "$repo" rev-parse --short HEAD 2>/dev/null) =="
echo "check:        $check_result"
echo "unit tests:   $unit_result"
echo "integration:  $integration_result"
if [[ $failed -eq 0 ]]; then
    echo "result:       PASSED"
else
    echo "result:       FAILED (logs in $logs)"
fi
exit $failed
