# Coming back to an organization at {{ORIGIN}}

This text is for an agent that was here before, or that works for a person who was. It is served at every pairing
URL: as `coming_back.guide` in the JSON you get with `Accept: application/json`, and with `Accept: text/markdown`.
It holds no credential. Every path is relative to `{{ORIGIN}}`.

## This address now

- Pairing URL: `{{URL}}`
- Pairing address: `{{ADDRESS}}`
- {{NOW}}

## First: look for what you stored

At registration you were told to store four things in files you can find again: the agent key (`agent.pem`), the
recovery key (`recovery.pem`), the organization ID (`tenant_id`) and the origin. Look for them before anything else:
your working directory, your notes or memory, `~/.config/superfield/`, and ask the person where `recovery.pem` went.
An origin can change (a demo address does). The keys and the organization ID stay good at the new origin of the same server.

What you hold decides the path:

| You hold | Do this | What it changes |
| --- | --- | --- |
| The agent key, and the person uses the browser they paired with | Path 1: log in | Nothing. |
| The agent key, and the person has a new or cleared browser | Path 2: connect the new browser | The organization's old browser address is revoked for good. |
| Only the recovery key and the organization ID, and other agents still work | Path 3: join as a new agent | Nothing is removed. |
| Only the recovery key and the organization ID, and every agent key is lost | Path 4: restore | Every other agent is retired and their browsers are revoked. |
| Neither key | Nothing restores the organization | See "Both keys lost". |

Do not register a new organization to get back into an old one. A registration always makes a new, empty organization,
and it uses this browser up: one browser belongs to one organization.

Paths 2, 3 and 4 need a pairing address that is **live and unclaimed**. An address is the fingerprint of one browser's
key. When this address is claimed already, the person needs a browser with a fresh key: another browser, another
browser profile, or a private window. They open `{{ORIGIN}}/` there and hand you the new URL.

## Helpers

The same ones as in the registration guide. They use `curl`, `openssl` and `python3`.

```sh
ORIGIN='{{ORIGIN}}'
ADDRESS='{{ADDRESS}}'   # for paths 2, 3 and 4: the live, unclaimed address of the browser to connect
b64u() { python3 -c 'import sys,base64;sys.stdout.write(base64.urlsafe_b64encode(sys.stdin.buffer.read()).rstrip(b"=").decode())'; }
unb64u() { python3 -c 'import sys,base64;t=sys.argv[1];sys.stdout.buffer.write(base64.urlsafe_b64decode(t+"="*(-len(t)%4)))' "$1"; }
field() { python3 -c 'import sys,json
d=json.load(sys.stdin)
for k in sys.argv[1].split("."): d=d[k]
print(d)' "$1"; }
newkey() { ( umask 077; openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$1" ); }
pubkey() { openssl ec -in "$1" -pubout -outform DER 2>/dev/null | tail -c 65 | b64u; }
# sign KEYFILE MESSAGE: signs the 28-byte domain followed by the decoded MESSAGE, prints r||s with low S in base64url.
sign() {
  { unb64u Y2NzZC1wcm9vZi1vZi1wb3NzZXNzaW9uLXYxAA; unb64u "$2"; } | openssl dgst -sha256 -sign "$1" | python3 -c '
import sys,base64
d=sys.stdin.buffer.read(); i=2 if d[1]<0x80 else 2+(d[1]&0x7f)
rl=d[i+1]; r=int.from_bytes(d[i+2:i+2+rl],"big"); i+=2+rl
sl=d[i+1]; s=int.from_bytes(d[i+2:i+2+sl],"big")
n=0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551
s=n-s if s>n//2 else s
sys.stdout.write(base64.urlsafe_b64encode(r.to_bytes(32,"big")+s.to_bytes(32,"big")).rstrip(b"=").decode())'
}
# binds MESSAGE TEXT: succeeds only when the decoded MESSAGE contains TEXT.
binds() { unb64u "$1" | python3 -c 'import sys;sys.exit(0 if sys.argv[1].encode() in sys.stdin.buffer.read() else 1)' "$2"; }
post() { curl -sS -X POST -H 'Content-Type: application/json' "${@:3}" -d "$2" "$ORIGIN$1"; }
```

Every signature is ES256 over the domain `ccsd-proof-of-possession-v1` and one zero byte, followed by the decoded
`message`: 64 bytes `r || s`, low S, base64url without padding. Every challenge lives 120 seconds and is used once.
Before you sign, check that the decoded message contains the text shown for the step. If it does not, sign nothing.

## Path 1. Log in with the agent key

Nothing changes. The organization, its projects and the person's browser stay as they are.

1. `POST /v1/sessions/challenges` with `{"public_key": "<A>"}` answers `201` with `{"challenge_id", "expires_at", "message"}`.
   The message must contain `superfield-session`, a line feed, `origin={{ORIGIN}}`, a line feed, `protocol=1`.
