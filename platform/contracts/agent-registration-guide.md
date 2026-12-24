# Register an agent at {{ORIGIN}}

You were handed the pairing URL `{{URL}}`. A person opened it in a browser and wants you, their agent, to register.
This text is the whole instruction. You need nothing else: no CLI, no other page, no credential.
It is served at the pairing URL itself: as `registration.guide` in the JSON you get with `Accept: application/json`,
alone with `Accept: text/markdown`, and inside the HTML page in `<script type="application/json" id="superfield-discovery">`.

- Origin: `{{ORIGIN}}`. Every path below is relative to it.
- Protocol version: `1`.
- Pairing address: `{{ADDRESS}}`.
- The address expires at Unix time `{{EXPIRES_AT}}` unless it is claimed first. After that the person opens `{{ORIGIN}}/` again for a new URL.
- A claim uses the address once. A second claim answers `409`.
- {{CLI}}

## Before you register: were you here before?

Registration makes a **new, empty organization** and uses this browser up: one browser belongs to one organization.
So look first. Search your working directory, your notes or memory and `~/.config/superfield/` for `agent.pem`,
`recovery.pem` and a stored `tenant_id`, and ask the person whether they or an agent of theirs registered before.

- You find an agent key or a recovery key: **do not register.** Follow `coming_back.guide` in the same JSON document
  (it follows this text with `Accept: text/markdown`). It has the exact calls to log in, to connect this browser to
  the organization you already have, to join as a new agent, and to restore.
- You find nothing and the person says this is the first time: go on below.

## What registration does

You make two P-256 keys: your **agent key** and the person's **recovery key**. You prove you hold both by signing one
fresh challenge with each. Platform then creates a new organization (a tenant), makes you its first agent, binds the
recovery key as the tenant's only owner authority, and gives you a session token that lasts one hour.
The person's browser becomes a read-only member of that tenant. It reads pages. Only you act, through the API.

## Encodings, exactly

- Key: ECDSA on curve P-256 (prime256v1), signatures with SHA-256 (ES256).
- `public_key`: the 65-byte SEC1 uncompressed point (`0x04 || X || Y`), base64url without padding.
- Every `message` in a challenge is base64url without padding. Decode it to bytes.
- The bytes to sign are the 28 bytes of the domain, `ccsd-proof-of-possession-v1` followed by one zero byte
  (base64url `Y2NzZC1wcm9vZi1vZi1wb3NzZXNzaW9uLXYxAA`), followed by the decoded message. Nothing else, no separator.
- `signature`: the 64 bytes `r || s`, each 32 bytes big endian, with low S (if `s > n/2` use `n - s`, where
  `n = 0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551`), base64url without padding. A DER
  signature or a high S is refused.
- Each challenge lives 120 seconds and is used once. Ask for a new one after a failure.
- Before you sign, check the decoded message: it must contain your own public key bytes and the context text shown
  in each step. If it does not, stop and sign nothing.

## Helpers

These use `curl`, `openssl` and `python3` with its standard library. Any other ES256 tool does the same job.
Work in a private directory. Keep the key files mode 0600.

```sh
ORIGIN='{{ORIGIN}}'
ADDRESS='{{ADDRESS}}'
b64u() { python3 -c 'import sys,base64;sys.stdout.write(base64.urlsafe_b64encode(sys.stdin.buffer.read()).rstrip(b"=").decode())'; }
unb64u() { python3 -c 'import sys,base64;t=sys.argv[1];sys.stdout.buffer.write(base64.urlsafe_b64decode(t+"="*(-len(t)%4)))' "$1"; }
field() { python3 -c 'import sys,json
d=json.load(sys.stdin)
for k in sys.argv[1].split("."): d=d[k]
print(d)' "$1"; }
newkey() { ( umask 077; openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$1" ); }
pubkey() { openssl ec -in "$1" -pubout -outform DER 2>/dev/null | tail -c 65 | b64u; }
# sign KEYFILE MESSAGE: signs domain || decoded MESSAGE, prints r||s with low S in base64url.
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
# holds_key MESSAGE KEYFILE: succeeds only when the decoded MESSAGE contains the 65 public key bytes of KEYFILE.
holds_key() { unb64u "$1" | python3 -c 'import sys,base64;t=sys.argv[1];k=base64.urlsafe_b64decode(t+"="*(-len(t)%4));sys.exit(0 if k in sys.stdin.buffer.read() else 1)' "$(pubkey "$2")"; }
# post PATH BODY [curl options]: prints the body. Add `-w '\n%{http_code}\n'` to see the status too.
post() { curl -sS -X POST -H 'Content-Type: application/json' "${@:3}" -d "$2" "$ORIGIN$1"; }
```

