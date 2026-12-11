#!/usr/bin/env bash
# platform/tests/real_host/run.sh — the `local-acme-separate-host` run of Platform at app.superfield.co
# (feature platform-real-host-evidence-at-app-superfield-co-optional, owner decision of 11 December 2026,
# docs/engineering-strategy.md section 4, "Optional items built against local real counterparts").
#
# Four containers on one private bridge network with no egress (`docker network create --internal`), each with
# its own network namespace and address. They share the developer host's kernel, so this is not a separate machine.
#
#   10.231.0.53  dns     CoreDNS. It answers app.superfield.co -> 10.231.0.10 and pebble -> 10.231.0.20, nothing else.
#   10.231.0.20  pebble  The local ACME authority (Pebble). It validates HTTP-01 through the CoreDNS answer.
#   10.231.0.10  server  The CI image, as the developer's user. lego, in this host's network namespace, gets the
#                        certificate for app.superfield.co over ACME. Then `melt deploy` runs Platform here, through
#                        the hosted tests: hosted_host_target, stage3_acceptance, hosted_blueprint_audit and
#                        hosted_app_hosting, with PLATFORM_HOST_TARGET_ACME_DIR set.
#   10.231.0.30  client  The CI image. It resolves app.superfield.co through CoreDNS, runs a health probe and a git
#                        clone over TLS validating against Pebble's root only, and the self-signed defeat.
#
# Nothing runs as root and nothing is --privileged. Ports 53, 443 and 5002 bind inside the containers' own network
# namespaces. Run it from the worktree root. It needs the monorepo-ci image, the melt image store
# (bash scripts/ci-image-hand-run.sh seed) and the images coredns/coredns, ghcr.io/letsencrypt/pebble and
# goacme/lego. Evidence goes to $REAL_HOST_EVIDENCE (default ~/tmp/sf-real-host-evidence/<UTC time>).
# Exit 0 only when every run passed and every record names the tier, the address, the name and the chain.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
stamp=$(date -u +%Y%m%dT%H%M%SZ)
ev=${REAL_HOST_EVIDENCE:-$HOME/tmp/sf-real-host-evidence/$stamp}
net=sf-real-host-$$
prefix=10.231.0
server_ip=$prefix.10 pebble_ip=$prefix.20 client_ip=$prefix.30 dns_ip=$prefix.53
name=app.superfield.co
uid="$(id -u):$(id -g)"
d=$HOME/tmp/monorepo-ci-user/$(basename "$PWD")
images=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}/images
g=$(git rev-parse --path-format=absolute --git-common-dir)
mkdir -p "$ev"/{dns,pebble,acme,lego,handoff} "$d/home" "$d/target" "$d/melt/images" "$HOME/.cargo/registry" "$HOME/.cargo/git"
log() { echo "real-host: $*" | tee -a "$ev/run.log" >&2; }

# Remove only what this run made, by name.
cleanup() {
    set +e
    # CoreDNS's query log: which host asked for which name. Docker's embedded resolver (127.0.0.11 in each host)
    # forwards to CoreDNS, so the asking address is the host's own.
    docker logs "$net-dns" >"$ev/coredns-queries.log" 2>&1
    for c in client server pebble dns; do docker rm -f "$net-$c" >/dev/null 2>&1; done
    docker network rm "$net" >/dev/null 2>&1
    chmod -R u+rwX "$d" 2>/dev/null
    rm -rf "$d"
}
trap cleanup EXIT

docker network create --internal --subnet "$prefix.0/24" "$net" >/dev/null
log "network $net $prefix.0/24, internal (no egress)"

cat >"$ev/dns/Corefile" <<EOF
. {
    hosts {
        $server_ip $name
        $pebble_ip pebble
    }
    log
    errors
}
EOF
chmod -R a+rX "$ev"
docker run -d --name "$net-dns" --network "$net" --ip "$dns_ip" --user "$uid" \
    -v "$ev/dns:/dns:ro" coredns/coredns:latest -conf /dns/Corefile >/dev/null
docker run -d --name "$net-pebble" --network "$net" --ip "$pebble_ip" --user "$uid" -e PEBBLE_VA_NOSLEEP=1 \
    ghcr.io/letsencrypt/pebble:latest -config /test/config/pebble-config.json -dnsserver "$dns_ip:53" >/dev/null
# Pebble's API certificate, which the ACME client trusts to reach the directory (not the issuing root).
cid=$(docker create ghcr.io/letsencrypt/pebble:latest)
docker cp "$cid:/test/certs/pebble.minica.pem" "$ev/pebble/api-ca.pem" >/dev/null
docker rm "$cid" >/dev/null

# The server host: the CI image as the developer's user, the same mounts as scripts/ci-image-hand-run.sh, on the
# private network instead of --network none.
srv=(--name "$net-server" --network "$net" --ip "$server_ip" --dns "$dns_ip" --dns-search . --hostname server --init
    --user "$uid" -v "$PWD:$PWD" -w "$PWD" -v "$g:$g:ro" -v "$d:$d" -v "$d/home:/h" -e HOME=/h
    -v "$d/target:/target" -e CARGO_TARGET_DIR=/target -v "$d/melt:/m" -e MELT_TEST_RUNTIME_ROOT=/m
    -v "$HOME/.cargo/registry:/usr/local/cargo/registry:ro" -v "$HOME/.cargo/git:/usr/local/cargo/git:ro"
    -v "$ev:/evidence")
