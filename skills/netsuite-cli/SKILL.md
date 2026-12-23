---
name: netsuite-cli
description: Use when a task needs NetSuite data or metadata from the command line — reading or writing records (including bulk create/update/upsert/delete of many records), running SuiteQL queries, running a saved search, discovering record schemas, calling RESTlets, or driving async REST jobs. Covers picking the right subcommand, bootstrapping an account, workflow recipes, and triaging errors by exit code.
---

# netsuite-cli

Single-binary CLI for the NetSuite REST API, built for agents: JSON-only stdout,
structured JSON errors on stderr, deterministic exit codes. Full command
reference: `netsuite-cli <subcommand> --help` (examples are copy-paste correct)
and the repo README.

## Pick the right command

| You have / need | Use |
|---|---|
| Record type + internal id | `record get <type> <id>` |
| One sublist line or its subrecord | `record get <type> <id> --sub <sublist>/<lineId>[/<subrecord>]` |
| Query, aggregate, filter, join | `suiteql "SELECT ..."` |
| Run an existing saved search | `saved-search run <id> --type <recordtype>` (SOAP — see the borrowed-time gotcha below) |
| Unknown record type or field names | `describe --list`, then `describe <type>` |
| Create / update / delete ONE record (or a handful) | `record create` / `record update` / `record delete` |
| **Create / update / upsert / delete MORE than ~5 records** | **`batch create\|update\|upsert\|delete`** — always; never loop `record` commands (see **Batch** below) |
| Upsert keyed on your own id | `record upsert <type> <externalId>` |
| Turn one record into another (SO→invoice, order→fulfillment) | `record transform <srcType> <srcId> <targetType>` |
| Preview defaulted fields, write nothing | `record create-form <type>` / `record edit-form <type> <id>` / `record transform ... --form` |
| Valid dropdown values for a field | `record select-options <type> --fields <f1,f2>` |
| Link/unlink a contact or file | `record attach` / `record detach` |
| Server clock / concurrency limits | `system server-time` / `system governance-limits` |
| An endpoint the CLI lacks | `raw <METHOD> /services/rest/...` |
| Long-running request | `job submit <METHOD> <path>` → `job wait <id> --timeout 90s` → `job result <id>` |
| Deployed RESTlet script | `restlet call --script <N> --deploy <N> --method <M>` (`--data` takes inline JSON, `@file.json`, or `-`) |

## Bootstrap (once per machine + account)

```bash
netsuite-cli --version || true   # not installed? README "Install" has release + cargo paths
netsuite-cli account list        # any accounts registered?
netsuite-cli account test --account <alias>   # proves auth end to end
```

No account registered yet? Two valid paths:

**Have M2M credentials already** (client id + cert id + key file):

```bash
netsuite-cli account add <alias> --account-id <ID> --flow m2m \
    --client-id <CLIENT_ID> --cert-id <CERT_ID> --key <path/to/key.pem>
```

**Have only a browser login (built-in client ID):** release builds embed a prebuilt
integration's Client ID, making `--client-id` optional on every command. Authenticate via
auth-code with the built-in client ID, then use that access token to drive NetSuite's
certificate-rotation API and self-provision M2M — no NetSuite UI steps:

```bash
netsuite-cli account login bootstrap   # one browser login (a human must complete it); the account is discovered from the callback — no --account-id needed; records the user's entity/role ids
netsuite-cli account cert generate                                     # writes netsuite-m2m-key.pem (secret) + netsuite-m2m-cert.pem
netsuite-cli account cert upload --cert netsuite-m2m-cert.pem --account bootstrap
#   → {"certificateId": "..."}  (uploads via the certificate rotation API, mapping the
#      cert to the logged-in user + role; needs the "Manage own OAuth 2.0 Client
#      Credentials certificates" permission on that role)
netsuite-cli account add <alias> --account-id <ID> --flow m2m \
    --cert-id <certificateId> --key netsuite-m2m-key.pem               # client id defaults to the built-in one
netsuite-cli account test --account <alias>
```