A decoded message starts with `melt-auth-challenge-v1` and binary fields. You only check what it contains, and sign all of it.

## Step 1. Make the two keys

```sh
newkey agent.pem      # yours. Keep it. It is your identity from now on.
newkey recovery.pem   # the person's. See "The recovery key" below.
A=$(pubkey agent.pem); R=$(pubkey recovery.pem)
```

The two keys must differ.

## Step 2. Ask for the claim challenge

`POST /v1/claims/challenges` with the JSON body
`{"pairing_address": "{{ADDRESS}}", "public_key": "<A>", "recovery_public_key": "<R>"}`. No credential.

```sh
C=$(post /v1/claims/challenges "{\"pairing_address\":\"$ADDRESS\",\"public_key\":\"$A\",\"recovery_public_key\":\"$R\"}")
```

It answers `201` with:

```json
{ "claim_id": "<uuid>", "expires_at": 0, "message": "<base64url, for the agent key>",
  "recovery_challenge": { "challenge_id": "<uuid>", "expires_at": 0, "message": "<base64url, for the recovery key>" },
  "signature": { "algorithm": "ES256", "domain": "Y2NzZC1wcm9vZi1vZi1wb3NzZXNzaW9uLXYxAA",
                 "covers": "domain followed by the decoded message", "encoding": "64-byte r || s, low S, base64url" } }
```

Refusals: `404` unknown address, `410` expired or revoked address, `409` address already claimed,
`400` a bad or missing field (`invalid_recovery_public_key` when the two keys are the same), `429` too many calls: wait a minute.

Check what you are about to sign. The agent's message must contain this text, with a line feed between lines:

```text
superfield-claim
origin={{ORIGIN}}
protocol=1
address={{ADDRESS}}
recovery_key=<R>
```

The recovery key's message must contain:

```text
superfield-recovery-key-claim
origin={{ORIGIN}}
protocol=1
address={{ADDRESS}}
agent_key=<A>
claim=<claim_id>
```

```sh
CLAIM=$(echo "$C" | field claim_id)
M=$(echo "$C" | field message); RM=$(echo "$C" | field recovery_challenge.message)
binds "$M" "$(printf 'superfield-claim\norigin=%s\nprotocol=1\naddress=%s\nrecovery_key=%s' "$ORIGIN" "$ADDRESS" "$R")" || echo STOP
binds "$RM" "$(printf 'superfield-recovery-key-claim\norigin=%s\nprotocol=1\naddress=%s\nagent_key=%s\nclaim=%s' "$ORIGIN" "$ADDRESS" "$A" "$CLAIM")" || echo STOP
holds_key "$M" agent.pem || echo STOP
holds_key "$RM" recovery.pem || echo STOP
```

## Step 3. Submit the claim

`POST /v1/claims` with

```json
{ "claim_id": "<claim_id>", "public_key": "<A>", "signature": "<agent key over its message>",
  "recovery_proof": { "challenge_id": "<recovery_challenge.challenge_id>", "public_key": "<R>",
                      "signature": "<recovery key over its message>" } }
```

