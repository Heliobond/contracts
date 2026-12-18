# Deployment Guide

This guide covers deploying the Heliobond Soroban contracts to Stellar testnet or mainnet.

## Prerequisites

- Rust stable with the Soroban target:

```bash
rustup target add wasm32v1-none
```

- Stellar CLI `26.1.0`, matching CI:

```bash
curl -sSL https://github.com/stellar/stellar-cli/releases/download/v26.1.0/stellar-cli-26.1.0-x86_64-unknown-linux-gnu.tar.gz | tar -xz
sudo mv stellar /usr/local/bin/stellar
stellar --version
```

- A funded deployer account for the target network.
- An admin address that will own both contracts.
- A whitelister address for `ProjectRegistry`.
- The USDC Stellar Asset Contract address for the target network.

## Environment

Set these values before local deployment:

```bash
export STELLAR_SECRET_KEY=S...
export ADMIN_ADDRESS=G...
export WHITELISTER_ADDRESS=G...
export USDC_SAC_ADDRESS=C...
```

`STELLAR_SECRET_KEY` signs the deployment transaction. `ADMIN_ADDRESS` becomes the Ownable owner. `WHITELISTER_ADDRESS` can call `set_whitelist`. `USDC_SAC_ADDRESS` is wired into `InvestmentVault`.

## Build And Test

**Use the GitHub Actions `Deploy` workflow** — it is the single authoritative gate.
Running it via `workflow_dispatch` on a branch executes every check in the right order and blocks deployment if any fails.

The workflow runs these jobs (in dependency order):

| Job | What it checks |
|-----|----------------|
| `test` | `cargo fmt`, `cargo clippy`, `cargo test`, gas-budget comparison |
| `notification-service` | notification service builds without errors |
| `security` | `cargo audit` — no known vulnerable crate versions |
| `dependency-review` | licence / supply-chain review on changed deps |
| `abi-check` | generated ABI JSON matches committed `abi/*.json` |
| `docs` | `cargo doc --no-deps` succeeds; interface docs are up to date |

All six must pass before the `deploy` job is allowed to run.

**Manual pre-flight (local only, before triggering the workflow)**

These steps cannot be automated by the workflow and must be done by the operator:

1. Confirm the deployer account is funded on the target network.
2. Verify `ADMIN_ADDRESS`, `WHITELISTER_ADDRESS`, and `USDC_SAC_ADDRESS` are correct for the target network.
3. For mainnet: verify contract IDs in `deploy/testnet.json` are **not** reused; mainnet IDs are tracked separately.

The build produces:

```text
target/wasm32v1-none/release/project_registry.wasm
target/wasm32v1-none/release/investment_vault.wasm
```

## Local Testnet Deployment

Use the Makefile for the standard testnet flow:

```bash
make deploy-testnet
```

The command deploys `ProjectRegistry` first, then deploys `InvestmentVault` with the registry contract ID. It writes the deployed IDs to:

```text
deploy/testnet.json
```

