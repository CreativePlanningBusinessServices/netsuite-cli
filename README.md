# netsuite-cli

A NetSuite REST API command-line tool built for AI agents, not humans typing at a terminal.
Every subcommand takes explicit, typed flags (no interactive prompts beyond one-time auth
setup), emits a single JSON value on stdout on success, and reports failures as a single JSON
object on stderr with a predictable exit code — so an agent can invoke it, parse the result, and
branch on outcome without screen-scraping. It covers record CRUD and special operations
(transform, form previews, select options, attach/detach), bulk batch writes, SuiteQL,
RESTlets, metadata discovery, system endpoints, async jobs, and raw passthrough requests against
any number of NetSuite accounts, switching between them with one flag.

## Quick start for AI agents

```bash
# Install: grab the release asset for your platform (or: cargo install --git <repo URL>)
gh release download -R CreativePlanningBusinessServices/netsuite-cli \
    --pattern "*aarch64-apple-darwin*" && unzip -o netsuite-cli-*.zip
install -m 0755 netsuite-cli "$HOME/.local/bin/"   # any writable PATH dir

# Bootstrap — with the built-in client ID (release builds), no NetSuite UI setup needed:
netsuite-cli account login bootstrap        # one browser login — account discovered, no ids needed
netsuite-cli account cert generate
netsuite-cli account cert upload --cert netsuite-m2m-cert.pem --account bootstrap
netsuite-cli account add <alias> --account-id <ID> --flow m2m \
    --cert-id <certificateId from upload> --key netsuite-m2m-key.pem
netsuite-cli account test --account <alias>
# (or, with credentials from a manually created integration record — see "NetSuite setup":)
# netsuite-cli account add <alias> --account-id <ID> --flow m2m \
#     --client-id <CLIENT_ID> --cert-id <CERT_ID> --key <key.pem>

# The three commands that cover most work
netsuite-cli describe --list                       # what record types exist?
netsuite-cli suiteql "SELECT id, entityid FROM customer" --limit 10
netsuite-cli record get customer <id> --expand-sub-resources
```