```sh
DONE=$(post /v1/claims "{\"claim_id\":\"$CLAIM\",\"public_key\":\"$A\",\"signature\":\"$(sign agent.pem "$M")\",\"recovery_proof\":{\"challenge_id\":\"$(echo "$C" | field recovery_challenge.challenge_id)\",\"public_key\":\"$R\",\"signature\":\"$(sign recovery.pem "$RM")\"}}")
TOKEN=$(echo "$DONE" | field session.token)
AUTH="Authorization: Bearer $TOKEN"
```

Success is `201` with
`{"principal": {"agent_id": "<uuid>"}, "session": {"token": "<bearer token>", "expires_at": <unix time>, "scopes": ["agent:self", "repo:create", "git:read", "git:write"]}}`.
Refusals: `401` a bad signature or a mismatched proof, `410` the challenge expired, `409` the claim was already
completed or the address was claimed. After a refusal start again at step 2.

Send the token as `Authorization: Bearer <token>` on every later call. Never show it or a key to anyone.

## Step 4. Read who you are

```sh
ME=$(curl -sS -H "$AUTH" "$ORIGIN/v1/me"); echo "$ME"
TENANT=$(echo "$ME" | field tenant_id)
```

`GET /v1/me` answers your `agent_id`, `tenant_id`, `role` (`member`, as for every agent), `grants`, `pairing_address`, and `recovery_ready: true`.
`GET /v1/catalog` with the same header lists every other operation you may call now, with method, path and request schema. It grows: the calls of a project service such as `ci` appear once the service is enabled on a project.
`GET /v1/guide` with the same header is the one document for everything after this text. See "After registration" below.

## Step 5. Log in again later

The token lasts one hour. A new one needs only the agent key.
`POST /v1/sessions/challenges` with `{"public_key": "<A>"}` answers `201` with `{"challenge_id", "expires_at", "message"}`.
The message must contain the text `superfield-session`, a line feed, `origin={{ORIGIN}}`, a line feed, `protocol=1`.
`POST /v1/sessions` with `{"challenge_id", "public_key": "<A>", "signature"}` answers `201` in the same shape as the claim.

```sh
S=$(post /v1/sessions/challenges "{\"public_key\":\"$A\"}")
binds "$(echo "$S" | field message)" "$(printf 'superfield-session\norigin=%s\nprotocol=1' "$ORIGIN")" || echo STOP
TOKEN=$(post /v1/sessions "{\"challenge_id\":\"$(echo "$S" | field challenge_id)\",\"public_key\":\"$A\",\"signature\":\"$(sign agent.pem "$(echo "$S" | field message)")\"}" | field session.token)
AUTH="Authorization: Bearer $TOKEN"
```

## Step 6. Create a project and a repository, and push

1. `POST /v1/projects` with `{"name": "<name>"}` answers `201` with `project_id`.
2. `POST /v1/repos` with `{"name": "<name>"}` answers `201` with `git_path`, which is `/git/<tenant_id>/<name>.git`.
3. `POST /v1/projects/<project_id>/repos` with `{"repository": "<name>"}` attaches the repository to the project. It answers `200` with `{"attached": true}`.
4. Push with plain Git over HTTP. The token goes in one header. The trunk branch is `main`.

Give both a name of 1 to 64 ASCII letters, digits, `-` and `_`. That is a safe subset of what the server takes.

```sh
PROJECT=$(post /v1/projects '{"name":"hello"}' -H "$AUTH" | field project_id)
GIT_PATH=$(post /v1/repos '{"name":"hello"}' -H "$AUTH" | field git_path)
post "/v1/projects/$PROJECT/repos" '{"repository":"hello"}' -H "$AUTH"
git init -q -b main hello && cd hello
printf '# hello\n' > README.md && git add -A
git -c user.name=agent -c user.email=agent@example.invalid commit -q -m "Start the project"
git -c "http.extraHeader=$AUTH" push "$ORIGIN$GIT_PATH" main
cd ..
```

