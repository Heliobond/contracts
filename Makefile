.PHONY: build test test-vault test-registry check-interface-docs check-event-field-types test-gas-budget-check install-hooks deploy-testnet

build:
	stellar contract build

# Wire scripts/hooks/pre-commit into git so `cargo fmt --check` runs before every commit (#251).
install-hooks:
	git config core.hooksPath scripts/hooks
	@echo "Pre-commit hook installed: cargo fmt --check now runs before every commit."

# investment_vault `contractimport!`s target/wasm32v1-none/release/project_registry.wasm,
# so the registry WASM must exist before plain cargo can compile the vault (#665).
test: build
	cargo test

# Scope to a single crate for faster local iteration (#254).
test-vault: build
	cargo test -p investment-vault

test-registry:
	cargo test -p project-registry

check-interface-docs:
	python3 scripts/check_interface_docs.py

check-event-field-types:
	python3 scripts/check_event_field_types.py

test-gas-budget-check:
	python3 -m unittest discover -s scripts/tests

check-notification-service:
	@echo "Building notification service..."
	@cargo build -p notification-service --quiet 2>&1 || (echo "FAILED: notification-service build"; exit 1)

check-security:
	@echo "Running cargo audit..."
	@cargo audit 2>&1 || (echo "FAILED: cargo audit found vulnerabilities"; exit 1)

check-abi:
	@echo "Checking ABI consistency..."
	@cargo run --bin generate-abi --quiet 2>/dev/null || true
	@if git diff --quiet abi/ 2>/dev/null; then \
	  echo "  ABI files are up to date"; \
	else \
	  echo "FAILED: ABI files differ — run 'cargo run --bin generate-abi' and commit abi/*.json"; \
	  git diff --stat abi/; \
	  exit 1; \
	fi

check-docs:
	@echo "Checking interface docs..."
	@cargo doc --no-deps --quiet 2>&1 || (echo "FAILED: cargo doc failed"; exit 1)

deploy-testnet: test build check-abi check-notification-service check-security check-docs
	@echo ""
	@echo "NOTE: For production deploys, use the GitHub Actions Deploy workflow."
	@echo "      It is the authoritative gate and runs all six CI jobs in order."
	@echo ""
	@echo "Checking WASM sizes (budget: 131072 bytes)..."
	@FAILED=0; \
	for f in target/wasm32v1-none/release/*.wasm; do \
	  name=$$(basename "$$f" .wasm); \
	  size=$$(wc -c < "$$f"); \
	  printf "  %-40s %7d bytes\n" "$$name" "$$size"; \
	  if [ "$$size" -gt 131072 ]; then \
	    echo "FAILED: $$name exceeds budget"; \
	    FAILED=1; \
	  fi; \
	done; \
	[ "$$FAILED" -eq 0 ] || exit 1
	@mkdir -p deploy
	@REGISTRY_ID=$$(stellar contract deploy \
	  --wasm target/wasm32v1-none/release/project_registry.wasm \
	  --source $(STELLAR_SECRET_KEY) \
	  --network testnet \
	  -- \
	  --admin $(ADMIN_ADDRESS) \
	  --whitelister $(WHITELISTER_ADDRESS)) && \
	echo "ProjectRegistry: $$REGISTRY_ID" && \
	VAULT_ID=$$(stellar contract deploy \
	  --wasm target/wasm32v1-none/release/investment_vault.wasm \
	  --source $(STELLAR_SECRET_KEY) \
	  --network testnet \
	  -- \
	  --admin $(ADMIN_ADDRESS) \
	  --usdc_sac $(USDC_SAC_ADDRESS) \
	  --registry $$REGISTRY_ID) && \
	echo "InvestmentVault: $$VAULT_ID" && \
	printf '{"network":"testnet","project_registry":"%s","investment_vault":"%s"}\n' \
	  "$$REGISTRY_ID" "$$VAULT_ID" > deploy/testnet.json && \
	python3 scripts/check_deploy_wasm_hash.py update deploy/testnet.json \
	  project_registry=target/wasm32v1-none/release/project_registry.wasm \
	  investment_vault=target/wasm32v1-none/release/investment_vault.wasm && \
	echo "Saved to deploy/testnet.json (contract IDs + WASM hashes)"