The `bootstrap` auth-code account is itself a fully valid way to authenticate — keep using
it directly if M2M isn't needed. If the build has no built-in client ID (`account add`
says so), fall back to the README's "NetSuite setup" for the one-time integration-record
steps a human admin must do.

The built-in integration is **OAuth 2.0-only (REST)**. It does not cover `saved-search run`
(SOAP/TBA), which needs the consumer key/secret of a separate TBA-only integration record —
never the built-in client ID. When `account add` offers to chain SOAP setup and you don't
have that pair, answer `N`; everything except `saved-search run` works without it.

- This skill ships embedded in the netsuite-cli binary — `netsuite-cli update` (or
  `netsuite-cli skill install`) refreshes it automatically.
- **M2M is the right flow for agents**: unattended, no browser, safe under
  parallel invocations. Auth-code acts as a named user but its refresh tokens
  are one-time-rotating — never run parallel commands against an auth-code
  account whose token may be expired.
- Account targeting: `--account <alias>` flag → `NETSUITE_ACCOUNT` env var →
  configured default (`account set-default`).
- `account add` never prompts when non-interactive — if no SOAP token is stored yet for the
  alias, it prints a one-line stderr tip pointing at `account soap-auth <alias>` (a re-add with a
  token already stored prints nothing); on a TTY it offers to chain SOAP setup immediately
  (answer `N` to skip). The add JSON gains `"soapTokenStored"` only when the chained setup
  actually ran.

## Recipes

- **Discover before writing:** field names are camelCase and account-specific.
  `describe <type>` returns the JSON Schema; build `--data` bodies from it.
- **All rows:** add `--all` to `record list` / `suiteql`. If the merged result
  still says `"hasMore": true`, the server misbehaved and the data is partial —
  treat it as incomplete, not done.
- **Create returns** `{"id", "location"}` — the id is parsed from the Location
  header; an error means the record may not exist, so re-check before retrying.
- **SuiteQL values arrive as strings** (`"count": "143"`); cast after parsing.
- **`record list` items are id+link stubs** — fetch full rows via `record get`,
  or just use `suiteql` for bulk field reads.
- **Sublists:** send them in `--data` as nested `{"items": [...]}`. On update,
  keyed lines merge by key and non-keyed lines append; `--replace item` (on
  `record create` or `record update`, comma-separated for several) swaps in
  exactly the lines you send. For more than ~5 records use `batch update` /
  `batch upsert` with the same `--replace` (see **Batch**). Delete a sublist with
  `--data '{"item":{"items":[]}}' --replace item` — fails if the sublist is
  mandatory.
- **Subrecords:** nest them inside their parent sublist line in `--data`
  (e.g. `addressbookaddress` inside an `addressbook` item). Read one directly
  with `record get <type> <id> --sub addressbook/24/addressbookaddress`
  (`--sub addressbook/24` for just the line), or inline everything with
  `record get ... --expand-sub-resources`.
