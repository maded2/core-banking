# Local dev environment

## Default local stack (Docker Compose)

| Component | How | Endpoint |
|---|---|---|
| **PostgreSQL 16** (`cb-postgres`) | Docker Compose (`make up`) | `postgres://corebank:corebank_dev@localhost:5432/corebank` |
| **Apache Pulsar 3.3.6** (`cb-pulsar`) | Docker Compose (`make up`) | Broker `pulsar://localhost:6650`, Admin/WS `http://localhost:8080` |
| **Core Banking API** (`corebank-backend`) | `cargo run` (`make run`) | `http://127.0.0.1:3000` (optional internal ops via `INTERNAL_LISTEN_ADDR=127.0.0.1:9090`) |
| **Back Office BFF & SPA** (`backoffice/`) | `cd backoffice && npm start` | `http://127.0.0.1:4000` |

Dev credentials only: `corebank` / `corebank_dev` for Postgres.

### Prerequisites

- Docker (running)
- Rust toolchain (see `rust-toolchain.toml`)
- Node.js >= 20 (for `backoffice/`)
- Optional: `sqlx-cli` (only if running `make migrate` manually instead of `RUN_MIGRATIONS=true`)

### Start & verify

```bash
# 1. Start PostgreSQL 16 + Pulsar (auto-bootstraps dev/.env from dev/.env.example)
make up

# 2. Run the full Rust backend test suite + Back Office BFF tests
make test
make test-backoffice

# 3. Bootstrap least-privilege DB roles and verify immutability + fail-closed RLS
make db-security-verify

# 4. Run the Rust API server locally (loopback dev mode)
DATABASE_URL=postgres://corebank:corebank_dev@localhost:5432/corebank \
ALLOW_INSECURE_DEV_AUTH=true \
RUN_MIGRATIONS=true \
  make run

# 5. Run the Back Office BFF + Web SPA (in another terminal)
cd backoffice && ALLOW_DEV_LOGIN=true npm start
```

### Everyday commands

```bash
make up                  # start cb-postgres (5432) + cb-pulsar (6650/8080)
make psql                # open psql into cb-postgres
make check               # cargo fmt --check + cargo clippy --all-targets -- -D warnings
make test                # Rust unit + PostgreSQL integration tests
make test-backoffice     # Node.js Back Office BFF tests
make db-security-verify  # verify 3-role DB separation + append-only triggers + RLS
make down                # stop containers (volumes kept)
```

---

## Optional: Cloud-emulated stack (`localemu` EKS + RDS)

If you want to exercise Kubernetes manifests (`deploy/k8s-example.yaml`) locally:

```bash
make emu-start           # starts k3d EKS + emulated RDS container
# Check the dynamically assigned RDS endpoint and update DATABASE_URL:
aws rds describe-db-instances --query 'DBInstances[].Endpoint'
k3d kubeconfig get localemu-eks-corebank-dev > /tmp/k3d-kubeconfig.yaml
KUBECONFIG=~/.kube/config:/tmp/k3d-kubeconfig.yaml kubectl config view --flatten > /tmp/m.yaml \
  && mv /tmp/m.yaml ~/.kube/config
kubectl config use-context k3d-localemu-eks-corebank-dev
kubectl get nodes
make emu-stop            # tears down k3d cluster + RDS container
```
