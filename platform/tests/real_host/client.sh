#!/usr/bin/env bash
# platform/tests/real_host/client.sh — the client host of platform/tests/real_host/run.sh.
# It waits for the deployed edge's handoff file, then reaches app.superfield.co the way a user's machine does:
# the name through its DNS server (CoreDNS), TLS validated against the ACME authority's root only, never a
# client-side resolve override. It writes /handoff/client-result, one line of key=value fields.
set -uo pipefail
for _ in $(seq 1 3600); do
    [ -f /handoff/ready ] && break
    sleep 1
done
[ -f /handoff/ready ] || { echo "client: no ready file" >&2; exit 1; }
origin=$(sed -n 's/^origin=//p' /handoff/ready)
url=$(sed -n 's/^url=//p' /handoff/ready)
token=$(sed -n 's/^token=//p' /handoff/ready)
port=$(sed -n 's/^port=//p' /handoff/ready)
host=${origin#https://}
host=${host%%:*}
me=$(hostname -i | awk '{print $1}')
dns=$(awk '/^nameserver/{print $2; exit}' /etc/resolv.conf)
resolved=$(getent hosts "$host" | awk '{print $1}')

health=$(curl -sS --max-time 20 --cacert /acme/root.pem -o /dev/null -w '%{http_code}' "$origin/health" 2>&1)
work=$(mktemp -d)
if git -c http.sslCAInfo=/acme/root.pem -c "http.extraHeader=Authorization: Bearer $token" \
    clone --quiet "$url" "$work/copy" 2>"$work/err" && [ -f "$work/copy/README.md" ]; then
    clone=ok
else
    clone="failed($(tr '\n' ' ' <"$work/err"))"
fi
chain=$(openssl s_client -connect "$host:$port" -servername "$host" -showcerts </dev/null 2>/dev/null |
    awk '/^ *[0-9]+ s:/{s=$0} /^ *i:/{print s" "$0}' | sed 's/  */ /g' | tr '\n' ';')
verify=$(openssl s_client -connect "$host:$port" -servername "$host" -verify_hostname "$host" \
    -CAfile /acme/root.pem </dev/null 2>/dev/null | awk -F': ' '/Verify return code/{print $2; exit}')
line="client-host=$me client-dns=$dns client-resolved=$host->$resolved client-health=$health"
line="$line client-git-clone=$clone client-verify=\"$verify\" client-chain=\"$chain\""
echo "$line"
echo "$line" >/handoff/client-result.tmp
mv /handoff/client-result.tmp /handoff/client-result