Everything prints JSON on stdout; errors are JSON on stderr with deterministic
exit codes (see [Output contract](#output-contract)). Agents should load
[`skills/netsuite-cli/SKILL.md`](skills/netsuite-cli/SKILL.md) for command
selection, recipes, and error triage.

## Install

Download the archive for your platform from the [Releases page](https://github.com/CreativePlanningBusinessServices/netsuite-cli/releases),
unzip it, and put `netsuite-cli` (or `netsuite-cli.exe` on Windows) on your `PATH`. Asset names use
the release's `v`-prefixed git tag (e.g. tag `v0.1.0`), not the bare crate version. Releases are
published for:

- `netsuite-cli-v0.1.0-aarch64-apple-darwin.zip` (Apple Silicon Mac)
- `netsuite-cli-v0.1.0-x86_64-apple-darwin.zip` (Intel Mac)
- `netsuite-cli-v0.1.0-x86_64-pc-windows-msvc.zip` (Windows)
- `netsuite-cli-v0.1.0-x86_64-unknown-linux-musl.zip` (Linux, x86_64)
- `netsuite-cli-v0.1.0-aarch64-unknown-linux-musl.zip` (Linux, arm64)

Once installed, `netsuite-cli update` checks GitHub Releases for a newer version and installs it
in place — see [Updating](#updating).

## Linux, containers and cloud sessions

The Linux binaries (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) are static, so they
run on any distribution, including Alpine and minimal images.

```bash
# or, without `gh`, the zip from https://github.com/CreativePlanningBusinessServices/netsuite-cli/releases
gh release download -R CreativePlanningBusinessServices/netsuite-cli --pattern "*$(uname -m)-unknown-linux-musl*"
unzip -o netsuite-cli-*.zip && install -m 0755 netsuite-cli "$HOME/.local/bin/"

export NETSUITE_CLI_SECRET_STORE=file
az keyvault secret show --vault-name <vault> --name <secret> --query value -o tsv |
  netsuite-cli account add prod --account-id 1234567 --flow m2m \
    --client-id <CLIENT_ID> --cert-id <CERT_ID> --key -
```

- **Credentials:** Linux has no credential store that works without a desktop login, so commands
  that need one fail until `NETSUITE_CLI_SECRET_STORE=file` is set. That keeps credentials in
  `~/.config/netsuite-cli/secrets/`, one file each, readable only by you and **not encrypted**.
  Anything running as the same user can read them, so use a low-privilege credential made for
  this purpose. To keep them off the disk, mount a tmpfs at `~/.config/netsuite-cli`.
- **Use `--flow m2m`** for unattended work. `--key -` reads the private key from stdin.
- **Browser logins** (`account login`, `--flow auth-code`, `account soap-auth`) need a person:
  add `--paste` and open the printed URL on any machine. NetSuite replaces the auth-code refresh
  token on each use, so do not copy an account between machines.
- **Setup scripts:** some cloud environments run the setup script before environment variables
  are set, and save its files for later sessions. Install the binary there, and add accounts in a
  step that runs in each session, such as a Claude Code SessionStart hook.
- **Network:** `HTTPS_PROXY` is honored, and the system CA store is trusted as well as the
  built-in roots, so a proxy that inspects HTTPS works. Allow
  `<account>.suitetalk.api.netsuite.com` and `<account>.restlets.api.netsuite.com`.

## NetSuite setup

### The built-in client ID (skip the integration record)

Every `account add` needs an OAuth client ID, which normally means someone creates a NetSuite
**Integration record** first (next section). Release builds instead embed the org's prebuilt
integration's Client ID at compile time (`NETSUITE_CLI_BUILTIN_CLIENT_ID`, a repository
variable read by the release workflow — a client ID for a PKCE public client is an
identifier, not a secret). With a built-in client ID, `--client-id` becomes optional on
`account add` (both flows) and on every `account cert` command, and the whole
[M2M bootstrap](#bootstrap-m2m-from-the-cli-certificate-rotation-api) runs without touching
the NetSuite UI:

1. `account login <alias>` — browser login using the built-in client ID. You don't even
   need the account id: NetSuite's login page lets you pick the account and role, and the CLI
   records whichever one you chose (`--account-id` pins it instead; `account add
   --flow auth-code` still works as before). This alone is a fully valid way to authenticate
   the CLI.
2. Use that login's access token to upload an M2M certificate over NetSuite's certificate
   rotation API (`account cert generate` + `account cert upload`).
3. `account add <alias> --account-id <ID> --flow m2m --cert-id <id> --key <key.pem>` — done;
   unattended M2M from here on.

Builds without an embedded ID (e.g. local `cargo build`) behave exactly as before:
`--client-id` is required, sourced from your own integration record. To embed one locally:
`NETSUITE_CLI_BUILTIN_CLIENT_ID=<id> cargo build --release`.

**The prebuilt integration record is OAuth 2.0-only — do not enable TBA on it.** Create it
with exactly:

- **OAuth 2.0 > Authorization Code Grant**, with **Public Client** checked and Redirect URI
  `http://localhost:8899/callback` (keep the older `https://localhost:8899/callback` registered
  alongside it — CLI versions before this one send the `https` URI, and NetSuite accepts a list);
- **OAuth 2.0 > Client Credentials (Machine to Machine) Grant**;
- scopes **REST Web Services**, **RESTlets**, and **SuiteAnalytics Connect** (the CLI's
  auth-code login always requests all three: `rest_webservices`, `restlets`, `suite_analytics`
  — a missing scope fails the login);
- **Token-Based Authentication left unchecked.**

Keeping TBA off this record is deliberate: recovering a lost TBA consumer secret requires
**Reset Credentials**, which rotates the Client ID — and rotating *this* record's Client ID
would invalidate the ID embedded in every distributed binary (until a new release) plus every
M2M certificate mapping. Saved-search (SOAP/TBA) auth instead uses its own separate,
TBA-only integration record — see [Saved searches (SOAP)](#saved-searches-soap) — whose
credentials can be reset without touching REST auth. A consequence: the SOAP setup that
`account add` offers to chain into needs that TBA record's consumer key/secret, never the
built-in client ID; answer `N` to the prompt if you don't have them at hand.

### Grants and the integration record

`netsuite-cli` supports two OAuth 2.0 grants, chosen per account with `account add --flow`:

- **`m2m`** (client credentials, machine-to-machine) — no browser, no user session, no refresh
  token to babysit; the CLI signs a fresh JWT assertion for every token request. Best for
  unattended/agent use against a service account.
- **`auth-code`** (authorization code + PKCE, public client) — impersonates a real logged-in
  user's permissions via a one-time browser login; issues a rotating refresh token that
  `netsuite-cli` persists automatically. Use this when the integration needs to act as a specific
  user rather than a dedicated integration record.

This checklist is for a **self-managed** integration record (no built-in client ID, or your
own separate setup). Both flows — and saved-search execution — *can* share a single NetSuite
**Integration record** created with everything enabled in the same save, which is the
fewest-moving-parts option for a personal/dev setup. The safer layout, and the one the org's
prebuilt integration uses, is to keep TBA on a **separate record** so a TBA credential reset
can never rotate the Client ID your OAuth flows and M2M certificate mappings depend on (see
[The Reset Credentials trap](#the-reset-credentials-trap-recovery-path) — skip step 2 below
in that case). **Setup > Integration > Manage Integrations > New**, then:

1. Give it a name.
2. Under **Authentication**, check **Token-Based Authentication** and
   **TBA: Authorization Flow**, and set the TBA **Callback URL** to
   `http://localhost:8899/callback` (used by saved-search auth; see
   [Saved searches (SOAP)](#saved-searches-soap)). The port must match any
   custom `--port` you pass to `account add`/`account soap-auth` (8899 is the
   default).
3. Under **OAuth 2.0**, enable the grant(s) you need — **Client Credentials
   (Machine to Machine) Grant** for `--flow m2m` and/or **Authorization Code
   Grant** for `--flow auth-code` — plus the **REST Web Services** and
   **RESTlets** scopes.
4. Save, then copy **both** values NetSuite shows you: the **Client ID** (`account add`
   needs it via `--client-id` whenever the built-in client ID isn't used) and the **Client Secret**
   (NetSuite's TBA screens — and this CLI's saved-search prompts — call the same
   pair the **consumer key** and **consumer secret**).
   **The secret is displayed only this once** — it is exactly what saved-search
   (TBA) auth asks for later, so store both in your password manager now.
   Recovering a lost secret means Reset Credentials, which rotates the Client ID
   and breaks every M2M certificate mapping.

`saved-search run` uses a third, separate authentication mechanism — Token-Based Authentication
(TBA) for SuiteTalk SOAP, not one of the two OAuth 2.0 grants above — enabled on the same
integration record by the checklist above; see [Saved searches (SOAP)](#saved-searches-soap).

### M2M (client credentials)

1. On the integration record from the setup checklist above (Client Credentials grant + scopes
   already enabled), note the **Client ID**.
2. Generate a certificate/key pair — `netsuite-cli account cert generate` does this in one
   step (EC P-256, 730 days), or use openssl directly. NetSuite accepts RSA (3072/4096-bit,
   signed with RSA-PSS) or EC (P-256/384/521) keys, with a maximum validity of 2 years
   (`-days 730`):

   ```bash
   # EC P-256 (recommended — smaller assertions, faster to sign)
   openssl req -new -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
     -pkeyopt ec_param_enc:named_curve \
     -keyout key.pem -out cert.pem -nodes -days 730

   # RSA-PSS 4096, if EC isn't acceptable in your environment
   openssl req -new -x509 -newkey rsa:4096 -keyout key.pem -out cert.pem \
     -nodes -days 730 -sha256 -sigopt rsa_padding_mode:pss -sigopt rsa_pss_saltlen:-1
   ```

   **On Windows, use an EC P-256 key** (already the recommended default everywhere): `account add
   --flow m2m` stores credentials in Windows Credential Manager, which rejects blobs over ~2560
   bytes (UTF-16-encoded), and a serialized RSA-4096 PEM comfortably exceeds that. `netsuite-cli`
   detects this and fails with a usage error rather than a cryptic keychain error; EC P-256 keys
   stay well under the limit on every platform.

   Both commands prompt for a subject (organization/common name, etc.) — any values are fine,
   NetSuite doesn't validate them. `key.pem` never leaves your machine; only `cert.pem` is
   uploaded.
3. Go to **Setup > Integration > Manage Authentication > OAuth 2.0 Client Credentials (M2M)
   Setup**, create a mapping between the integration's application, an entity (employee) and
   role, and upload `cert.pem`. Once saved, NetSuite shows a **Certificate ID** for that
   mapping — this is the JWT `kid` and goes to the CLI as `--cert-id`.
4. Register the account:

   ```bash
   netsuite-cli account add prod \
     --account-id 1234567 \
     --flow m2m \
     --client-id <integration Client ID> \
     --cert-id <Certificate ID from step 3> \
     --key ./key.pem
   ```

   `--account-id` is NetSuite's raw account ID (production accounts have no suffix; sandboxes
   look like `1234567_SB1`, release preview like `1234567_RP`, etc — visible in the account's
   URL or **Setup > Company > Company Information**).

### Bootstrap M2M from the CLI (certificate rotation API)

The manual steps above (generate with openssl, upload in the NetSuite UI) have a fully
CLI-driven equivalent built on NetSuite's [OAuth 2.0 Client Credentials certificate rotation
endpoint](https://docs.oracle.com/en/cloud/saas/netsuite/ns-online-help/article_92130837826.html):
authenticate once with the **auth-code flow** (using the [built-in client
ID](#the-built-in-client-id-skip-the-integration-record) or your own), then use that access
token to register an M2M certificate programmatically.

```bash
# 1. One-time browser login. The OAuth callback reports your user (entity) and role internal
#    ids and the CLI records them in config.toml for step 3's mapping.
netsuite-cli account add bootstrap --account-id 1234567 --flow auth-code

# 2. Generate an EC P-256 key + self-signed certificate (valid 730 days, NetSuite's max).
#    The key is written 0600 and never leaves the machine; only the cert is uploaded.
netsuite-cli account cert generate
# {"keyPath":"netsuite-m2m-key.pem","certPath":"netsuite-m2m-cert.pem","algorithm":"EC P-256",...}

# 3. Upload the certificate. This creates the M2M mapping (integration + entity + role) that
#    the UI's "OAuth 2.0 Client Credentials (M2M) Setup" page would, and returns the
#    certificate id NetSuite expects as the JWT kid.
netsuite-cli account cert upload --cert netsuite-m2m-cert.pem --account bootstrap
# {"certificateId":"NPMnRyPg-...","details":{...}}

# 4. Register the unattended M2M account with that certificate id.
netsuite-cli account add prod --account-id 1234567 --flow m2m \
    --cert-id NPMnRyPg-... --key netsuite-m2m-key.pem
netsuite-cli account test --account prod
```

Also available: `account cert list` (see what's registered, including expiry) and
`account cert revoke <certificateId>` (rotate a compromised or expiring cert — upload the
replacement first, re-run `account add --flow m2m` with the new id, then revoke the old one).

Notes and requirements:

- The logged-in role needs the **"Manage own OAuth 2.0 Client Credentials certificates"**
  permission (Setup type); without it the API returns 403. The token must carry the REST Web
  Services scope, which the CLI's auth-code login always requests.
- `--entity`/`--role` on `cert upload` override the recorded mapping ids (e.g. to map a
  service account instead of yourself); `--client-id` on any cert command overrides the
  integration whose certificates are managed.
- NetSuite allows at most **5 active certificates** per integration record; revoked and
  expired ones don't count. Max validity is 2 years (`account cert generate` defaults to it).
- M2M mappings are **not copied to sandboxes** and a **sandbox refresh clears them** — re-run
  steps 1–4 against the sandbox account id afterward.
- Accounts added with `--flow auth-code` by an older CLI version have no recorded entity/role;
  either pass `--entity`/`--role` explicitly or re-run `account add --flow auth-code`.

### Auth-code (authorization code + PKCE)

1. On the integration record from the setup checklist above (Authorization Code Grant + REST Web
   Services/RESTlets scopes already enabled), check **Public Client** (no client secret — the CLI
   authenticates with PKCE instead), add the **SuiteAnalytics Connect** scope (not part of the
   checklist's baseline, but needed for this flow), and set the **Redirect URI** to
   `http://localhost:8899/callback` (or `http://localhost:<port>/callback` if you'll pass a
   custom `--port` to `account add`/`account test --reauth`). Save and note the **Client ID**.
2. Register the account — this opens your default browser for a one-time login:

   ```bash
   netsuite-cli account add dev --account-id 1234567_SB1 --flow auth-code --client-id <Client ID>
   ```

   The CLI runs a short-lived local HTTP listener on `localhost:8899` to catch the OAuth
   redirect — the loopback interface, plain HTTP, as
   [RFC 8252 §7.3](https://datatracker.ietf.org/doc/html/rfc8252#section-7.3) prescribes for
   native apps. The redirect never leaves the machine, and the authorization code it carries is
   bound to the CLI process by PKCE and to the attempt by `state`. The listener exits as soon as
   it catches the redirect.

   **Upgrading from a CLI version that used `https://localhost:8899/callback`?** Add the `http://`
   URI to the integration record's Redirect URI list (NetSuite accepts several); leaving the
   `https://` one registered keeps older binaries working. If the record has only the `https://`
   URI, NetSuite's authorize page rejects the login before you ever reach the consent screen.
3. If the machine running `netsuite-cli` can't open a browser or receive the loopback redirect
   (headless box, SSH session, container), use `--paste` instead: it prints the login URL for you
   to open elsewhere, then waits for you to paste the full redirect URL back into the terminal:

   ```bash
   netsuite-cli account add dev --account-id 1234567_SB1 --flow auth-code --client-id <Client ID> --paste
   ```

Refresh tokens from this flow rotate on every use (NetSuite issues a new one each refresh,
default 48h validity, 168h max rotation window) and `netsuite-cli` persists the new one
automatically — you should never need to re-run `account add` unless the rotation window lapses,
in which case re-run it or use `account test --reauth`.

**Concurrent use:** because refresh tokens are one-time-use and rotate on every refresh, avoid
running multiple `netsuite-cli` commands concurrently against the same `auth-code` account when
its cached access token has expired — if two invocations race to refresh at once, only one
rotated refresh token wins and the loser's account is left needing re-authentication. `m2m`
accounts have no such constraint (each request is signed independently, with nothing that
rotates or can be raced), so they're the better choice when running commands in parallel, e.g.
from multiple agents.

## Usage

### Accounts and switching

Every command that talks to NetSuite resolves which account to use in this order:

1. `--account <alias>` flag
2. `NETSUITE_ACCOUNT` environment variable
3. the configured default account (`netsuite-cli config get default_account`, changed with
   `netsuite-cli account set-default <alias>`)

The first account you `account add` automatically becomes the default. Credentials are never
stored in the config file — only the alias, NetSuite account ID, and flow type live in
`config.toml`; OAuth secrets live in the OS keychain (Keychain on macOS, Credential Manager on
Windows), or in files on [Linux](#linux-containers-and-cloud-sessions).

```bash
netsuite-cli --account sandbox record list customer --q 'email CONTAIN "@acme.com"'
NETSUITE_ACCOUNT=sandbox netsuite-cli record list customer
netsuite-cli record list customer   # uses the configured default account
```

### `account` — manage stored accounts

```bash
$ netsuite-cli account list --pretty
{
  "accounts": [
    { "alias": "prod", "accountId": "1234567", "flow": "m2m", "default": true },
    { "alias": "sandbox", "accountId": "1234567_SB1", "flow": "auth-code", "default": false }
  ]
}

$ netsuite-cli account test --alias sandbox
{"alias":"sandbox","ok":true}

$ netsuite-cli account set-default sandbox
{"default":"sandbox"}

$ netsuite-cli account cert generate
{"keyPath":"netsuite-m2m-key.pem","certPath":"netsuite-m2m-cert.pem","algorithm":"EC P-256","validDays":730,"validUntil":"2028-07-17T00:00:00Z"}

$ netsuite-cli account cert list --account bootstrap
{"certificates":[{"certificate_id":"NPMnRyPg-...","algorithm":"EC","valid_until":"2028-07-17","revoked":false,...}]}

$ netsuite-cli account cert upload --cert netsuite-m2m-cert.pem --account bootstrap
{"certificateId":"NPMnRyPg-...","details":{...}}

$ netsuite-cli account cert revoke NPMnRyPg-... --account bootstrap
{"revoked":true,"certificateId":"NPMnRyPg-..."}
```

The `cert` subcommands drive M2M certificate lifecycle end to end — see
[Bootstrap M2M from the CLI](#bootstrap-m2m-from-the-cli-certificate-rotation-api).

### `record` — CRUD against `record/v1`

```bash
$ netsuite-cli record get customer 1234 --fields companyName,email
{"id":"1234","companyName":"Acme Corp","email":"ap@acme.example","links":[{"rel":"self","href":"https://1234567-sb1.suitetalk.api.netsuite.com/services/rest/record/v1/customer/1234"}]}

$ netsuite-cli record get customer 1234 --sub addressbook/24/addressbookaddress
{"city":"New York","state":"NY","zip":"10001","country":{"id":"US","refName":"United States"}}

$ netsuite-cli record list customer --q 'email CONTAIN "@acme.com"' --pretty
{
  "links": [],
  "count": 1,
  "items": [{ "id": "1234", "links": [{"rel": "self", "href": "..."}] }],
  "hasMore": false,
  "offset": 0,
  "totalResults": 1
}

$ netsuite-cli record create customer --data '{"companyName":"Acme"}'
{"id":"9001","location":"https://1234567-sb1.suitetalk.api.netsuite.com/services/rest/record/v1/customer/9001"}

$ netsuite-cli record update customer 1234 --data '{"email":"new@acme.example"}'
{"updated":true,"id":"1234"}

$ netsuite-cli record create salesOrder --data @order.json --replace item   # replace form-defaulted lines
$ netsuite-cli record update salesOrder 7 --data '{"item":{"items":[]}}' --replace item   # delete a sublist

$ netsuite-cli record upsert customer ACME-001 --data '{"companyName":"Acme"}'
{"upserted":true,"externalId":"ACME-001"}

$ netsuite-cli record delete customer 1234
{"deleted":true,"id":"1234"}
```

Special operations in the same namespace:

```bash
$ netsuite-cli record transform salesOrder 123 invoice
{"id":"9101","location":"https://1234567-sb1.suitetalk.api.netsuite.com/services/rest/record/v1/invoice/9101"}

$ netsuite-cli record transform salesOrder 123 itemFulfillment --form   # preview; creates nothing
$ netsuite-cli record create-form salesOrder --data '{"entity":{"id":107}}'
$ netsuite-cli record edit-form salesOrder 123 --data '{"memo":"rush"}'

$ netsuite-cli record select-options customer --fields entitystatus --q 'entitystatus START_WITH LEAD-'
{"entitystatus":{"_selectOptions":{"items":[{"id":13,"refName":"CUSTOMER-Closed Won"}],"count":1,"offset":0,"hasMore":false,"totalResults":1}}}

$ netsuite-cli record attach customer 660 contact 106 --role -5
{"attached":true,"type":"customer","id":"660","attachedType":"contact","attachedId":"106"}

$ netsuite-cli record detach opportunity 379 file 398
{"detached":true,"type":"opportunity","id":"379","detachedType":"file","detachedId":"398"}
```

`transform` executes the conversion (sales order → invoice, etc.) and returns the
new record like `record create`; add `--form` to preview the target record's
defaulted fields without creating anything. `create-form`/`edit-form` are the
same preview for plain creates and updates. `select-options` returns the valid
dropdown values for a field — pass `--data` with the field values the options
depend on, or an existing record id positional for that record's context. Every
id positional also accepts NetSuite's `eid:<externalId>` form.

Sublists ride along in `--data` as nested `{"items": [...]}` objects. On
`update`, keyed sublist lines merge by key and non-keyed lines append; pass
`--replace <sublist,...>` (on `create` or `update`) to swap in exactly the lines
you send — with an empty `items` array (or `null`) that deletes the sublist.
For many records, `batch update`/`batch upsert` take the same `--replace`.
Subrecords nest inside their parent line the same way (e.g.
`addressbookaddress` inside an `addressbook` item); read one directly with
`record get <type> <id> --sub <sublist>/<lineId>/<subrecord>`, or inline all of
them with `--expand-sub-resources`.

`--data` accepts inline JSON, `@path/to/file.json`, or `-` to read from stdin. `record list` and
`suiteql` support `--all` to transparently follow `hasMore` pagination and merge every page's
`items` into one response.

### `suiteql` — run a SuiteQL query

```bash
$ netsuite-cli suiteql "SELECT id, entityid FROM customer WHERE email LIKE '%@acme.com'" --pretty
{
  "links": [],
  "count": 2,
  "items": [
    { "id": "1234", "entityid": "Acme Corp" },
    { "id": "1235", "entityid": "Acme Subsidiary" }
  ],
  "hasMore": false,
  "offset": 0,
  "totalResults": 2
}
```

Column values always come back as strings (NetSuite's own SuiteQL behavior) — cast in the query
(`TO_CHAR`, `TO_NUMBER`, etc.) if you need a specific representation.

### `describe` — discover record types and schemas

```bash
$ netsuite-cli describe --list
{"recordTypes":["account","currency","customer","salesOrder","vendor","..."]}

$ netsuite-cli describe customer --pretty
{
  "type": "object",
  "properties": {
    "companyName": { "type": "string" },
    "email": { "type": "string" }
  }
}
```

`--format openapi` returns the OpenAPI 3.0 shape instead of JSON Schema. Results are cached on
disk per account (`cache_ttl_hours` config key, default 24h); pass `--refresh` to bypass the
cache for one call.

### `restlet` — call a deployed RESTlet

```bash
$ netsuite-cli restlet call --script 482 --deploy 1 --method GET --param customerId=1234
{"customerId":"1234","balance":420.5}
```

### `system` — system/v1 endpoints

```bash
$ netsuite-cli system server-time
{"serverTime":"2026-07-14T16:21:00.000Z"}

$ netsuite-cli system governance-limits
{"type":"accountLimit","accountConcurrencyLimit":25,"accountUnallocatedConcurrencyLimit":10}
```

### `raw` — arbitrary REST request

```bash
$ netsuite-cli raw GET /services/rest/record/v1/customer/1234
{"id":"1234","companyName":"Acme Corp","email":"ap@acme.example"}
```

Escape hatch for anything not covered by a dedicated subcommand — repeatable `--query key=value`
and `--header 'Name: value'`, plus `--data` for the body.

### `batch` — bulk create/update/upsert/delete

For more than a handful of records, use `batch` instead of looping `record create/update/delete`.
Each `record` call holds one of the account's concurrency slots (`system governance-limits`; a
small account may have only 5). `batch` splits the input into chunks of ≤100 records, submits each
chunk as one async job, and keeps at most `--concurrency` jobs (default 2) in flight. It polls with
backoff and collects every record's outcome before returning.

```bash
$ netsuite-cli batch create customer --data @customers.jsonl      # JSON array, {"items":[…]}, or JSON Lines
{"event":"started","runId":"ba336223e","records":250,"chunks":3,"journal":"…","watch":"netsuite-cli batch watch ba336223e"}   # stderr
{"runId":"ba336223e","op":"create","recordType":"customer","state":"completed","total":250,"succeeded":248,"failed":2,"pending":0,
 "ids":["412","413",…],"failures":[{"index":17,"ref":"eid:ACME-17","status":400,"code":"INVALID_VALUE","detail":"…"}]}
$ echo $?
5
```

| Subcommand | Method | Input |
|---|---|---|
| `batch create <type> --data …` | POST | record bodies |
| `batch update <type> --data … [--replace <sublists>]` | PATCH | each item needs `id` or `externalId` (an unknown `externalId` fails, it does not create) |
| `batch upsert <type> --data … [--replace <sublists>]` | PUT | each item needs `externalId`, which is checked before sending |
| `batch delete <type> --ids …` | DELETE | ids separated by commas, spaces, or newlines, or a JSON array; `eid:<externalId>` works |
| `batch wait <runId>` | — | resume a run, or re-read a finished run's result |
| `batch watch <runId>` | — | live human-readable progress (see below) |

`--data`/`--ids` take the value inline, from `@file`, or from `-` (stdin).

- **Result:** `ids` lists record ids in input order, so you can chain the next step without
  re-querying. `null` means the record has no id: it failed, hasn't finished or been submitted yet
  (`pending`, or `--fail-fast` stopped the run), or NetSuite returned none. `failures[].index`
  says which ones failed. `ids` is left out for delete and for runs over 500 records. `failures`
  shows up to 50 entries. `--output results.jsonl` writes every record's outcome, one line each.
- **Exit codes:** `0` means every record succeeded; `5` means some failed (summary on stdout);
  `6` means records are still pending.
- **Long runs:** `--timeout 90s` stops waiting and exits `6`, with `"next":"netsuite-cli batch
  wait <runId>"` in the summary. The jobs keep running in NetSuite, and `batch wait` picks the run
  back up. Use this when your tool calls have a time limit. `--no-wait` submits the first chunks
  and returns immediately.
- **Resumable:** every state change is written to a journal (under the platform data dir, in
  `batch/`). If the process is killed, `batch wait <runId>` continues where it stopped. Each
  chunk resends its own idempotency key, so a chunk is never submitted twice. Only one process
  drives a run at a time: a `batch wait` on a run that is still being driven exits with a usage
  error (exit 2) and points at `batch watch`.
- **Replacing sublists:** `--replace <sublist,...>` on `batch update` or `batch upsert` works
  like `record update --replace`: the listed sublists end up holding exactly the lines each record
  sends, instead of keyed lines merging and unkeyed lines appending. It applies to every record in
  the run (NetSuite takes it as `?replace=` on the collection request and applies it to each item),
  shows in `--dry-run` as `"query":{"replace":…}`, and is saved in the journal, so `batch wait`
  keeps it. Without it, re-sending lines that already exist (projectTask `assignee`, invoice
  `item`) adds duplicates.
- **Other flags:** `--parallel` asks NetSuite to process a chunk's records in parallel.
  `--fail-fast` stops submitting new chunks after the first failure. `--dry-run` validates the
  input and prints the planned requests without sending anything.
- **Watching live:** `netsuite-cli batch watch <runId>` redraws a progress view (bar, ok/failed
  counts, ETA, running jobs, recent failures) until the run finishes. It reads only the local
  status file, so it uses none of NetSuite's concurrency. It's meant for a second terminal while
  an agent drives the run. Its stdout is human text, not JSON. When a human runs `batch` itself in
  a terminal, a one-line progress bar is shown on stderr instead.
- **Detailed progress:** by default `batch` collects results once a whole chunk's job finishes,
  so the bar counts chunks. `--detailed-progress` (on `batch create/update/upsert/delete`, or on
  `batch wait` to switch an existing run over) collects each record's result as soon as its task
  finishes, and the bar counts records. The per-record result requests are the same ones the
  final collection would make (up to `--concurrency` at a time), just made while the job runs, plus
  about one extra request per running job per poll.

NetSuite behaviors the design depends on, verified live:
- Job and task status say `succeeded` even when a record failed. Only each task's result shows
  the real outcome, which is why `batch` fetches one result per record.
- A job keeps processing after a failed record. As a result, `--fail-fast` can only stop between
  chunks.
- While a job runs, a task's result can be read as soon as that task finishes; an unfinished task
  answers 404 `OPERATION_NOT_FINISHED`. Sequential tasks finish in input order.
- Query parameters on the collection request (such as `replace`) are copied to every record's
  request, for PATCH and for PUT (including a PUT that creates the record).
- Batches still fire per-record user event scripts.

### `job` — asynchronous requests (`Prefer: respond-async`)

```bash
$ netsuite-cli job submit POST /services/rest/record/v1/customer --data '{"companyName":"Acme"}'
{"jobId":"9001","location":"/services/rest/async/v1/job/9001","status":202}

$ netsuite-cli job status 9001
{"completed":true,"id":"9001","progress":100,"task":{"links":[{"rel":"self","href":"..."}]}}

$ netsuite-cli job wait 9001 --timeout 90s      # poll until completed; exit 6 if still running
{"completed":true,"id":"9001","progress":"succeeded",...}

$ netsuite-cli job result 9001
{"id":"9002","location":"https://1234567-sb1.suitetalk.api.netsuite.com/services/rest/record/v1/customer/9002"}
```

`job result` without `--task` only works when the job has exactly one task; otherwise it lists
the task IDs so you can pass `--task` explicitly. Pass `--idempotency-key <uuid>` to `job submit`
to make retries safe.

### `update` — self-update

```bash
$ netsuite-cli update --check
{"current":"0.1.0","latest":"0.2.0","updateAvailable":true}
```

### `config` — persisted CLI settings

```bash
$ netsuite-cli config get
{"default_account":"prod","cache_ttl_hours":24}

$ netsuite-cli config set cache_ttl_hours 48
{"cache_ttl_hours":48}
```

## Saved searches (SOAP)

> **NetSuite is sunsetting SOAP web services.** Release 2028.2 disables the SOAP endpoints
> entirely, and no NetSuite account can create a *new* TBA/SOAP integration once it's on release
> 2027.1 or later. If `saved-search run` is or might become part of your workflow, enable
> Token-Based Authentication on your integration record **now** — not when you actually need it.

`netsuite-cli saved-search run` executes an existing saved search over NetSuite's legacy SuiteTalk
SOAP web services (there is no REST equivalent for running a saved search) and returns its rows as
JSON. It needs its own one-time setup, separate from the M2M/auth-code flows above, because SOAP
authenticates with Token-Based Authentication (TBA), not OAuth 2.0.

### Integration-record setup

Already done if you followed the [NetSuite setup](#netsuite-setup) checklist — the record has TBA
enabled and you captured the consumer key/secret at creation (the same pair as the Client
ID/Client Secret; TBA just names them differently). On an interactive terminal,
`account add` also offers to chain straight into SOAP setup right after adding an account, so you
mint the token while that secret is still fresh; answer the prompt (or just run `account soap-auth
<alias>` later) whenever you're ready.

### The Reset Credentials trap (recovery path)

Relevant if your integration record predates the checklist above and either doesn't have TBA
enabled yet, or its consumer secret was never captured. The secret is shown **exactly once**, at
the moment TBA is enabled and the record is saved. If it wasn't captured then:

- **Do not click Reset Credentials** to get a fresh one. Reset Credentials rotates the
  integration's client ID, which breaks every M2M certificate mapping and every configured
  `client_id` that points at this record — not just the TBA/SOAP piece.
- The safe fix is a **second integration record**, used only for TBA/SOAP, so resetting or
  recreating its credentials never touches the M2M integration.

### Per-account auth

```bash
netsuite-cli account soap-auth <alias> [--port 8899] [--paste]
```

Or skip the explicit step: just run `saved-search run`. On first use, if no SOAP token is stored
for the account and the CLI is attached to an interactive terminal, it prompts for the integration
record's **consumer key** (visible) and **consumer secret** (hidden) — the Client ID/Client Secret
you captured at record creation, under their TBA names. It stores both in the OS keychain, then
opens the browser for the TBA consent flow: the same three-step authorization `soap-auth` runs
explicitly. The resulting token never expires, so this normally happens once per
account, ever. Set `NETSUITE_CLI_TBA_CONSUMER_KEY` / `NETSUITE_CLI_TBA_CONSUMER_SECRET` to supply
the consumer pair without a prompt (CI, scripted first run). Running non-interactively with no
stored token and no env vars fails with an `auth` error (exit `3`) naming
`account soap-auth <alias>`.

**Sandbox refresh caveat:** refreshing a sandbox from production invalidates every token stored for
it, SOAP TBA tokens included — re-run `account soap-auth <alias>` afterward.

### Usage

```bash
$ netsuite-cli saved-search run 57 --type transaction
{"items":[...],"count":1000,"totalRecords":4820,"totalPages":5,"pageIndex":1,"hasMore":true}

$ netsuite-cli saved-search run customsearch_example --type customrecord --all
{"items":[...],"count":4820,"totalRecords":4820,"totalPages":5,"pageIndex":5,"hasMore":false}
```

`<id>` is the saved search's numeric internal id or its `customsearch_*` script id. `--type` is
required — the record type the search is defined against (`transaction`, `customer`,
`customrecord`, etc.; see `src/soap/search_types.rs` for the full list of 95 supported types, or
just run it — an unknown type's error lists every valid one). `--limit` sets the SOAP page size,
`5`–`1000` (default `1000`, the max). `--all` transparently pages through every result via
`searchMoreWithId` and merges them into one response, same `--all` semantics as `record list` and
`suiteql`. The output shape is `{"items", "count", "totalRecords", "totalPages", "pageIndex",
"hasMore"}` — `count` is the number of rows in `items` (equal to `totalRecords` once `--all` has
fetched everything).

## Output contract

stdout carries **only** JSON — one compact value per invocation by default, or indented with the
global `--pretty` flag. Nothing else (no log lines, no progress text) is written to stdout;
interactive prompts during `account add`/`account test --reauth` go to stderr so stdout stays
parseable even mid-login. `--help`/`--version` and `batch watch` are the documented exceptions:
they print human-readable text to stdout (`--help`/`--version` exit `0`). Every other invocation
error (bad flag, missing argument, etc.) is JSON on stderr like any other failure below. `batch`
also writes one `{"event":"started",…}` line to stderr before it starts waiting, so a caller
that gets killed still has the run id.

On failure, stderr gets exactly one JSON object and the process exits non-zero:

| `kind`    | Meaning                                    | Extra fields              | Exit code |
| --------- | ------------------------------------------- | -------------------------- | :-------: |
| `api`     | NetSuite REST API returned an error response | `status`, `details` (array of `{detail, "o:errorCode"}`) | 1 |
| `usage`   | Bad CLI invocation (missing flag, invalid JSON, unresolved account, etc.) | — | 2 |
| `auth`    | Credential/token problem (missing, expired refresh, keychain failure) | — | 3 |
| `network` | Transport failure (DNS, TLS, timeout, connection refused) | — | 4 |
| `partial` | `batch` finished (or was stopped by `--fail-fast`) and some records failed; the full summary is on **stdout** | — | 5 |
| `pending` | `batch`/`job wait` hit `--timeout` (or `--no-wait`) with work still running; summary on **stdout**; resume with `batch wait <runId>` | — | 6 |

Every error object also has `message`. Success is always exit code `0`.

```bash
$ netsuite-cli record get customer 999999; echo "exit: $?"
{"kind":"api","status":404,"message":"Record not found: ...","details":[{"detail":"...","o:errorCode":"RCRD_DSNT_EXIST"}]}
exit: 1

$ netsuite-cli describe; echo "exit: $?"
{"kind":"usage","message":"describe requires either a record type or --list, e.g. `netsuite-cli describe --list` or `netsuite-cli describe customer`"}
exit: 2
```

## Updating

```bash
netsuite-cli update --check   # report whether a newer release exists; installs nothing
netsuite-cli update           # download and install the latest release in place
```

After swapping the binary, `update` also refreshes the bundled agent skill, writing the embedded
`SKILL.md` to `$CLAUDE_CONFIG_DIR` (if set) or `~/.claude`, under `skills/netsuite-cli/SKILL.md`.
The result gains a nested `"skill"` object reporting that outcome:

```bash
$ netsuite-cli update
{"updated":true,"version":"0.4.1","skill":{"installed":true,"path":"/home/you/.claude/skills/netsuite-cli/SKILL.md"}}
```

The refresh is skipped, harmlessly, in three cases — each reported as
`{"installed":false,"reason":"…"}`, none of which fail the update:

- the target (or its parent directory) is a **symlink** — `"skill tracks its source repo via
  git"`, protecting a developer checkout where the skill is symlinked into a git clone;
- **no Claude config dir** exists — a stderr tip names `skill install --dir <path>` so you can
  place it yourself;
- the content is **already current** — a quiet no-op on repeat runs.

Pass `--no-skill` to opt out of the refresh entirely. `update --check` never touches the skill —
it only reports version availability.

Run `netsuite-cli skill install [--dir <path>]` directly to place or refresh the skill on demand
— first-time setup if you're on a release binary installed before this feature existed, or to
point it at a non-default location:

```bash
$ netsuite-cli skill install
{"skill":"netsuite-cli","path":"/home/you/.claude/skills/netsuite-cli/SKILL.md","installed":true}

$ netsuite-cli skill install --dir ~/.config/claude/skills/netsuite-cli
{"skill":"netsuite-cli","path":"/home/you/.config/claude/skills/netsuite-cli/SKILL.md","installed":true}
```

**Version-skew caveat:** the first update onto a skill-aware release is performed by the older,
skill-unaware binary, so that hop refreshes only the binary — automatic from the next version, or
run `skill install` once to bootstrap.

## Using the crate as a library

The command-line pieces are cargo features, both on by default:

| Feature | Adds | Dependencies |
|---|---|---|
| `cli` | the `netsuite-cli` binary, the `cli` module, and the hidden consumer-secret prompt | `clap`, `rpassword` |
| `self-update` | the `update` command (turns on `cli`) | `self_update` |

To use only the library (auth, keychain storage, the REST and SOAP clients, and the `commands`
functions), turn them off:

```toml
[dependencies]
netsuite-cli = { git = "https://github.com/CreativePlanningBusinessServices/netsuite-cli", rev = "<commit>", default-features = false }
```

For a binary without the `update` command, build with `--no-default-features --features cli`.

## Development

```bash
cargo build
cargo test
cargo run -- --help
```

`cargo test` runs the full suite against `wiremock` — no real network calls, no real keychain.
Before committing, run the same gate CI runs:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI also runs clippy and the tests with `--no-default-features` and with
`--no-default-features --features cli`.

### Live smoke tests

`tests/live_smoke.rs` exercises a real NetSuite sandbox end to end (real OAuth, real keychain
entry, real HTTP) using an account alias you've already registered with `account add`. It's
excluded from the default `cargo test` run (`#[ignore]`d) and only compiled in CI, never
executed there:

```bash
NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored
```

## Reference documentation

- [NetSuite REST Web Services help](https://docs.oracle.com/en/cloud/saas/netsuite/ns-online-help/book_1559132836.html)
- [REST API Browser (record/v1, 2026.1)](https://system.netsuite.com/help/helpcenter/en_US/APIs/REST_API_Browser/record/v1/2026.1/index.html)
- Each endpoint's metadata is retrievable via the REST metadata catalog described in the help
  documentation (`netsuite-cli describe`).
