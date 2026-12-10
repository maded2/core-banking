# Local dev environment

Infrastructure runs on two emulators/containers, all local:

| What | How | Endpoint |
|---|---|---|
| **EKS cluster** `corebank-dev` | [localemu](https://github.com/localemu/localemu) emulating EKS on a real **k3d/k3s** cluster | `kubectl` context `k3d-localemu-eks-corebank-dev` |
| **RDS PostgreSQL** `corebank` | localemu emulating RDS running a **real PostgreSQL engine** in container `localemu-rds-corebank` | `postgres://corebank:corebank_dev@localhost:33449/corebank` |
| **Pulsar** | plain Docker Compose (localemu does not emulate Pulsar) | `pulsar://localhost:6650`, admin `http://localhost:8080` |

Dev credentials only: `test`/`test` for AWS, `corebank`/`corebank_dev` for Postgres.

## Prerequisites

- Docker (running), `k3d`, `kubectl`, `aws` CLI, `localemu` — installed via:
  ```bash
  curl -sL https://github.com/k3d-io/k3d/releases/latest/download/k3d-linux-amd64 -o ~/.local/bin/k3d && chmod +x ~/.local/bin/k3d
  uv tool install localemu
  uv tool install awscli
  ```

## Start

```bash
# 1. AWS emulation (EKS via k3d + real-engine RDS)
RDS_DOCKER_BACKEND=1 EKS_K8S_PROVIDER=k3d localemu start -d

# 2. Pulsar
docker compose -f dev/docker-compose.yml --env-file dev/.env up -d

# 3. Create the resources (once per localemu restart — state is in-memory)
source dev/.env
export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_DEFAULT_REGION AWS_ENDPOINT_URL

aws eks create-cluster --name corebank-dev --role-arn \
  arn:aws:iam::000000000000:role/fake --resources-vpc-config '{}'
aws rds create-db-instance --db-instance-identifier corebank \
  --allocated-storage 20 --db-instance-class db.t3.micro --engine postgres \
  --master-username corebank --master-user-password corebank_dev
```

> The RDS host port is assigned at instance creation and can change between
> restarts. Re-read it with
> `aws rds describe-db-instances --query 'DBInstances[].Endpoint'` and update
> `dev/.env` (`RDS_PORT`, `DATABASE_URL`) if it moved.

## kubectl access

`aws eks update-kubeconfig` writes a context whose credentials localemu's
emulator does not serve; the working kubeconfig is the k3d one. Merge it:

```bash
k3d kubeconfig get localemu-eks-corebank-dev > /tmp/k3d-kubeconfig.yaml
KUBECONFIG=~/.kube/config:/tmp/k3d-kubeconfig.yaml kubectl config view --flatten > /tmp/m.yaml \
  && mv /tmp/m.yaml ~/.kube/config
kubectl config use-context k3d-localemu-eks-corebank-dev
kubectl get nodes
```

## Use

```bash
make up            # pulsar
make psql          # psql into the emulated RDS instance
make build run     # rust backend
```

## Stop

```bash
docker compose -f dev/docker-compose.yml --env-file dev/.env down
localemu stop      # also tears down the k3d cluster + RDS container
```
