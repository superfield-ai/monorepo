#!/usr/bin/env bash
# Starts or stops the local Forgejo the ccsd M2 provider evidence runs against
# (`ccsd-m2-working-execution-path`, tier local-forge-provider, ccsd/docs/plan.md).
#
#   bash ccsd/crates/core/scripts/forgejo-local.sh up      # start it and write its state directory
#   bash ccsd/crates/core/scripts/forgejo-local.sh down    # remove the one container this script started
#   bash ccsd/crates/core/scripts/forgejo-local.sh status
#
# It runs the pinned rootless image as its own non-root user (uid 1000 in the image), never --privileged,
# published on 127.0.0.1 only, serving HTTPS with a throwaway CA made here. Nothing here needs root.
#
# State directory: CCSD_FORGEJO_DIR, default $HOME/tmp/ccsd-forgejo. It is outside the repository, mode 0700:
#   addr      IP:PORT of the HTTPS API
#   ca.pem    the CA the server certificate chains to (names forgejo.test and api.example.test)
#   admin     "USER:PASSWORD" of the site administrator, mode 0600. The broker's admin credential.
#   agent     the user tokens are minted for. It owns the private repository named in `repo`.
#   repo      OWNER/NAME of the reserved repository
#   other     OWNER/NAME of a private repository the agent user cannot see
#   version   the version Forgejo reports at /api/v1/version
#   container the container id, which `down` removes and nothing else
#
# The tests that read it are named in ci/not-run-in-ci.tsv: the CI lane has no container runtime.
set -euo pipefail

image=codeberg.org/forgejo/forgejo@sha256:f7c2234b9ef3115c00f0b6dc6d2d0923171ab7785995f83ca70fb132b81b79e0 # 11-rootless
dir=${CCSD_FORGEJO_DIR:-$HOME/tmp/ccsd-forgejo}
name=ccsd-forgejo-$(id -u)

case "${1:-}" in
down)
    if [ -f "$dir/container" ]; then
        docker rm -f "$(cat "$dir/container")" >/dev/null || true
    fi
    rm -rf "$dir"
    echo "down"
    exit 0
    ;;
status)
    [ -f "$dir/container" ] && docker inspect -f '{{.State.Status}}' "$(cat "$dir/container")" && cat "$dir/addr" "$dir/version"
    exit $?
    ;;
up) ;;
*)
    echo "usage: forgejo-local.sh up|down|status" >&2
    exit 2
    ;;
esac

if [ -f "$dir/container" ] && [ "$(docker inspect -f '{{.State.Running}}' "$(cat "$dir/container")" 2>/dev/null)" = true ]; then
    echo "already up: $(cat "$dir/addr") forgejo $(cat "$dir/version")"
    exit 0
fi
rm -rf "$dir"
mkdir -p "$dir"
chmod 700 "$dir"
work=$(mktemp -d "$dir/tls.XXXXXX")

# A throwaway CA and a server certificate for the names the tests use.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj "/CN=ccsd forgejo test CA" \
    -keyout "$work/ca.key" -out "$dir/ca.pem" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=forgejo.test" \
    -keyout "$work/key.pem" -out "$work/req.csr" 2>/dev/null
printf 'subjectAltName=DNS:forgejo.test,DNS:api.example.test,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' >"$work/ext"
openssl x509 -req -in "$work/req.csr" -CA "$dir/ca.pem" -CAkey "$work/ca.key" -CAcreateserial -days 30 \
    -extfile "$work/ext" -out "$work/cert.pem" 2>/dev/null

id=$(docker create --name "$name" --user 1000:1000 -p 127.0.0.1::3443 \
    -e FORGEJO__database__DB_TYPE=sqlite3 \
    -e FORGEJO__security__INSTALL_LOCK=true \
    -e FORGEJO__server__PROTOCOL=https \
    -e FORGEJO__server__HTTP_PORT=3443 \
    -e FORGEJO__server__DOMAIN=forgejo.test \
    -e FORGEJO__server__ROOT_URL=https://forgejo.test:3443/ \
    -e FORGEJO__server__CERT_FILE=/var/lib/gitea/tls/cert.pem \
    -e FORGEJO__server__KEY_FILE=/var/lib/gitea/tls/key.pem \
    -e FORGEJO__server__DISABLE_SSH=true \
    -e FORGEJO__server__START_SSH_SERVER=false \
    -e FORGEJO__server__OFFLINE_MODE=true \
    -e FORGEJO__service__DISABLE_REGISTRATION=true \
    -e FORGEJO__log__LEVEL=Warn \
    "$image")
echo "$id" >"$dir/container"
# The key goes in owned by the image's user, never readable by another host user.
tar -C "$work" --owner=1000 --group=1000 --mode=0600 --transform 's,^,tls/,' -cf - cert.pem key.pem |
    docker cp - "$id:/var/lib/gitea/"
rm -rf "$work"
docker start "$id" >/dev/null
port=$(docker port "$id" 3443/tcp | head -n1 | sed 's/.*://')
echo "127.0.0.1:$port" >"$dir/addr"

api() { curl -sS --cacert "$dir/ca.pem" --resolve "forgejo.test:$port:127.0.0.1" "$@"; }
for _ in $(seq 1 120); do
    api -o /dev/null "https://forgejo.test:$port/api/v1/version" 2>/dev/null && break
    sleep 1
done
api "https://forgejo.test:$port/api/v1/version" | python3 -c 'import json,sys; print(json.load(sys.stdin)["version"])' >"$dir/version"

pw() { head -c 24 /dev/urandom | base64 | tr -d '/+=' ; }
admin_pw=$(pw)
agent_pw=$(pw)
docker exec "$id" forgejo admin user create --admin --username ccsd-admin --password "$admin_pw" \
    --email admin@forgejo.test --must-change-password=false >/dev/null
docker exec "$id" forgejo admin user create --username ccsd-agent --password "$agent_pw" \
    --email agent@forgejo.test --must-change-password=false >/dev/null
umask 077
printf 'ccsd-admin:%s' "$admin_pw" >"$dir/admin"
echo ccsd-agent >"$dir/agent"
echo ccsd-agent/reserved >"$dir/repo"
echo ccsd-admin/other >"$dir/other"
base="https://forgejo.test:$port/api/v1"
auth=(-u "ccsd-admin:$admin_pw" -H 'Content-Type: application/json')
api "${auth[@]}" -o /dev/null -X POST "$base/admin/users/ccsd-agent/repos" \
    -d '{"name":"reserved","private":true,"auto_init":true}'
api "${auth[@]}" -o /dev/null -X POST "$base/user/repos" -d '{"name":"other","private":true,"auto_init":true}'
echo "up: 127.0.0.1:$port forgejo $(cat "$dir/version") state $dir"