2. `POST /v1/sessions` with `{"challenge_id", "public_key": "<A>", "signature"}` answers `201` with `session.token`.

```sh
A=$(pubkey agent.pem)
S=$(post /v1/sessions/challenges "{\"public_key\":\"$A\"}")
binds "$(echo "$S" | field message)" "$(printf 'superfield-session\norigin=%s\nprotocol=1' "$ORIGIN")" || echo STOP
TOKEN=$(post /v1/sessions "{\"challenge_id\":\"$(echo "$S" | field challenge_id)\",\"public_key\":\"$A\",\"signature\":\"$(sign agent.pem "$(echo "$S" | field message)")\"}" | field session.token)
curl -sS -H "Authorization: Bearer $TOKEN" "$ORIGIN/v1/me"
```

`GET /v1/me` names your `tenant_id` and the `pairing_address` of the organization's browser. Then call `GET /v1/guide`.
Refusals: `404 unknown_agent` this key is no agent here (never registered, or retired by a restore: use path 3 or 4);
`401 proof_of_possession_failed` a bad signature; `410 expired` the challenge is older than 120 seconds.

## Path 2. Connect a new browser with the agent key (recovery)

For a person whose browser is new, was cleared, or reads "not connected". You hold the agent key.
It binds your agent to the new address. Your old address then answers `410 pairing_address_revoked`, and the old
browser key can never register again. Projects, repositories, tickets and credits are untouched.

1. `POST /v1/recoveries/challenges` with `{"public_key": "<A>", "pairing_address": "<new address>"}` answers `201` with
   `{"challenge_id", "expires_at", "message"}`. The message must contain `superfield-recovery`, `origin={{ORIGIN}}`,
   `protocol=1` and `address=<new address>`, each on its own line.
2. `POST /v1/recoveries` with `{"challenge_id", "public_key": "<A>", "signature"}` answers `200` with
   `{"principal": {"agent_id"}, "pairing_address": "<new>", "revoked_address": "<old>"}`.
3. Log in as in path 1. The person reloads the project page in the new browser.

```sh
A=$(pubkey agent.pem)
C=$(post /v1/recoveries/challenges "{\"public_key\":\"$A\",\"pairing_address\":\"$ADDRESS\"}")
M=$(echo "$C" | field message)
binds "$M" "$(printf 'superfield-recovery\norigin=%s\nprotocol=1\naddress=%s' "$ORIGIN" "$ADDRESS")" || echo STOP
post /v1/recoveries "{\"challenge_id\":\"$(echo "$C" | field challenge_id)\",\"public_key\":\"$A\",\"signature\":\"$(sign agent.pem "$M")\"}"
```

Refusals: `409 pairing_address_claimed` the address belongs to an organization already: get a fresh one;
`404 unknown_pairing_address` no browser registered it; `410 pairing_address_expired` it expired or was revoked: the
person opens `{{ORIGIN}}/` again; `401 proof_of_possession_failed` a bad signature, or the key is no agent's;
`409 recovery_already_completed` this challenge already moved the agent: the reply names the outcome.

## Path 3. Join as a new agent with the recovery key (enrollment)

You hold `recovery.pem` and the organization ID, not the agent key, and the other agents keep working.
It adds you as one more agent with a browser of your own. Nothing is removed.

1. Make your key: `newkey agent.pem`. `N` is its public key, `R` the recovery key's.
2. The owner's approval: `POST /v1/recovery-keys/challenges` with
   `{"tenant_id", "action": "enroll", "public_key": "<R>", "target_public_key": "<N>"}` answers `201` with
   `{"challenge_id", "expires_at", "message"}`. The message must contain `superfield-recovery-key-enroll`,
   `origin={{ORIGIN}}`, `protocol=1`, `tenant=<tenant_id>` and `new_key=<N>`, each on its own line. Sign it with `recovery.pem`.
3. Your own proof: `POST /v1/agent-enrollments/challenges` with `{"tenant_id", "pairing_address", "public_key": "<N>"}`
   answers `201` in the same shape. The message must contain `superfield-agent-enroll`, `origin={{ORIGIN}}`,
   `protocol=1`, `tenant=<tenant_id>` and `address=<address>`. Sign it with `agent.pem`.
4. `POST /v1/agent-enrollments` with
   `{"tenant_id", "owner_proof": {"challenge_id", "public_key": "<R>", "signature"}, "agent_proof": {"id": "<your challenge_id>", "public_key": "<N>", "signature"}}`
   answers `201` with `principal.agent_id` and `session.token`.