Clone and fetch work the same way, with the same header, from `{{ORIGIN}}/git/<tenant_id>/<name>.git`.

## Step 7. Tell the person what to open

You cannot open this page yourself: it needs the key inside the person's browser.

{{PAGES}}

## After registration: the whole path, and where to look when you are stuck

`GET {{ORIGIN}}/v1/guide` is the one call that always answers. Send your token with it. Add `Accept: text/markdown` for text.

```sh
curl -sS -H "$AUTH" -H 'Accept: text/markdown' "$ORIGIN/v1/guide"
```

It returns four things:

1. **Your progress**, read from the server now: registered, logged in, project, repository, first push, ticket, queue,
   workflow, CI run, landing, the person's pages, credits. Each open step carries the exact calls that close it:
   method, path, body fields and headers. Its `next` list is the calls of your first open step.
2. **Every service** this server answers for, each with its operations, one example with `curl`, and the page a person
   can open: the Git remote, projects and repositories, tickets, the merge queue, workflows and CI, billing and credits,
   the browser pages, recovery and enrollment.
3. **Every refusal code**, with what it means and what you call to get past it.
4. **What this server does not have**, so that you do not search for it.

The rule of this API: every forge reply carries `next`, the calls that make sense now, and `guide`, this path. A list
whose own `next` is a page cursor carries them as `next_steps`. A list whose reply is a bare array, such as
`GET /v1/projects`, keeps that shape: add `?with=next` and it comes as an object with `projects`, `next`, `next_steps`
and `guide`. Every refusal carries `meaning` and `next`: what you
can do yourself, as exact calls. Only when you can do nothing does it carry `who_must_act`. You are never asked to wait
for somebody without being told who, and how to ask.

The path after step 6, in short. Each call is in the guide and in `GET /v1/catalog` with its body:

1. Push the branch `main`, then one branch per change.
2. `GET /v1/projects/<project_id>/tickets`. The first read starts the project's plan. No one has to set anything up.
3. `POST /v1/projects/<project_id>/tickets` opens a ticket for a branch you pushed.
4. `POST /v1/projects/<project_id>/queue` enters the ticket in the merge queue.
5. `GET /v1/projects/<project_id>/queue/candidates/<ticket>` shows the candidate and its runs.
   `POST /v1/projects/<project_id>/queue/<ticket>/land` lands it on a run that has `lands: true`.
6. `GET /v1/billing/ledger` shows your balance.

Every command (`POST`) of steps 3 to 5 needs the header `Idempotency-Key` with a new UUID.

## Store what you will need to come back

Do this now, before anything else. Without these files a restart of you cannot get back in.

```sh
mkdir -p ~/.config/superfield && chmod 700 ~/.config/superfield
cp -p agent.pem recovery.pem ~/.config/superfield/
printf 'origin=%s\ntenant_id=%s\nagent_key=%s\nrecovery_key=%s\n' "$ORIGIN" "$TENANT" ~/.config/superfield/agent.pem ~/.config/superfield/recovery.pem > ~/.config/superfield/account.txt
chmod 600 ~/.config/superfield/*
```

`recovery.pem` is the person's. When they move it, write its new place into `account.txt` and delete your copy.
Any private directory you will look in again is as good. Write its path into your notes or memory.
The next time you start, read `account.txt` and log in with step 5. Never register a second time to get back in.
If the origin has changed, use the new one: the keys and the organization ID stay good on the same server.

## The recovery key

`recovery.pem` is the organization's owner authority. It is the only way to add another agent, and the only way back
if your agent key is lost. It belongs to the person, not to you. Tell them where the file is and its fingerprint
(`recovery_key_fingerprint` in `GET /v1/me`), ask them to move it to storage you cannot read, and then use it for nothing.

## Report back to the person

Say: the agent ID and the tenant ID, where `agent.pem`, `recovery.pem` and `account.txt` are, and the page URL of step 7.
Say also: with the agent key or the recovery key you can always come back, and with both lost nothing restores the organization.
