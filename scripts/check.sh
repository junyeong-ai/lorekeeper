#!/usr/bin/env bash
# Every gate CI runs that this machine can answer, in one command, failing on the first that does.
#
# The gates are the same invocations `.github/workflows/ci.yml` uses, so a green run here is
# the answer CI gives for each of them. Running them by hand and reading the output is not: a
# `cargo doc | grep -c error` prints a number and exits 0, and a non-zero count read as
# informational shipped a broken doc build twice.
#
# `gate` names the ci.yml job each step stands for, and `ci_only` names a job only CI runs, with
# why. `every_ci_gate_is_run_or_declared_ci_only` compares both against the workflow, so a job
# added there is a failing test until it is answered — the claim in the line above is a promise,
# and it was false for five of ten jobs before anything compared them.
set -euo pipefail

cd "$(dirname "$0")/.."

current=""
started=$SECONDS
finish_gate() {
  [ -z "$current" ] || printf '\033[2m  %s took %ds\033[0m\n' "$current" $((SECONDS - started)) >&2
}
gate() {
  finish_gate
  current=$1
  started=$SECONDS
  printf '\n\033[1m▸ %s\033[0m\n' "$1" >&2
}
ci_only() { printf '\033[2m· %s — %s\033[0m\n' "$1" "$2" >&2; }

gate fmt
cargo fmt --all --check
taplo fmt --check

gate clippy
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings

gate test
# INSTA_UPDATE pinned: inherited from the environment, `always` makes a changed snapshot
# rewrite itself and pass, so the gate would report green on a contract nobody read. Accepting
# a deliberate change stays a separate, explicit `cargo insta accept`.
# Proxy variables cleared: tests serve HTTP on loopback, and an inherited proxy whose NO_PROXY
# omits loopback intercepts those requests. CI runs without one; later gates keep the proxy.
env -u HTTP_PROXY -u HTTPS_PROXY -u ALL_PROXY -u http_proxy -u https_proxy -u all_proxy \
  INSTA_UPDATE=no cargo nextest run --locked --workspace --all-targets --no-fail-fast
cargo test --locked --workspace --doc

gate nodex
bash scripts/check-nodex.sh

gate shell
bash -n scripts/*.sh
shellcheck --severity=warning scripts/*.sh
actionlint
# zizmor's online audits need a GitHub token, as CI passes its own: the environment's, else
# gh's. With neither, zizmor says it ran offline.
if [ -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}${ZIZMOR_GITHUB_TOKEN:-}" ] &&
  token=$(gh auth token 2>/dev/null) && [ -n "$token" ]; then
  GH_TOKEN=$token zizmor .
else
  zizmor .
fi

gate doc
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --all-features

gate msrv
python3 - <<'PY'
import tomllib
from pathlib import Path
manifest = tomllib.loads(Path("Cargo.toml").read_text())
toolchain = tomllib.loads(Path("rust-toolchain.toml").read_text())
supported = manifest["workspace"]["package"]["rust-version"]
pinned = toolchain["toolchain"]["channel"]
if supported != pinned:
    raise SystemExit(f"supported Rust {supported} differs from pinned toolchain {pinned}")
print(f"Clippy checks all targets/features with supported Rust {supported}")
PY

gate audit
cargo audit --deny warnings

gate deny
cargo deny check

gate machete
cargo machete

finish_gate
ci_only windows "needs a Windows C toolchain for blake3 and aws-lc-sys; CI's job is the only one that answers"
ci_only build "compiles the code the gates above already built, optimized per shipped target; the release workflow runs it on the tag before publishing"

printf '\n\033[32m✓ every gate passed in %ds\033[0m\n' "$SECONDS" >&2
