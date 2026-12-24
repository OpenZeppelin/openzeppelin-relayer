# Integration Testing Guide

This guide covers how to run, create, and maintain integration tests for the OpenZeppelin Relayer.

## Table of Contents

- [Quick Start](#quick-start)
- [Prerequisites](#prerequisites)
- [Configuration](#configuration)
- [Running Tests](#running-tests)
- [Writing Tests](#writing-tests)
- [Test Structure](#test-structure)
- [Test Registry](#test-registry-registryjson)
- [Troubleshooting](#troubleshooting)
- [CI Integration](#ci-integration)

---

## Quick Start

### Local stack (default)

```bash
scripts/run-e2e.sh                       # everything, in-memory storage, about 5 minutes
scripts/run-e2e.sh --storage redis       # everything, Redis storage, about 9 minutes
scripts/run-e2e.sh scenarios::outages    # only tests whose name contains this
scripts/run-e2e.sh --coverage            # also report which relayer code ran
```

The script builds the relayer, starts Redis, Anvil and the relayer on free ports, runs
the tests and stops everything. It needs no configuration, Docker, secrets or testnet
funds. This is also what CI runs.

It needs `cargo`, `redis-server`, `anvil` and `cast` ([Foundry](https://getfoundry.sh)),
`node`, `pnpm`, `jq`, `curl` and `openssl`. On macOS: `brew install redis jq pnpm`.

Logs are in `target/e2e/<storage>/`. Use `--keep` to leave the stack running and look
around, and `scripts/run-e2e.sh stop` to stop it.

The Redis run is the more complete one: the restart and nonce drift tests need storage
that outlives the process.

### Local stack in Docker

Builds the production image and tests that. Slower, and needs a keystore and an env file:

```bash
# 1. One-time setup: create the Anvil keystore. Run `anvil` to see its private keys.
cast wallet import anvil-test.json \
  --private-key ANVIL_PRIVATE_KEY \
  --keystore-dir tests/integration/config/local/keys \
  --unsafe-password "test"

# 2. Copy and configure environment (any API key of 32 or more characters works, KEYSTORE_PASSPHRASE=test)
cp .env.integration.example .env.integration

# 3. Run tests
./scripts/run-integration-docker.sh
```

### Testnet Mode

For testing against live testnet networks:

```bash
# 1. Copy and configure environment
cp .env.integration.example .env.integration
# Edit .env.integration with your API key and passphrase

# 2. Copy and configure the testnet config
cp tests/integration/config/config.example.json tests/integration/config/testnet/config.json
cp tests/integration/config/registry.example.json tests/integration/config/testnet/registry.json
# Edit registry.json to enable the networks you want to test

# 3. Run tests via Docker
MODE=testnet ./scripts/run-integration-docker.sh
```

---

## Prerequisites

### Docker-based Testing

- Docker and Docker Compose
- `.env.integration` file configured
- Config files set up for your mode:
  - **Local Mode (Anvil)**: `tests/integration/config/local/config.json` (to start relayer) and `registry.json` (for test metadata)
  - **Testnet Mode**: `tests/integration/config/testnet/config.json` (to start relayer) and `registry.json` (for test metadata)
  - Copy from `config.example.json` and `registry.example.json` as needed
  - **Note**: Tests discover relayers via the API, not config files

See [Quick Start](#quick-start) for what `scripts/run-e2e.sh` needs.

---

## Configuration

### Environment Variables

Create `.env.integration` from the example:

```bash
cp .env.integration.example .env.integration
```

The `.env.integration` file is used **only for API keys and secrets**:

| Variable              | Description                        | Example                                |
| --------------------- | ---------------------------------- | -------------------------------------- |
| `API_KEY`             | Relayer API authentication key     | `ecaa0daa-f87e-4044-96b8-986638bf92d5` |
| `KEYSTORE_PASSPHRASE` | Password for local signer keystore | `your-secure-passphrase`               |
| `WEBHOOK_SIGNING_KEY` | Webhook signing key (UUID)         | `your-webhook-signing-key-here`        |
| `LOG_LEVEL`           | Logging verbosity                  | `info`                                 |

### Test Registry Setup

Create mode-specific `registry.json` from the example template:

```bash
# For Local Mode (Anvil with Docker)
cp tests/integration/config/registry.example.json tests/integration/config/local/registry.json

# For Testnet Mode
cp tests/integration/config/registry.example.json tests/integration/config/testnet/registry.json
```

The example file comes with all networks disabled by default (except `base-sepolia`). Enable the networks you want to test by setting `"enabled": true`.

> **Note:** Mode-specific `registry.json` files (`local/registry.json`, `testnet/registry.json`) are gitignored to allow local customization without affecting the repository.

### Relayer Discovery

**Tests automatically discover relayers by querying the running relayer's API** (`GET /api/v1/relayers`).

- **Single source of truth**: Tests discover what's actually running, not what's in config files
- **No duplication**: Eliminates the need for separate test-specific config files
- **Works everywhere**: Docker and standalone modes work identically
- The relayer must be running before tests start
- Tests filter relayers by network name and paused status

The `config.json` file is only used to **start the relayer service**, not by the tests themselves.

### Network Selection

**Network selection is controlled via mode-specific `registry.json` files**, not environment variables.

To enable or disable networks for testing, edit the `enabled` flag in the appropriate registry file:

- Local Mode: `tests/integration/config/local/registry.json`
- Testnet Mode: `tests/integration/config/testnet/registry.json`

```json
{
  "networks": {
    "sepolia": {
      "enabled": true // ✅ This network will run
    },
    "base-sepolia": {
      "enabled": true // ✅ This network will run
    },
    "bsc-testnet": {
      "enabled": false // ❌ This network will be skipped
    }
  }
}
```

Only networks with `"enabled": true` will be included in test runs.

### Test Logging

Test output is controlled by the `RUST_LOG` environment variable:

```bash
# Default: Show info-level logs from all test modules
cargo test --features integration-tests --test integration

# Show debug logs for more detail
RUST_LOG=debug cargo test --features integration-tests --test integration -- --nocapture

# Show only warnings and errors
RUST_LOG=warn cargo test --features integration-tests --test integration
```

**Note:** Use `--nocapture` flag to see logs in real-time during test execution.

### Local Signer

Test signer keystores are located in mode-specific directories:

- **Local Mode (Anvil)**: `tests/integration/config/local/keys/anvil-test.json`
- **Testnet Mode**: `tests/integration/config/testnet/keys/local-signer.json`

These are Ethereum keystore files encrypted with their respective passphrases.

To create a new signer keystore:

```bash
# For Local Mode (Anvil) - using cast wallet import
# Replace ANVIL_PRIVATE_KEY with one of Anvil's pre-funded account private keys.
# Anvil starts with 10 funded test accounts. Example (Account 0):
# Run `anvil` to see all available accounts and their private keys.
cast wallet import anvil-test \
  --private-key ANVIL_PRIVATE_KEY \
  --keystore-dir tests/integration/config/local/keys \
  --unsafe-password "PASSWORD"

# Rename to .json extension
mv tests/integration/config/local/keys/anvil-test \
   tests/integration/config/local/keys/anvil-test.json

# For Testnet Mode - using the recommended key generation tool
cargo run --example create_key -- \
  --password "DEFINE_YOUR_PASSWORD" \
  --output-dir tests/integration/config/testnet/keys \
  --filename local-signer.json
```

Then update the `KEYSTORE_PASSPHRASE` field in your `.env.integration` file with the password you used.

---

## Running Tests

### Via Docker

The Docker setup handles Redis, Relayer, and test execution automatically.

```bash
# Run all tests (MODE=local by default, MODE=testnet for testnets)
./scripts/run-integration-docker.sh

# Build images only
./scripts/run-integration-docker.sh build

# Stop services
./scripts/run-integration-docker.sh down

# View logs
./scripts/run-integration-docker.sh logs

# Open shell in test container
./scripts/run-integration-docker.sh shell

# Clean up everything
./scripts/run-integration-docker.sh clean
```

#### Testing Specific Networks

To test specific networks, edit `tests/integration/config/registry.json` and set `"enabled": true` only for the networks you want to test:

```json
{
  "networks": {
    "sepolia": {
      "enabled": true // Only this network will run
    },
    "base-sepolia": {
      "enabled": false // Disabled
    }
  }
}
```

---

## Writing Tests

### Where a test goes

```
tests/integration/
├── tests/
│   ├── scenarios/     # Behaviour on the local stack, checked on the chain
│   ├── evm/           # Smoke tests that run on every enabled network, testnets included
│   └── *_api.rs       # One file per REST resource
├── controls/          # Patches that break the relayer on purpose, see below
├── common/
│   ├── client.rs      # RelayerClient, one method per endpoint, and `expect_status`
│   ├── scenario.rs    # Isolated relayer per scenario
│   ├── anvil.rs       # Reads and steers the local node
│   ├── servers.rs     # RPC proxy with fault injection, webhook receiver
│   └── context.rs     # Runs an evm/ test on each network and relayer
├── config/            # Templates and mode-specific configuration
└── contracts/         # Test contracts (Foundry)
```

### Scenarios

A scenario states one promise the relayer makes and checks it independently of the
relayer. Each gets its own funded signer and relayer, so nonces and balances are exact:

```rust
#[tokio::test]
#[serial]
async fn transfer_reaches_the_recipient() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    let sent = relayer.send(transfer(&recipient, 7)).await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;

    s.assert_received(&recipient, 7).await; // asks the node, not the relayer
    relayer.cleanup().await;
}
```

- Assert the outcome on the chain. A `confirmed` status alone is the relayer's own claim.
- Assert exact statuses with `expect_status(result, StatusCode::BAD_REQUEST)`.
- Use `with_mining_paused` to hold a transaction in the mempool, `FaultProxy` for RPC
  failures, and `eventually` instead of a fixed sleep.
- A missing prerequisite must fail: call `missing_prerequisite("...")` before returning.
  `STRICT_E2E=false` turns these failures into skips.

### Negative controls

A test that cannot fail protects nothing. Each patch in `controls/` breaks one rule in
the relayer and names the scenario that must notice:

```bash
scripts/run-e2e-controls.sh                    # all, about a minute each
scripts/run-e2e-controls.sh whitelist-ignored  # one
```

`DETECTED` is the good result. `MISSED` means the scenario passes on broken code and has
to be improved. `STALE` means the patch has to be updated to the current code. When you
add a scenario for an important rule, add a control for it.

---

## Test Structure

### Naming Conventions

- Test files: `snake_case.rs`
- Test functions: `test_<feature>_<scenario>`; scenarios are named after the promise they check
- Integration tests are gated behind the `integration-tests` feature flag

### Test Categories

| Category      | Location                           | Description          |
| ------------- | ---------------------------------- | -------------------- |
| API Tests     | `tests/integration/tests/`         | Test REST endpoints  |
| EVM Tests     | `tests/integration/tests/evm/`     | EVM chain operations |
| Scenarios     | `tests/integration/tests/scenarios/` | Behaviour on the local stack |

### Test Contracts

Pre-deployed test contracts are in `tests/integration/contracts/`:

| Contract      | Address (Sepolia)                            | Purpose                |
| ------------- | -------------------------------------------- | ---------------------- |
| SimpleStorage | `0x5379E27d181a94550318d4A44124eCd056678879` | Basic read/write tests |

---

## Test Registry (`registry.json`)

The test registry is a centralized configuration file that stores network-specific test data including signer addresses, deployed contract addresses, and network metadata. This eliminates hardcoded values and makes it easy to add new networks.

### Location

```

config/
└── config.test.json # Relayer config used by scripts/run-e2e.sh (tracked in git)

tests/integration/config/
├── config.example.json # Template relayer config (tracked in git)
├── registry.example.json # Template registry config (tracked in git)
├── local/ # Local Mode (Anvil + Docker) configs
│ ├── config.json # Relayer config for starting service (gitignored)
│ ├── registry.json # Network metadata for tests (gitignored)
│ └── keys/
│ └── anvil-test.json # Anvil keystore (gitignored)
└── testnet/ # Testnet Mode configs
├── config.json # Relayer config for starting service (gitignored)
├── registry.json # Network metadata for tests (gitignored)
└── keys/
└── local-signer.json # Testnet keystore (gitignored)

````

Create your mode-specific config files from the examples:

```bash
# For Local Mode (Anvil + Docker)
cp tests/integration/config/config.example.json tests/integration/config/local/config.json
cp tests/integration/config/registry.example.json tests/integration/config/local/registry.json

# For Testnet Mode
cp tests/integration/config/config.example.json tests/integration/config/testnet/config.json
cp tests/integration/config/registry.example.json tests/integration/config/testnet/registry.json
````

### Schema

```json
{
  "networks": {
    "<network-key>": {
      "network_name": "string", // Network identifier used by relayer
      "network_type": "string", // "evm", "solana", or "stellar"
      "contracts": {
        "<contract_name>": "address" // Deployed contract addresses
      },
      "min_balance": "string", // Minimum balance required (in native token)
      "enabled": true // Whether network is active for testing
    }
  }
}
```

### Example Entry

```json
{
  "networks": {
    "sepolia": {
      "network_name": "sepolia",
      "network_type": "evm",
      "contracts": {
        "simple_storage": "0x5379E27d181a94550318d4A44124eCd056678879",
        "test_erc20": "0x0000000000000000000000000000000000000000"
      },
      "min_balance": "0.1",
      "enabled": true
    }
  }
}
```

### Placeholder Addresses

Use placeholder addresses for contracts not yet deployed:

- **EVM:** `0x0000000000000000000000000000000000000000`

The registry automatically detects placeholders and skips tests requiring those contracts.

### Adding a New Network

1. Add entry to the appropriate `registry.json` file:
   - Local Mode: `tests/integration/config/local/registry.json`
   - Testnet Mode: `tests/integration/config/testnet/registry.json`

```json
{
  "networks": {
    "arbitrum-sepolia": {
      "network_name": "arbitrum-sepolia",
      "network_type": "evm",
      "contracts": {
        "simple_storage": "0x0000000000000000000000000000000000000000"
      },
      "min_balance": "0.01",
      "enabled": true
    }
  }
}
```

2. Add a corresponding relayer entry to your `config.json` file with the appropriate signer configuration

3. Deploy test contracts and update addresses in the registry

4. Fund the signer wallet on the new network

5. Ensure `"enabled": true` is set for the new network

6. Run tests: `./scripts/run-integration-docker.sh`

---

## Troubleshooting

### Common Issues

#### MacMismatch Error

The keystore passphrase doesn't match:

```
Error: MacMismatch
```

**Fix:** Ensure `KEYSTORE_PASSPHRASE` in `.env.integration` matches the password used to create the keystore.

#### Connection Refused

```
Error: Connection refused (os error 111)
```

**Fix:** Ensure Redis and Relayer are running. For Docker, check container status:

```bash
docker-compose -f docker-compose.integration.yml ps
```

#### Insufficient Funds

```
Error: insufficient funds for transfer
```

**Fix:** Fund the test wallet. Get the address:

```bash
# Check relayer logs for the signer address
docker-compose -f docker-compose.integration.yml logs relayer | grep address
```

Then use a testnet faucet to fund it.

#### Network Timeout

```
Error: Transaction confirmation timeout
```

**Fix:**

- Check network RPC is accessible
- Increase timeout in test
- Verify the network isn't congested

### Debugging

#### View Container Logs

```bash
# All services
./scripts/run-integration-docker.sh logs

# Specific service
docker-compose -f docker-compose.integration.yml logs integration-relayer
docker-compose -f docker-compose.integration.yml logs integration-tests
```

#### Interactive Shell

```bash
./scripts/run-integration-docker.sh shell
```

#### Run Single Test with Verbose Output

```bash
RUST_LOG=debug \
  cargo test --features integration-tests --test integration test_name -- --nocapture
```

### Cleanup

If tests leave behind resources:

```bash
# Remove all Docker resources
./scripts/run-integration-docker.sh clean

# Or manually
docker-compose -f docker-compose.integration.yml down -v --remove-orphans
```

---

## CI Integration

| Workflow                 | When                                   | What                                                     |
| ------------------------ | -------------------------------------- | -------------------------------------------------------- |
| `e2e.yaml`               | Pull requests labelled `run-e2e`, and every push to `main` | `scripts/run-e2e.sh` with in-memory and Redis storage    |
| `e2e.yaml`               | Mondays, or started by hand            | Negative controls                                        |
| `integration-tests.yaml` | Started by hand                        | Testnets with a KMS signer                               |

When the `E2E` job fails, the relayer and node logs are attached to the run.
