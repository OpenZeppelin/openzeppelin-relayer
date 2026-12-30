#!/usr/bin/env bash
# Runs the integration tests against a real relayer on a throwaway local stack.
#
#   scripts/run-e2e.sh                          # everything, in-memory storage
#   scripts/run-e2e.sh --storage redis          # everything, Redis storage
#   scripts/run-e2e.sh scenarios::              # only tests whose name contains this
#   scripts/run-e2e.sh --coverage               # also report which relayer code ran
#   scripts/run-e2e.sh --keep                   # leave the stack up afterwards
#   scripts/run-e2e.sh stop                     # stop a stack left up by --keep
#
# Starts Redis, Anvil and the relayer on free ports, so it does not touch services
# you already run. Everything it writes goes to target/e2e/<storage>/, so one run per
# storage type can go on at the same time. No Docker, no secrets, no testnet.
# Needs: cargo, redis-server, anvil and cast (Foundry), node, pnpm, jq, curl, openssl.
#
# Exit codes: 0 all tests passed, 1 a test failed, 2 the stack could not be set up.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
work="$root/target/e2e/${REPOSITORY_STORAGE_TYPE:-in_memory}"
network="localhost-anvil"

log() { printf '[e2e] %s\n' "$*" >&2; }
die() {
  log "$*"
  exit 2
}

# --- process control ----------------------------------------------------------

# True while the process this script recorded runs. The command is compared as well,
# because the system may have given the id of an exited process to another program.
alive() {
  local program="$1"
  case "$1" in
    relayer) program=openzeppelin-relayer ;;
    redis) program=redis-server ;;
  esac
  [[ -s "$work/$1.pid" && "$(ps -p "$(cat "$work/$1.pid")" -o args= 2>/dev/null)" == *"$program"* ]]
}

stop_process() {
  local name="$1" signal="${2:-TERM}" pid
  alive "$name" || return 0
  pid="$(cat "$work/$name.pid")"
  kill "-$signal" "$pid" 2>/dev/null || true
  for _ in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  kill -KILL "$pid" 2>/dev/null || true
  : >"$work/$name.pid"
}

stop_stack() {
  stop_process relayer
  stop_process anvil
  stop_process redis
}

wait_until() {
  local what="$1" seconds="$2"
  shift 2
  for _ in $(seq $((seconds * 5))); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  log "$what did not become ready within ${seconds}s"
  return 1
}

relayer_healthy() {
  alive relayer && curl -sf -H "Authorization: Bearer $API_KEY" "$RELAYER_BASE_URL/api/v1/health"
}

relayer_healthy_or_dead() { ! alive relayer || relayer_healthy; }

# Reads its whole configuration from stack.env, so a restart is identical to the
# first start apart from RESET_STORAGE_ON_START.
start_relayer() {
  RESET_STORAGE_ON_START="$1" nohup "$RELAYER_BIN" >>"$work/relayer.log" 2>&1 &
  echo $! >"$work/relayer.pid"
  # Stops waiting as soon as the process has exited.
  wait_until "the relayer" 90 relayer_healthy_or_dead && alive relayer || {
    tail -n 40 "$work/relayer.log" >&2
    die "the relayer did not start (full log: $work/relayer.log)"
  }
}

load_stack_env() {
  [[ -f "$work/stack.env" ]] || die "no stack is running"
  set -a
  # shellcheck source=/dev/null
  source "$work/stack.env"
  set +a
}