- **Data input:** `--data '<json>'`, `--data @file.json`, or `--data -` (stdin) — the same
  three forms everywhere `--data` appears (`record`, `raw`, `job submit`, `restlet call`).
  Prefer `@file` for large payloads (inline args hit the shell's ARG_MAX ~1MB); size limits
  beyond that are per-RESTlet/per-endpoint, not CLI-side.
- **Forms preview, never write:** `create-form` / `edit-form` / `transform --form`
  return the record as NetSuite would default it, without saving — use before a
  risky create or transform.
- **select-options dependent fields:** pass current values via
  `--data '{"subsidiary":{"id":1}}'`; add a record id positional
  (`record select-options salesOrder 123 --fields item`) for an existing
  record's context.
- **External ids everywhere:** any id positional accepts `eid:<yourId>`.
- **Saved searches vs `suiteql`:** reach for `saved-search run` when you want the saved search's
  own filters/formulas/columns exactly as the search owner built them, or when the data you need
  is only exposed via a saved search (no equivalent SuiteQL table/view). Otherwise prefer
  `suiteql` — it's easier to iterate on, and it rides REST rather than the sunsetting SOAP stack
  (see the borrowed-time gotcha below).

## Batch: always use it for multi-record writes

**If a task writes more than ~5 records, use `batch`. Do not loop `record create/update/delete`,
and do not run `record` commands in parallel.** Every `record` call holds one of the account's
REST concurrency slots, and some accounts have only 5 (`system governance-limits`). A loop or a
parallel fan-out uses them all up. Then the user's integrations, scripts and colleagues get
`429`/concurrency errors. `batch` sends ≤100 records per async job and keeps at most
`--concurrency` jobs in flight (default 2), so the rest of the account keeps working.

```bash
# Input: JSON array, {"items":[...]}, or JSON Lines; inline, @file, or - (stdin)
netsuite-cli batch create <type> --data @records.jsonl --no-wait
netsuite-cli batch update <type> --data '[{"id":42,"email":"a@b.co"},{"externalId":"X-1","phone":"555"}]' --no-wait
netsuite-cli batch upsert <type> --data @rows.json --no-wait        # every item needs externalId
netsuite-cli batch update projectTask --data @tasks.jsonl --replace assignee --no-wait   # replace sublists
netsuite-cli batch delete <type> --ids 101,102,eid:X-7 --no-wait    # or --ids @ids.txt / --ids -
netsuite-cli batch create <type> --data @records.jsonl --dry-run    # validate + plan, sends nothing
netsuite-cli batch wait <runId> --timeout 90s                       # drive the run to completion
```

**Start with `--no-wait`, show the watch command, then wait.** `--no-wait` submits the first
chunks and returns at once (exit **6**, `"state":"pending"`). Never send stderr to a file you
don't read. The first stderr line is the started event, and its `watch` field is the command
(`netsuite-cli batch watch <runId>`). Give it to the user, ready to paste into another terminal,
before you wait on the run. It shows a live progress bar, counts, ETA and recent failures, and it
reads only local state, so it costs no API concurrency. By default the bar moves one 100-record
chunk at a time; add `--detailed-progress` only if the user asks for per-record progress (it
fetches results while jobs run, using API concurrency during the run).

Then run `netsuite-cli batch wait <runId> --timeout 90s`, with `--timeout` shorter than your
tool-call limit (for example `90s` under a 2-minute Bash timeout). While the exit code is 6, run
the summary's `next` command again **with `--timeout 90s` added** (`next` has no timeout, so
without it the call waits for the whole run). The jobs keep running in NetSuite between calls. If the
process is killed, `batch wait` resumes from the journal without resubmitting anything. If
`batch wait` exits 2 with "already being driven by another process", the original is still
running: watch it instead of retrying.

Reading the result (stdout, also on exit 5/6):
- `state`: `completed` | `pending` (resume with `next`) | `stopped` (`--fail-fast` hit a failure).
- `succeeded`/`failed`/`pending`/`total`.
- `ids`: the new or updated record id for each item, in input order. Use them for the next step
  instead of re-querying. `null` = no id: failed, still pending, or never submitted (`stopped`).
  Don't read `null` as failed: `failures[].index` lists the failures. Omitted for delete and runs
  over 500 records; for those, add `--output results.jsonl` (one JSON line per record).
- `failures[]`: `{index, ref, status, code, detail}`, where `index` is the item's position in your
  input. Fix those items, then re-run `batch` with only them. Don't resubmit the whole input:
  creates would be duplicated.
- Exit `0` = all succeeded, `5` = some failed, `6` = still pending.

Behavior to keep in mind:
- `update` = PATCH: each item needs `id` or `externalId`, and an unknown `externalId` **fails**
  (`NONEXISTENT_EXTERNAL_ID`) rather than creating a record. Use `upsert` (PUT, `externalId`
  required) to create-or-update.
- **Replacing sublists in bulk: `batch update|upsert ... --replace <sublist,...>`**, the batch
  form of `record update --replace`. Never fall back to a `record update --replace` loop.
  Without `--replace`, keyed lines merge and unkeyed lines append, so re-sending a record's lines
  (projectTask `assignee`, invoice `item`/`taxDetails`) duplicates them. With it, the listed
  sublists hold exactly the lines each item sends (`{"items":[]}` empties one). It applies to
  every record in the run, so split the input into separate runs if only some records should
  replace. `--dry-run` shows it as `"query":{"replace":...}`, and `batch wait` keeps it.