It then runs `scripts/check_deploy_wasm_hash.py update` on that manifest (the same step `deploy.yml` runs), so `project_registry_wasm_hash` / `investment_vault_wasm_hash` are recorded too. Without them, a later `check_deploy_wasm_hash.py check` (e.g. `network-tests.yml`) would skip verification for both contracts instead of catching drift (#534).

## Manual Deployment

For testnet:

```bash
REGISTRY_ID=$(stellar contract deploy \
  --wasm target/wasm32v1-none/release/project_registry.wasm \
  --source "$STELLAR_SECRET_KEY" \
  --network testnet \
  -- \
  --admin "$ADMIN_ADDRESS" \
  --whitelister "$WHITELISTER_ADDRESS")

VAULT_ID=$(stellar contract deploy \
  --wasm target/wasm32v1-none/release/investment_vault.wasm \
  --source "$STELLAR_SECRET_KEY" \
  --network testnet \
  -- \
  --admin "$ADMIN_ADDRESS" \
  --usdc_sac "$USDC_SAC_ADDRESS" \
  --registry "$REGISTRY_ID")
```

For mainnet, replace `--network testnet` with `--network mainnet` after confirming the deployer is funded and all addresses are mainnet addresses.

## GitHub Actions Deployment

Use the `Deploy` workflow from GitHub Actions. Required inputs:

- `network`: `testnet` or `mainnet`
- `admin_address`
- `whitelister_address`
- `usdc_sac_address`

Required secret:

- `STELLAR_SECRET_KEY`

The workflow builds, tests, checks WASM size budgets, deploys both contracts, invokes read-only verification calls, and compares on-chain WASM hashes with the local artifacts.

## Verification

Confirm both contracts respond:

```bash
stellar contract invoke \
  --id "$REGISTRY_ID" \
  --source "$STELLAR_SECRET_KEY" \
  --network testnet \
  -- total_projects

stellar contract invoke \
  --id "$VAULT_ID" \
  --source "$STELLAR_SECRET_KEY" \
  --network testnet \
  -- total_assets
```

Confirm state versioning:

```bash
stellar contract invoke --id "$REGISTRY_ID" --source "$STELLAR_SECRET_KEY" --network testnet -- stored_state_version
stellar contract invoke --id "$VAULT_ID" --source "$STELLAR_SECRET_KEY" --network testnet -- stored_state_version
```

Both calls should return `1`.

## Troubleshooting

- `target wasm32v1-none not found`: run `rustup target add wasm32v1-none`.
- `contract invocation failed during vault deploy`: confirm `REGISTRY_ID` points to a deployed `ProjectRegistry`; the vault constructor validates it by calling `total_projects`.
- `insufficient balance`: fund the deployer account on the selected network.
- `invalid address`: ensure contract IDs start with `C` and account addresses start with `G`.
- `gas budget exceeded`: open `gas-report.md`, compare the changed function to `gas-budgets.json`, and either optimize the code or intentionally raise the budget with justification.
- `stored_state_version` returns `0` after an upgrade: call `migrate_state --from_version 0` as the contract owner, then re-run verification.
- `deploy/testnet.json` has empty `project_registry` / `investment_vault` fields: this is the checked-in template's starting state before any deploy has run. Don't script against it directly — use the contract IDs printed by `make deploy-testnet` or the Deploy workflow's own output/summary; the manifest is only guaranteed current for `testnet` after a successful GitHub Actions deploy.
- `HASH MISMATCH` from `scripts/check_deploy_wasm_hash.py` or the Deploy workflow's "Verify on-chain WASM hash" step: the on-chain contract doesn't match the locally built WASM recorded in the manifest. Confirm the deploy you expect actually landed on the contract ID in `deploy/testnet.json`; if the on-chain upgrade was intentional, re-run `python3 scripts/check_deploy_wasm_hash.py update deploy/testnet.json project_registry=<wasm> investment_vault=<wasm>` to resync the manifest.
- Deploy workflow fails immediately in the `deploy` job with an auth/signing error: the `STELLAR_SECRET_KEY` secret must be configured on the GitHub **Environment** matching the chosen `network` input (`testnet` or `mainnet`), not just as a repo-level secret — check *Settings → Environments*.
- `deploy/testnet.json`'s `"network"` field still says `"testnet"` after a mainnet deploy: only `network: testnet` runs trigger the "Update deploy manifest" step (`if: github.event.inputs.network == 'testnet'` in `deploy.yml`); mainnet contract IDs are not written back to this file and must be tracked separately.
- Deploy succeeded but `deploy/testnet.json` wasn't updated in git: the workflow's "Commit updated deploy manifest" step pushes directly to `main` — if branch protection blocks direct pushes, that step fails silently after a working deploy. Manually apply the same `project_registry` / `investment_vault` / `*_wasm_hash` updates and commit as a follow-up.