case "${1:-}" in
  stop)
    for work in "$root"/target/e2e/*/; do stop_stack; done
    exit 0
    ;;
  crash-relayer)
    # Called by the restart scenarios. SIGKILL, because a crash does not run
    # shutdown hooks. Coverage data is only written on a clean exit.
    # A killed relayer cannot stop its plugin processes, so they are stopped here.
    load_stack_env
    children="$(pgrep -P "$(cat "$work/relayer.pid")" || true)"
    stop_process relayer "$([[ -n "${LLVM_PROFILE_FILE:-}" ]] && echo TERM || echo KILL)"
    for child in $children; do kill "$child" 2>/dev/null || true; done
    start_relayer false
    exit 0
    ;;
esac

# --- arguments ----------------------------------------------------------------

storage=in_memory
coverage=false
keep=false
test_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --storage)
      storage="${2:-}"
      shift
      ;;
    --coverage) coverage=true ;;
    --keep) keep=true ;;
    -h | --help)
      sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) test_args+=("$1") ;;
  esac
  shift
done
[[ "$storage" == in_memory || "$storage" == redis ]] || die "--storage must be in_memory or redis"
work="$root/target/e2e/$storage"

for tool in cargo redis-server redis-cli anvil cast node pnpm jq curl openssl; do
  command -v "$tool" >/dev/null || die "$tool is not installed (see tests/integration/README.md)"
done

# --- build --------------------------------------------------------------------

target_dir="${CARGO_TARGET_DIR:-$root/target}"
if $coverage; then
  # Separate target directory: instrumented objects must not mix with normal ones.
  target_dir="$root/target/e2e-coverage"
  RUSTFLAGS="${RUSTFLAGS:-} -C instrument-coverage" LLVM_PROFILE_FILE=/dev/null \
    CARGO_TARGET_DIR="$target_dir" cargo build --locked --bin openzeppelin-relayer || die "the relayer did not build"
else
  cargo build --locked --bin openzeppelin-relayer || die "the relayer did not build"
fi
cargo test --locked --features integration-tests --test integration --no-run || die "the tests did not build"
if [[ ${#test_args[@]} -gt 0 ]]; then
  cargo test --quiet --locked --features integration-tests --test integration -- --list "${test_args[@]}" 2>/dev/null |
    grep ': test$' >/dev/null || die "no test name contains: ${test_args[*]}"
fi
[[ -d plugins/node_modules ]] || (cd plugins && pnpm install --frozen-lockfile) || die "plugin dependencies did not install"

# --- stack --------------------------------------------------------------------

trap 'die "the stack could not be set up"' ERR
stop_stack
rm -rf "${root:?}/target/e2e/${storage:?}"
mkdir -p "$work/config/keys" "$work/networks"
if ! $keep; then trap stop_stack EXIT; fi

read -r redis_port anvil_port relayer_port metrics_port < <(node -e '
  const net = require("net");
  const servers = [0, 0, 0, 0].map(() => net.createServer().listen(0, "127.0.0.1"));
  Promise.all(servers.map((s) => new Promise((done) => s.on("listening", done)))).then(() => {
    console.log(servers.map((s) => s.address().port).join(" "));
    servers.forEach((s) => s.close());
  });')

nohup redis-server --port "$redis_port" --bind 127.0.0.1 --save '' --appendonly no >"$work/redis.log" 2>&1 &
echo $! >"$work/redis.pid"
nohup anvil --port "$anvil_port" --chain-id 31337 --block-time 1 >"$work/anvil.log" 2>&1 &
echo $! >"$work/anvil.pid"
anvil_url="http://127.0.0.1:$anvil_port"
wait_until "Redis" 20 redis-cli -p "$redis_port" ping || die "see $work/redis.log"
wait_until "Anvil" 20 cast chain-id --rpc-url "$anvil_url" || die "see $work/anvil.log"

# Account 0 of Anvil's public development mnemonic, funded at genesis.
cast wallet import anvil-test.json --keystore-dir "$work/config/keys" --unsafe-password test \
  --mnemonic "test test test test test test test test test test test junk" >/dev/null ||
  die "could not create the signer keystore"

# Counter from tests/integration/contracts, precompiled so no solc download is needed.
counter=0x5FbDB2315678afecb367f032d93F642f64180aa3
cast rpc --rpc-url "$anvil_url" anvil_setCode "$counter" \
  "$(tr -d '[:space:]' <tests/integration/contracts/Counter.runtime.hex)" >/dev/null || die "could not install the test contract"

# The repository's networks, with the Anvil entry pointed at this run's node. Status
# checks run as often as the relayer allows, to keep the tests short.
cp config/networks/*.json "$work/networks/"
jq --arg url "$anvil_url" '.networks[0] += {
    rpc_urls: [$url], status_check: {initial_delay_seconds: 1, retry_delay_seconds: 5}
  }' config/networks/local-anvil.json >"$work/networks/local-anvil.json"
jq --arg keystore "$work/config/keys/anvil-test.json" --arg networks "$work/networks" \
  '.signers[0].config.path = $keystore | .networks = $networks' config/config.test.json >"$work/config/config.json"
jq -n --arg network "$network" --arg counter "$counter" '{networks: {($network): {
    network_name: $network, network_type: "evm", contracts: {simple_storage: $counter},
    min_balance: "0", enabled: true
  }}}' >"$work/registry.json"

{
  echo "RELAYER_BIN='$target_dir/debug/openzeppelin-relayer'"
  echo "HOST=127.0.0.1"
  echo "APP_PORT=$relayer_port"
  echo "METRICS_PORT=$metrics_port"
  echo "RELAYER_BASE_URL=http://127.0.0.1:$relayer_port"
  echo "API_KEY=$(openssl rand -hex 24)"
  echo "WEBHOOK_SIGNING_KEY=$(openssl rand -hex 24)"
  echo "STORAGE_ENCRYPTION_KEY=$(openssl rand -base64 32)"
  echo "KEYSTORE_PASSPHRASE=test"
  echo "REDIS_URL=redis://127.0.0.1:$redis_port"
  echo "REDIS_KEY_PREFIX=e2e"
  echo "REPOSITORY_STORAGE_TYPE=$storage"
  echo "CONFIG_DIR='$work/config'"
  echo "CONFIG_FILE_NAME=config.json"
  echo "ANVIL_RPC_URL=$anvil_url"
  echo "TEST_REGISTRY_PATH='$work/registry.json'"
  echo "CONFIG_PATH='$work/config/config.json'"
  echo "RATE_LIMIT_REQUESTS_PER_SECOND=1000"
  echo "RATE_LIMIT_BURST_SIZE=1000"
  echo "E2E_STACK_SCRIPT='$root/scripts/run-e2e.sh'"
  echo "MODE=local"
  echo "LOG_LEVEL=info"
  if $coverage; then echo "LLVM_PROFILE_FILE='$work/profraw/relayer-%p.profraw'"; fi
} >"$work/stack.env"
# The relayer runs plugins with ts-node from PATH; a global install is not required.
export PATH="$root/plugins/node_modules/.bin:$PATH"
load_stack_env
unset IN_DOCKER
start_relayer true
log "relayer ready at $RELAYER_BASE_URL ($storage storage), log: $work/relayer.log"

trap - ERR

# --- tests --------------------------------------------------------------------

# One at a time: scenarios pause mining, which would stall any test beside them.
status=0
env -u LLVM_PROFILE_FILE cargo test --locked --features integration-tests --test integration -- \
  --test-threads=1 ${test_args[@]+"${test_args[@]}"} || status=1

if [[ $status -ne 0 ]]; then
  log "tests failed; last relayer warnings and errors:"
  grep -E 'WARN|ERROR' "$work/relayer.log" | tail -n 40 >&2 || true
fi

if $coverage; then
  stop_process relayer
  tools="$(dirname "$(find "$(rustc --print sysroot)" -name llvm-profdata -type f | head -n 1)")"
  "$tools/llvm-profdata" merge -sparse "$work"/profraw/*.profraw -o "$work/relayer.profdata"
  "$tools/llvm-cov" export --format=lcov --instr-profile="$work/relayer.profdata" \
    "$RELAYER_BIN" --sources "$root/src" >"$work/coverage.lcov"
  "$tools/llvm-cov" report --instr-profile="$work/relayer.profdata" \
    "$RELAYER_BIN" --sources "$root/src" >"$work/coverage.txt"
  log "coverage of the running relayer: $work/coverage.txt, $work/coverage.lcov"
  tail -n 1 "$work/coverage.txt" >&2
fi

if $keep; then log "stack left running; stop it with: scripts/run-e2e.sh stop"; fi
exit "$status"