- Unknown field names are silently ignored by NetSuite (`propertyNameValidation: WARNING`). A
  typo'd field "succeeds" without changing anything, so check field names with `describe <type>`
  first.
- `--fail-fast` stops between chunks only. NetSuite finishes every record in an already-submitted
  chunk even after one fails.
- `--parallel` lets NetSuite process each chunk's records in parallel, which is faster for
  independent records. Leave it off when order matters.
- Keep the default `--concurrency 2` unless the user asks for more. Never set it at or above
  `accountUnallocatedConcurrencyLimit`.
- Batches still fire each record's user event scripts. Batching saves HTTP round-trips and
  concurrency, not server-side script runs.

## Errors: exit code → action

| Exit | Kind | Action |
|---|---|---|
| 1 | API | Parse stderr JSON: `details[].["o:errorCode"]` (`NONEXISTENT_ID`, `INVALID_CONTENT`, …) says what to fix |
| 2 | usage | Re-run with `--help`; the examples are exact |
| 3 | auth | M2M: credentials wrong/revoked/expired → rotate via `account cert generate` + `account cert upload` (over an auth-code login), then re-run `account add --flow m2m` with the new certificateId. Auth-code: refresh token expired → re-run `account add <alias> --flow auth-code ...`. `saved-search run`: message mentions "SOAP token" → run `account soap-auth <alias>` (interactive; needs the integration record's TBA consumer key/secret — see README "Saved searches (SOAP)") |
| 4 | network | Retries with backoff (429/5xx) already happened — the failure is real. Exception: `saved-search run`'s SOAP client has no retry loop, so a transient network/5xx there is unretried — safe to retry the command yourself |
| 5 | partial | `batch` finished but some records failed: stdout has the summary; fix the items in `failures[]` and re-run only those |
| 6 | pending | `batch`/`job wait` hit `--timeout` (or `--no-wait`): run the summary's `next` command with `--timeout 90s` added (`batch wait <runId> --timeout 90s`) until it isn't 6 |

## Gotchas

- stdout is ALWAYS machine JSON; `--pretty` is for humans. Only `--help` /
  `--version` and `batch watch` (a human's live view; don't run it yourself) print human text.
- Linux (containers, cloud sessions): credentials are only kept when `NETSUITE_CLI_SECRET_STORE=file`
  is set; without it, `auth` errors name the variable. It stores them unencrypted, so ask the user
  before setting it yourself. For unattended use, pipe an M2M key: `account add ... --flow m2m --key -`.
- Windows: use EC P-256 keys — RSA PEMs exceed the Windows credential store
  size limit and `account add` will reject them.
- `raw GET /services/rest/record/v1/metadata-catalog --query select=<type>`
  returns a single object; omit `select` to get the `{"items": [...]}` list.
- HTTP methods parse case-insensitively (`GET` and `get` both work).
- **Browser logins redirect to `http://localhost:8899/callback`** (plain HTTP loopback). If
  NetSuite's authorize page rejects the redirect URI instead of showing the login/consent screen,
  the integration record is missing that exact URI — records set up for an older CLI version have
  only the `https://` spelling and need the `http://` one added.
- **SuiteQL on custom records uses `id`, not `internalid`** — `SELECT
  internalid FROM customrecord_...` errors with `Unknown identifier
  'internalid'` (standard records accept both). Use `id` and it silently
  returns nothing on some shapes, so prefer `id` everywhere for custom records.
- **`saved-search run` is on borrowed time:** it calls NetSuite's legacy SuiteTalk SOAP web
  services, which NetSuite is sunsetting — no new TBA/SOAP integrations after release 2027.1, and
  the SOAP endpoints are removed entirely in release 2028.2. Where a SuiteQL equivalent exists,
  prefer `suiteql`; otherwise plan an account-side replacement (e.g. a RESTlet wrapping
  `N/search`) before 2028.2.
