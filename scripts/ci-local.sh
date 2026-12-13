#!/usr/bin/env bash
# Runs a command, scripts/ci.sh by default, in CI's checks job as a local
# container (scripts/ci-container/Dockerfile): Ubuntu 22.04's packages,
# the pinned Rust and cargo-deny, the same capabilities and the same strict
# settings as .github/workflows/ci.yml, with this checkout at /w.
#
#     scripts/ci-local.sh                        everything ci.sh runs
#     scripts/ci-local.sh scripts/deploy-check.sh
#     scripts/ci-local.sh 'cargo test -p governor_gateway'
#
# It needs Docker (or a docker-compatible CLI as $DOCKER). The image is
# built once and again whenever the Dockerfile or rust-toolchain.toml
# changes. The container runs as root and writes target/ and .venv/ in the
# checkout as root, as CI's does. The workstation's network is used as is,
# with no other access.
set -euo pipefail
cd "$(dirname "$0")/.."

docker=${DOCKER:-docker}
command -v "$docker" >/dev/null || { echo "ci-local: no $docker here" >&2; exit 1; }

workflow=.github/workflows/ci.yml
dockerfile=scripts/ci-container/Dockerfile
value() { sed -n "s/^  $1: \"\\(.*\\)\"\$/\\1/p" "$workflow"; }
deny_version=$(value CARGO_DENY_VERSION)
deny_sha=$(value CARGO_DENY_SHA256)
[[ -n "$deny_version" && -n "$deny_sha" ]] || { echo "ci-local: no CARGO_DENY_VERSION or CARGO_DENY_SHA256 in $workflow" >&2; exit 1; }

# The packages, word for word, so the image can't drift from CI's job.
packages() { awk '/apt-get install --yes --no-install-recommends/{p=1; next} p && /^[[:space:]]*[a-z0-9]/{print} p && !/\\[[:space:]]*$/{exit}' "$1" | tr -d '\\&' | tr -s ' \t' '\n' | grep -E '^[a-z0-9][a-z0-9.+-]*$' | grep -vx 'rm' | sort -u; }
diff <(packages "$workflow") <(packages "$dockerfile") >/dev/null ||
    { echo "ci-local: $dockerfile's packages differ from the checks job's in $workflow:" >&2; diff <(packages "$workflow") <(packages "$dockerfile") >&2 || true; exit 1; }

tag=governor-ci22:$(cat "$dockerfile" rust-toolchain.toml <(echo "$deny_version $deny_sha") | sha256sum | cut -c1-12)
if ! "$docker" image inspect "$tag" >/dev/null 2>&1; then
    context=$(mktemp -d)
    cp "$dockerfile" rust-toolchain.toml "$context/"
    built=0
    "$docker" build --tag "$tag" --build-arg CARGO_DENY_VERSION="$deny_version" \
        --build-arg CARGO_DENY_SHA256="$deny_sha" "$context" || built=$?
    rm -rf "$context"
    ((built == 0)) || exit "$built"
fi

strict=()
for name in DRILL_NETEM_STRICT DRILL_SLOW_DISK_STRICT TPM_CHECK_STRICT SECURE_BOOT_CHECK_STRICT \
    ATTEST_CHECK_STRICT ACCESS_DRILL_STRICT ACCESS_DRILL_THROWAWAY; do
    strict+=(-e "$name=$(value "$name")")
done
exec "$docker" run --rm --cap-add=NET_ADMIN --cap-add=SYS_PTRACE "${strict[@]}" \
    -e CI=true -v "$PWD":/w -w /w "$tag" bash -c "git config --global --add safe.directory /w && ${1:-scripts/ci.sh}"
