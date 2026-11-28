#!/usr/bin/env bash
# Live-API smoke: hit a curated set of read-only endpoints via the just-built
# binary. Requires the user to be logged in (`fj auth login`). Designed for
# the pre-push hook when FJ_E2E=1.

set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

FJ="${FJ_BIN:-./target/release/fj}"
TEST_REPO="${FJ_E2E_REPO:-stephen/fj-cli-test}"
ADMIN="${FJ_E2E_ADMIN:-0}"

run() {
  printf '  • %s\n' "$*"
  "$@" >/dev/null
}

if [[ ! -x "$FJ" ]]; then
  echo "missing $FJ; run cargo build --release first" >&2
  exit 1
fi

echo "== auth =="
run "$FJ" auth status
run "$FJ" auth list
run "$FJ" auth group list

echo "== api =="
run "$FJ" api /version
run "$FJ" api /user

echo "== repo =="
run "$FJ" repo list -L 5
run "$FJ" repo view "$TEST_REPO"
run "$FJ" repo view "$TEST_REPO" --json

echo "== issue =="
run "$FJ" issue list -R "$TEST_REPO" --state all
run "$FJ" issue list -R "$TEST_REPO" --json
run "$FJ" issue list -R "$TEST_REPO" --state all --sort oldest
# These read one work item, so they need an existing issue or pull request
# number; the dependency and time lists also need those features enabled on
# the repo. Opt in with FJ_E2E_ISSUE=<number>.
if [[ -n "${FJ_E2E_ISSUE:-}" ]]; then
  run "$FJ" issue reaction list "$FJ_E2E_ISSUE" -R "$TEST_REPO"
  run "$FJ" issue dependency list "$FJ_E2E_ISSUE" -R "$TEST_REPO"
  run "$FJ" issue time list "$FJ_E2E_ISSUE" -R "$TEST_REPO"
fi

echo "== pr =="
run "$FJ" pr list -R "$TEST_REPO" --state all
run "$FJ" pr list -R "$TEST_REPO" --json

# The command modules below are intentionally excluded from unit-test
# coverage (see COV_IGNORE in the Makefile): they are thin handlers over the
# api layer. This smoke is the automated check that actually exercises them,
# so keep a read-only invocation here for every excluded command surface.
echo "== labels / milestones =="
run "$FJ" label list -R "$TEST_REPO"
run "$FJ" milestone list -R "$TEST_REPO"

echo "== branches / topics =="
run "$FJ" repo branches "$TEST_REPO"
run "$FJ" repo topics "$TEST_REPO"
run "$FJ" repo transfer view -R "$TEST_REPO"


echo "== commits / contents =="
run "$FJ" repo commit list -R "$TEST_REPO" -L 5
run "$FJ" repo contents -R "$TEST_REPO"
if [[ "$ADMIN" = "1" ]]; then
  echo "== variables (admin) =="
  run "$FJ" variable list -R "$TEST_REPO"
  # `run` discards stdout, so the token never reaches the log.
  run "$FJ" runner token -R "$TEST_REPO"
fi
if [[ "$ADMIN" = "1" ]]; then
  echo "== protect (admin) =="
  run "$FJ" protect list -R "$TEST_REPO"
  # Reads the account's orgs and repositories, so it needs a token with the
  # user and organization read scopes.
  run "$FJ" repo transfer list
fi

echo "== notifications (local mute list) =="
run "$FJ" status muted

echo "== actions =="
run "$FJ" workflow list -R "$TEST_REPO"
run "$FJ" run list -R "$TEST_REPO" -L 5

# A bounded wait on the newest pull request. Any outcome is fine (passed,
# failed, timed out, nothing reported); what must hold is that the wait itself
# works and says how it ended.
pr=$("$FJ" api "/repos/$TEST_REPO/pulls?state=all&page=1&limit=1" --jq '.0.number' 2>/dev/null || true)
if [[ "$pr" =~ ^[0-9]+$ ]]; then
  printf '  • %s\n' "$FJ pr checks $pr -R $TEST_REPO --watch --json --timeout 20s"
  rc=0
  out=$("$FJ" pr checks "$pr" -R "$TEST_REPO" --watch --json --interval 5 --timeout 20s --grace 10s) || rc=$?
  case "$rc" in
    0 | 1 | 6 | 7) ;;
    *) echo "pr checks --watch exited $rc" >&2; exit 1 ;;
  esac
  if ! grep -Eq '"outcome": "(success|failed|timeout|no_checks)"' <<<"$out"; then
    echo "pr checks --watch did not report an outcome" >&2
    exit 1
  fi
fi

echo "== search =="
run "$FJ" search repos "$TEST_REPO" -L 3
run "$FJ" search issues "is:issue" -L 3

echo "== profile =="
run "$FJ" profile view
run "$FJ" profile email list

# Instance administration needs an instance-admin token, so it is opt-in
# separately from the repo-admin checks above.
if [[ "${FJ_E2E_INSTANCE_ADMIN:-0}" = "1" ]]; then
  echo "== admin (instance admin) =="
  run "$FJ" admin settings
  run "$FJ" admin cron list -L 5
  run "$FJ" admin unadopted list -L 5
fi

echo "✓ e2e smoke passed against $TEST_REPO"
