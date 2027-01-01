.PHONY: up down ps logs psql build run test test-backoffice fuzz-test verify-kani verify-formal coverage coverage-backoffice fmt clippy check migrate db-security-verify emu-start emu-stop

COMPOSE := docker compose -f dev/docker-compose.yml --env-file dev/.env

dev/.env:
	@if [ ! -f dev/.env ] && [ -f dev/.env.example ]; then cp dev/.env.example dev/.env; fi

up: dev/.env ## start local postgres + pulsar
	$(COMPOSE) up -d

down: ## stop local containers (volumes kept)
	$(COMPOSE) down

ps:
	$(COMPOSE) ps

logs:
	$(COMPOSE) logs -f

psql: ## open a psql shell into the local postgres instance
	docker exec -it cb-postgres psql -U $${POSTGRES_USER:-corebank} -d $${POSTGRES_DB:-corebank}

emu-start: ## start localemu (EKS via k3d + real-engine RDS)
	RDS_DOCKER_BACKEND=1 EKS_K8S_PROVIDER=k3d localemu start -d

emu-stop: ## stop localemu (tears down k3d cluster + RDS container)
	localemu stop

build: ## cargo build
	cargo build --manifest-path backend/Cargo.toml

run: ## cargo run
	cargo run --manifest-path backend/Cargo.toml

fmt: ## check rustfmt formatting
	cargo fmt --manifest-path backend/Cargo.toml --all -- --check

clippy: ## run clippy with -D warnings
	cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings

check: fmt clippy ## run fmt check and clippy

migrate: ## run sqlx migrations against DATABASE_URL
	cargo sqlx migrate run --source backend/migrations

db-security-verify: ## bootstrap DB roles and verify immutability + RLS in cb-postgres
	./backend/scripts/bootstrap_db_security.sh --docker cb-postgres --db corebank_sec_verify --apply-schema --dev

test:
	cargo test --manifest-path backend/Cargo.toml

test-backoffice: ## run Back Office BFF unit, RBAC & fuzzing tests
	cd backoffice && npm test

fuzz-test: ## run Rust property/stateful fuzzing suites and Back Office fuzzing tests
	cargo test --manifest-path backend/Cargo.toml --test fuzz_properties --test fuzz_http_and_stateful_ledger
	cd backoffice && node --test test/fuzz.test.mjs

verify-kani: ## run Kani bounded model checking formal verification harnesses
	cargo kani --manifest-path backend/Cargo.toml

verify-formal: ## typecheck and simulate Quint formal specification models
	@for m in currency_and_money ledger_conservation payment_lifecycle internal_transfers idempotency_and_outbox interest_engine fee_policies authority_and_lifecycle fraud_and_screening change_authority_and_rbac disputes_and_reimbursement migration_cutover fx_conversion suspense_credits scheduled_payments account_closure_and_dormancy; do \
		echo "==> Quint $$m"; \
		quint typecheck "formal/models/$$m.qnt" && \
		quint test "formal/models/$$m.qnt" && \
		quint run --main="$$m" --invariant=inv_all --max-steps=25 "formal/models/$$m.qnt" || exit 1; \
	done

coverage: ## measure Rust workspace coverage (CI gate >= 80% lines)
	cargo llvm-cov --manifest-path backend/Cargo.toml --workspace --all-targets --no-fail-fast --fail-under-lines 80 --summary-only

coverage-backoffice: ## measure Back Office BFF test coverage
	cd backoffice && node --test --experimental-test-coverage test/*.test.mjs
