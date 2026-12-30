#!/usr/bin/env bash
# Verifies uat-core library feature boundaries without staged zvec native assets:
# 1. Dependency-graph isolation (cargo tree) for non-default feature sets.
# 2. cargo check across the library feature matrix plus minimal strict Clippy.
# 3. External consumer fixtures run with clean LD_LIBRARY_PATH and isolated HOME/config dirs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
unset ZVEC_LIB_DIR LD_LIBRARY_PATH
unset DEEPSEEK_API_KEY OPENAI_API_KEY ANTHROPIC_API_KEY GEMINI_API_KEY XAI_API_KEY KIMI_API_KEY OPENROUTER_API_KEY

core=(-p uat-core)

tree_has() {
  local pattern="$1"
  shift
  cargo tree --locked "${core[@]}" "$@" --prefix none | grep -E "$pattern" >/dev/null
}

assert_absent() {
  local pattern="$1"
  local label="$2"
  shift 2
  if tree_has "$pattern" "$@"; then
    echo "error: unexpected dependency matching '$pattern' in $label:" >&2
    cargo tree --locked "${core[@]}" "$@" --prefix none | grep -E "$pattern" >&2 || true
    exit 1
  fi
}

assert_present() {
  local pattern="$1"
  local label="$2"
  shift 2
  if ! tree_has "$pattern" "$@"; then
    echo "error: expected dependency matching '$pattern' missing from $label" >&2
    exit 1
  fi
}

echo "== Checking dependency-graph isolation on uat-core =="
no_default=(--no-default-features)
diff -u <(cargo tree --locked "${core[@]}") <(cargo tree --locked "${core[@]}" "${no_default[@]}")
assert_absent '(^| )zvec-rust ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )boa_engine ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )tokio-rusqlite ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )axum ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )rmcp ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )agent-client-protocol ' "default-features = false" "${no_default[@]}"
assert_absent '(^| )clap ' "default-features = false" "${no_default[@]}"

code_exec_args=("${no_default[@]}" --features code-exec)
assert_present '(^| )boa_engine ' "features = [code-exec]" "${code_exec_args[@]}"
assert_absent '(^| )zvec-rust ' "features = [code-exec]" "${code_exec_args[@]}"
assert_absent '(^| )tokio-rusqlite ' "features = [code-exec]" "${code_exec_args[@]}"

agent_ce_args=("${no_default[@]}" --features agent,code-exec)
assert_present '(^| )tokio-rusqlite ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_present '(^| )boa_engine ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_absent '(^| )zvec-rust ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_absent '(^| )axum ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_absent '(^| )rmcp ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_absent '(^| )clap ' "features = [agent,code-exec]" "${agent_ce_args[@]}"
assert_absent '(^| )agent-client-protocol ' "features = [agent,code-exec]" "${agent_ce_args[@]}"

echo "== Verifying the standalone uat-core archive =="
cargo package --locked --allow-dirty "${core[@]}"

echo "== Checking uat-core feature matrix (--locked) =="
for features in "" model code-exec mcp retrieval agent "agent,code-exec" serve acp cli; do
  echo "--- feature set: '${features:-<none>}' ---"
  args=(--locked --lib --no-default-features "${core[@]}")
  if [[ -n "$features" ]]; then
    args+=(--features "$features")
  fi
  cargo check "${args[@]}"
done
cargo check --locked --all-targets --no-default-features "${core[@]}" --features "agent,code-exec"
cargo check --locked --all-targets --no-default-features "${core[@]}" --features cli

echo "== Checking strict Clippy on minimal feature sets =="
cargo clippy --locked --all-targets --no-default-features "${core[@]}" -- -D warnings
cargo clippy --locked --all-targets --no-default-features "${core[@]}" --features code-exec -- -D warnings

echo "== Running external consumer fixtures (package uat-core, permissive license) =="
# Keep rustup/cargo toolchains and caches reachable when HOME points at a sentinel dir.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
sentinel="$(mktemp -d)"
trap 'rm -rf "$sentinel"' EXIT
export HOME="$sentinel/home"
export UAT_CONFIG_DIR="$sentinel/uat-config"
export XDG_CONFIG_HOME="$sentinel/xdg-config"
export XDG_DATA_HOME="$sentinel/xdg-data"
export XDG_CACHE_HOME="$sentinel/xdg-cache"
mkdir -p "$HOME" "$UAT_CONFIG_DIR" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME"

fixture_target="$root/target/library-fixtures"
export CARGO_TARGET_DIR="$fixture_target"
for fixture in embed-base embed-code-exec embed-model embed-agent; do
  echo "--- fixture: $fixture ---"
  cargo run --manifest-path "tests/fixtures/$fixture/Cargo.toml" --quiet
done

leftovers="$(find "$HOME" "$UAT_CONFIG_DIR" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" -mindepth 1 2>/dev/null || true)"
if [[ -n "$leftovers" ]]; then
  echo "error: fixtures wrote files into isolated config/data directories:" >&2
  echo "$leftovers" >&2
  exit 1
fi

echo "All uat-core feature checks and external fixtures passed."
