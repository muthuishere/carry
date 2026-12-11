#!/bin/sh
# Check each catalog entry (src/catalog.rs) against the real CLI, offline and with no login:
# point the tool at a scratch config dir through the catalog's env var, plant FAKE files
# there, and see whether the tool reads them and where it writes. Values are compared
# inside this script and never printed; only file names, versions and yes/no are.
# Usage: scripts/catalog-check.sh   (tools that are not installed are reported as such)
set -u
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
H="$T/home"; mkdir -p "$H"
clean() { env -i HOME="$H" PATH="$PATH" LANG=C \
  GH_NO_UPDATE_NOTIFIER=1 AZURE_CORE_COLLECT_TELEMETRY=no AWS_EC2_METADATA_DISABLED=true \
  CLOUDSDK_CORE_DISABLE_USAGE_REPORTING=true CLOUDSDK_COMPONENT_MANAGER_DISABLE_UPDATE_CHECK=true "$@"; }
files() { (cd "$1" 2>/dev/null && find . -type f | sed 's|^\./||' | sort | tr '\n' ' '); }
same() { [ "$1" = "$2" ] && echo yes || echo no; }
have() { command -v "$1" >/dev/null 2>&1 || { echo "$1: not installed"; return 1; }; }

if have gh; then
  d="$T/gh"; mkdir -p "$d"
  printf 'github.com:\n    oauth_token: fake-gh-token-catalog\n    user: fake-user\n    git_protocol: https\n' > "$d/hosts.yml"
  echo "gh $(clean gh --version | head -1 | awk '{print $3}')"
  echo "  GH_CONFIG_DIR/hosts.yml read: $(same "$(clean GH_CONFIG_DIR="$d" gh auth token 2>/dev/null)" fake-gh-token-catalog)"
  e="$T/gh-empty"; mkdir -p "$e"
  out=$(clean GH_CONFIG_DIR="$e" gh auth token 2>/dev/null)
  echo "  token found outside GH_CONFIG_DIR (keyring, HOME): $([ -n "$out" ] && echo YES || echo no)"
  clean GH_CONFIG_DIR="$d" gh config set editor vi >/dev/null 2>&1
  echo "  writes under GH_CONFIG_DIR: $(files "$d")"
  echo "  writes under HOME: $(files "$H")"; rm -rf "$H"; mkdir -p "$H"
fi

if have aws; then
  d="$T/aws"; mkdir -p "$d"
  printf '[default]\nregion = eu-fake-1\n' > "$d/config"
  printf '[default]\naws_access_key_id = FAKEAKIDCATALOG\naws_secret_access_key = fake-secret\n' > "$d/credentials"
  echo "aws $(clean aws --version 2>&1 | awk '{print $1}' | cut -d/ -f2)"
  echo "  AWS_SHARED_CREDENTIALS_FILE read: $(same "$(clean AWS_CONFIG_FILE="$d/config" AWS_SHARED_CREDENTIALS_FILE="$d/credentials" aws configure get aws_access_key_id 2>/dev/null)" FAKEAKIDCATALOG)"
  echo "  AWS_CONFIG_FILE read: $(same "$(clean AWS_CONFIG_FILE="$d/config" AWS_SHARED_CREDENTIALS_FILE="$d/credentials" aws configure get region 2>/dev/null)" eu-fake-1)"
  echo "  writes under HOME: $(files "$H")"; rm -rf "$H"; mkdir -p "$H"
fi

if have az; then
  d="$T/az"; mkdir -p "$d"
  printf '{"installationId":"fake","subscriptions":[{"id":"00000000-0000-0000-0000-000000000000","name":"fake-sub-catalog","state":"Enabled","user":{"name":"fake@example.invalid","type":"user"},"isDefault":true,"tenantId":"00000000-0000-0000-0000-000000000000","environmentName":"AzureCloud"}]}' > "$d/azureProfile.json"
  echo "az $(clean AZURE_CONFIG_DIR="$d" az version --query '"azure-cli"' -o tsv 2>/dev/null)"
  echo "  AZURE_CONFIG_DIR/azureProfile.json read: $(same "$(clean AZURE_CONFIG_DIR="$d" az account show --query name -o tsv 2>/dev/null)" fake-sub-catalog)"
  clean AZURE_CONFIG_DIR="$d" az config set core.output=json >/dev/null 2>&1
  echo "  writes under AZURE_CONFIG_DIR: $(files "$d")"
  echo "  writes under HOME: $(files "$H")"; rm -rf "$H"; mkdir -p "$H"
fi

if have gcloud; then
  d="$T/gcloud"; mkdir -p "$d"
  echo "gcloud $(clean CLOUDSDK_CONFIG="$d" gcloud version 2>/dev/null | head -1 | awk '{print $4}')"
  echo "  CLOUDSDK_CONFIG is its config dir: $(same "$(clean CLOUDSDK_CONFIG="$d" gcloud info --format='value(config.paths.global_config_dir)' 2>/dev/null)" "$d")"
  clean CLOUDSDK_CONFIG="$d" gcloud config set core/project fake-project-catalog >/dev/null 2>&1
  echo "  reads back its config: $(same "$(clean CLOUDSDK_CONFIG="$d" gcloud config get core/project 2>/dev/null)" fake-project-catalog)"
  echo "  writes under CLOUDSDK_CONFIG: $(files "$d")"
  echo "  writes under HOME: $(files "$H")"; rm -rf "$H"; mkdir -p "$H"
fi

if have kubectl; then
  d="$T/kube"; mkdir -p "$d"
  printf 'apiVersion: v1\nkind: Config\nclusters:\n- name: fake-cluster-catalog\n  cluster: {server: "https://127.0.0.1:1"}\ncontexts:\n- name: fake\n  context: {cluster: fake-cluster-catalog, user: fake}\ncurrent-context: fake\nusers:\n- name: fake\n  user: {token: fake-kube-token}\n' > "$d/config"
  echo "kubectl $(clean kubectl version --client -o json 2>/dev/null | sed -n 's/.*"gitVersion": *"\([^"]*\)".*/\1/p' | head -1)"
  echo "  KUBECONFIG read: $(same "$(clean KUBECONFIG="$d/config" kubectl config view -o jsonpath='{.clusters[0].name}' 2>/dev/null)" fake-cluster-catalog)"
  echo "  writes under HOME: $(files "$H")"; rm -rf "$H"; mkdir -p "$H"
fi

if have apl; then
  echo "apl $(clean apl version 2>/dev/null | awk '{print $2}' | head -1)"
  echo "  knows APL_STATELESS: $(strings "$(command -v apl)" | grep -q APL_STATELESS && echo yes || echo no)"
fi
