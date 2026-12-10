.PHONY: up down ps logs psql build run test emu-start emu-stop

COMPOSE := docker compose -f dev/docker-compose.yml --env-file dev/.env

up: ## start pulsar (postgres runs under localemu/RDS, eks under localemu/k3d)
	$(COMPOSE) up -d

down: ## stop pulsar (volumes kept)
	$(COMPOSE) down

ps:
	$(COMPOSE) ps

logs:
	$(COMPOSE) logs -f

psql: ## open a psql shell into the emulated RDS instance
	docker exec -it localemu-rds-corebank psql -U $${RDS_USER:-corebank} -d $${RDS_DB:-corebank}

emu-start: ## start localemu (EKS via k3d + real-engine RDS)
	RDS_DOCKER_BACKEND=1 EKS_K8S_PROVIDER=k3d localemu start -d

emu-stop: ## stop localemu (tears down k3d cluster + RDS container)
	localemu stop

build: ## cargo build
	cargo build --manifest-path backend/Cargo.toml

run: ## cargo run
	cargo run --manifest-path backend/Cargo.toml

test:
	cargo test --manifest-path backend/Cargo.toml