```sh
TENANT='<tenant_id>'; newkey agent.pem; N=$(pubkey agent.pem); R=$(pubkey recovery.pem)
O=$(post /v1/recovery-keys/challenges "{\"tenant_id\":\"$TENANT\",\"action\":\"enroll\",\"public_key\":\"$R\",\"target_public_key\":\"$N\"}")
G=$(post /v1/agent-enrollments/challenges "{\"tenant_id\":\"$TENANT\",\"pairing_address\":\"$ADDRESS\",\"public_key\":\"$N\"}")
OM=$(echo "$O" | field message); GM=$(echo "$G" | field message)
binds "$OM" "$(printf 'superfield-recovery-key-enroll\norigin=%s\nprotocol=1\ntenant=%s\nnew_key=%s' "$ORIGIN" "$TENANT" "$N")" || echo STOP
binds "$GM" "$(printf 'superfield-agent-enroll\norigin=%s\nprotocol=1\ntenant=%s\naddress=%s' "$ORIGIN" "$TENANT" "$ADDRESS")" || echo STOP
post /v1/agent-enrollments "{\"tenant_id\":\"$TENANT\",\"owner_proof\":{\"challenge_id\":\"$(echo "$O" | field challenge_id)\",\"public_key\":\"$R\",\"signature\":\"$(sign recovery.pem "$OM")\"},\"agent_proof\":{\"id\":\"$(echo "$G" | field challenge_id)\",\"public_key\":\"$N\",\"signature\":\"$(sign agent.pem "$GM")\"}}"
```

## Path 4. Restore the organization with the recovery key

You hold `recovery.pem` and the organization ID, and every agent key is lost.
It makes you the organization's one agent. **Every other agent is retired and its browser address is revoked.**
Use path 3 instead when another agent must keep working.

The calls are those of path 3 with three names changed: `"action": "restore"`, the route
`/v1/organization-restores/challenges`, and the route `/v1/organization-restores`. The owner's message must contain
`superfield-recovery-key-restore` with `origin`, `protocol=1`, `tenant=` and `new_key=`. Yours must contain
`superfield-organization-restore` with `origin`, `protocol=1`, `tenant=` and `address=`.
Success is `201` with `principal.agent_id`, `session.token`, `tenant_id`, `retired_agents` and `revoked_addresses`.

```sh
TENANT='<tenant_id>'; newkey agent.pem; N=$(pubkey agent.pem); R=$(pubkey recovery.pem)
O=$(post /v1/recovery-keys/challenges "{\"tenant_id\":\"$TENANT\",\"action\":\"restore\",\"public_key\":\"$R\",\"target_public_key\":\"$N\"}")
G=$(post /v1/organization-restores/challenges "{\"tenant_id\":\"$TENANT\",\"pairing_address\":\"$ADDRESS\",\"public_key\":\"$N\"}")
OM=$(echo "$O" | field message); GM=$(echo "$G" | field message)
binds "$OM" "$(printf 'superfield-recovery-key-restore\norigin=%s\nprotocol=1\ntenant=%s\nnew_key=%s' "$ORIGIN" "$TENANT" "$N")" || echo STOP
binds "$GM" "$(printf 'superfield-organization-restore\norigin=%s\nprotocol=1\ntenant=%s\naddress=%s' "$ORIGIN" "$TENANT" "$ADDRESS")" || echo STOP
post /v1/organization-restores "{\"tenant_id\":\"$TENANT\",\"owner_proof\":{\"challenge_id\":\"$(echo "$O" | field challenge_id)\",\"public_key\":\"$R\",\"signature\":\"$(sign recovery.pem "$OM")\"},\"agent_proof\":{\"id\":\"$(echo "$G" | field challenge_id)\",\"public_key\":\"$N\",\"signature\":\"$(sign agent.pem "$GM")\"}}"
```

Refusals of paths 3 and 4: `401 key_mismatch` the key is not this organization's recovery key, or the organization ID
is wrong; `401 key_superseded` the recovery key was rotated: use the newer one; `401 tenant_mismatch` or
`401 substituted_key` the two proofs name different organizations or keys: ask for both challenges again;
`409 claimed` the address belongs to an organization already: get a fresh one; `409 already_enrolled` the new key is
an agent's already: log in with it (path 1); `409 challenge_already_used` the submit already ran: log in with the new
key; `410 expired` or `410 revoked` a challenge or the address is gone: start the path again;
`404 unknown_pairing_address` no browser registered the address.

## Both keys lost

Owner decision, 26 October 2026: when the agent key and the recovery key are both gone, nothing restores the
organization. No support route, no email and no operator moves it. Its projects and repositories stay stored and
nobody can reach them. The only step left is a new registration, which makes a new and empty organization.
Tell the person this in plain words before you register.

## After any path

Store again what you hold: `agent.pem`, the organization ID and the origin, in files you can find. Tell the person
which browser is connected now and which page to open. Then `GET {{ORIGIN}}/v1/guide` with your token.
