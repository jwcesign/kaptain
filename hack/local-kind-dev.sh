#!/usr/bin/env bash
set -euo pipefail

# Local Kind + Moto + Kaptain; temporary files are removed on exit.
# Uses the exported KUBECONFIG and its current context.
# KIND_CLUSTER_NAME selects the Kind cluster for image loading (default: kind).
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE_DIR="$(mktemp -d /tmp/kaptain-local-kind-dev.XXXXXX)"
MOTO_DIR="$STATE_DIR/moto"
MOTO_REVISION=34d64352a7ef5cb4925be967a76a10bd47a56511
MOTO_IMAGE=moto-kind-dev:34d64352a7ef
MOTO_FIXTURES="$MOTO_DIR/examples/karpenter-kind/fixtures/seed.py"
KIND_CLUSTER_NAME="${KIND_CLUSTER_NAME:-kind}"
KAPTAIN_MANIFEST="$REPO_ROOT/config/dev/kaptain-kind.yaml"
MOTO_MANIFEST="$REPO_ROOT/config/dev/moto-kind.yaml"
export DOCKER_CONFIG="${DOCKER_CONFIG:-$STATE_DIR/docker}"

trap 'rm -rf -- "$STATE_DIR"' EXIT

run_quietly() {
  local output status
  if output=$("$@" 2>&1); then
    return 0
  else
    status=$?
    printf '%s\n' "$output" >&2
    return "$status"
  fi
}

prepare_moto() {
  git init -q "$MOTO_DIR"
  git -C "$MOTO_DIR" remote add origin https://github.com/kaptain-sh/moto.git
  git -C "$MOTO_DIR" fetch --quiet --depth 1 origin "$MOTO_REVISION"
  git -C "$MOTO_DIR" checkout --quiet --detach "$MOTO_REVISION"
}

deploy_moto() {
  echo 'Preparing Moto...'
  prepare_moto
  mkdir -p "$DOCKER_CONFIG"
  if [[ ! -f "$DOCKER_CONFIG/config.json" ]]; then
    printf '{"auths":{}}\n' > "$DOCKER_CONFIG/config.json"
  fi
  if ! docker image inspect "$MOTO_IMAGE" >/dev/null 2>&1; then
    echo 'Building Moto image...'
    run_quietly docker build --provenance=false -t "$MOTO_IMAGE" "$MOTO_DIR"
  fi
  run_quietly kind load docker-image "$MOTO_IMAGE" --name "$KIND_CLUSTER_NAME"
  echo 'Deploying Moto...'
  run_quietly kubectl apply -f "$MOTO_MANIFEST"
  kubectl config view --raw --minify \
    -o 'jsonpath={.clusters[0].cluster.certificate-authority-data}' > "$STATE_DIR/cluster-ca"
  kubectl -n moto-dev create configmap moto-cluster \
    --from-literal=endpoint=https://kubernetes.default.svc \
    --from-file="certificate-authority=$STATE_DIR/cluster-ca" \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n moto-dev rollout status deployment/moto --timeout=120s
  run_quietly kubectl exec -i -n moto-dev deployment/moto -- \
    env MOTO_ENDPOINT=http://127.0.0.1:5000 LAB_NAME="$KIND_CLUSTER_NAME" \
    python - < "$MOTO_FIXTURES"
}

up() {
  command -v rko >/dev/null
  deploy_moto
  echo 'Installing CRDs...'
  run_quietly kubectl apply -f "$REPO_ROOT/config/crd/"
  echo 'Building and deploying Kaptain with RKO...'
  run_quietly rko --config "$REPO_ROOT/.rko.yaml" apply \
    --repository kind.local --kind-cluster "$KIND_CLUSTER_NAME" --jobs 1 \
    -f "$KAPTAIN_MANIFEST"
  kubectl -n kaptain-system rollout status deployment/kaptain --timeout=120s
  echo 'Local dev environment ready.'
}

down() {
  run_quietly kubectl delete --ignore-not-found \
    -f "$KAPTAIN_MANIFEST" -f "$MOTO_MANIFEST"
  echo 'Local dev environment removed.'
}

case "${1:-up}" in
  up) up ;;
  down) down ;;
  help|-h|--help) echo 'Usage: hack/local-kind-dev.sh [up|down]' ;;
  *) echo 'Usage: hack/local-kind-dev.sh [up|down]' >&2; exit 2 ;;
esac