[ -d "$images/blobs/sha256" ] && srv+=(-v "$images:/m/images:ro")
wrapper=$HOME/.local/bin/forge-rustc-cache
if [ -x "$wrapper" ]; then
    store=$HOME/.cache/forge-rustc-cache
    srv+=(-v "$wrapper:/usr/local/bin/forge-rustc-cache:ro" -e RUSTC_WRAPPER=/usr/local/bin/forge-rustc-cache
        -v "$store:$store:ro" -e FORGE_RUSTC_CACHE_READ_ONLY_DIR="$store" -e FORGE_RUSTC_CACHE_DIR="$d/rustc-store")
fi
docker run -d "${srv[@]}" --entrypoint sleep monorepo-ci infinity >/dev/null
log "server $server_ip: $(docker exec "$net-server" getent hosts $name pebble | tr '\n' ' ')"

# ACME: lego in the server's network namespace answers Pebble's HTTP-01 challenge on port 5002 (Pebble's httpPort).
docker run --rm --network "container:$net-server" --user "$uid" -e LEGO_CA_CERTIFICATES=/pebble/api-ca.pem \
    -v "$ev/pebble:/pebble:ro" -v "$ev/lego:/data" goacme/lego:latest run --server https://pebble:14000/dir \
    --email ops@superfield.co --accept-tos --domains "$name" --http --http.address :5002 --path /data \
    >>"$ev/run.log" 2>&1
acme=$ev/acme
cp "$ev/lego/certificates/$name.crt" "$acme/cert.pem"
install -m 600 "$ev/lego/certificates/$name.key" "$acme/key.pem"
echo "https://pebble:14000/dir" >"$acme/directory-url"
# Pebble's issuing root, from its management API, read from the server host by name.
docker exec "$net-server" curl -sS --fail --cacert /evidence/pebble/api-ca.pem https://pebble:15000/roots/0 \
    >"$acme/root.pem"
openssl verify -CAfile "$acme/root.pem" -untrusted "$acme/cert.pem" -verify_hostname "$name" "$acme/cert.pem" \
    | tee -a "$ev/run.log"
log "certificate: $(openssl x509 -in "$acme/cert.pem" -noout -subject -issuer -ext subjectAltName | tr '\n' ' ')"
log "root: $(openssl x509 -in "$acme/root.pem" -noout -subject -fingerprint -sha256 | tr '\n' ' ')"

# The client host: probe and clone when the deployed edge says it is ready, then the self-signed defeat.
docker run -d --name "$net-client" --network "$net" --ip "$client_ip" --dns "$dns_ip" --dns-search . --hostname client --init \
    --user "$uid" -e HOME=/tmp -v "$PWD/platform/tests/real_host:/real_host:ro" -v "$acme:/acme:ro" \
    -v "$ev/handoff:/handoff" --entrypoint bash monorepo-ci /real_host/client.sh >/dev/null

env=(-e PLATFORM_HOST_TARGET_ADDR="$server_ip" -e PLATFORM_HOST_TARGET_NAME="$name"
    -e PLATFORM_HOST_TARGET_ACME_DIR=/evidence/acme -e PLATFORM_HOST_TARGET_HANDOFF_DIR=/evidence/handoff
    -e PLATFORM_STAGE3_RECORD=/evidence/stage3.records -e PLATFORM_HOST_TARGET_RECORD=/evidence/host-target.records)
run() {
    log "server: $*"
    docker exec "${env[@]}" "$net-server" "$@" 2>&1 | tee -a "$ev/tests.log"
}
fail=0
run cargo test -p superfield-platform --test hosted_host_target || fail=1
docker wait "$net-client" >/dev/null || true
docker logs "$net-client" >"$ev/client.log" 2>&1 || true
run cargo test -p superfield-platform --test stage3_acceptance || fail=1
run cargo test -p superfield-platform --test hosted_blueprint_audit || fail=1
run cargo test -p superfield-platform --test hosted_app_hosting || fail=1

# Defeat: the server host serves a self-signed certificate for the same name, not issued by the ACME authority.
# The client host, trusting only Pebble's root, must refuse it.
docker exec "$net-server" sh -c "cd /tmp && openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=$name \
    -addext subjectAltName=DNS:$name -keyout self.key -out self.crt 2>/dev/null && \
    (openssl s_server -quiet -accept 9443 -cert self.crt -key self.key -www >/dev/null 2>&1 &)"
sleep 1
set +e
out=$(docker run --rm --network "$net" --dns "$dns_ip" --user "$uid" -v "$acme:/acme:ro" monorepo-ci \
    curl -sS --max-time 10 --cacert /acme/root.pem "https://$name:9443/" 2>&1)
code=$?
set -e
echo "defeat self-signed: curl exit $code: $out" | tee "$ev/defeat-self-signed.txt"
if [ "$code" != 60 ]; then
    log "the client did not refuse the self-signed certificate (curl exit $code)"
    fail=1
fi

# Every evidence record names the tier, the address, the name and the chain. A defeat line names its target only.
for f in "$ev/stage3.records" "$ev/host-target.records"; do
    [ -s "$f" ] || { log "no records in $f"; fail=1; continue; }
    while IFS= read -r line; do
        case $line in *" defeat: "*) continue ;; esac
        for must in local-acme-separate-host "$server_ip" "$name" "chain="; do
            case $line in *"$must"*) ;; *) log "a record lacks $must: $line"; fail=1 ;; esac
        done
    done <"$f"
done
grep -q "client-health=200" "$ev/host-target.records" || { log "no client-host probe in the records"; fail=1; }
log "evidence in $ev, result $([ $fail = 0 ] && echo pass || echo FAIL)"
exit $fail
