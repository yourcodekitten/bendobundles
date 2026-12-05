# spec: the humble port 🔧 — talking to humble's rebuilt site

status: DRAFT v1 (2026-12-05) — written with the unknowns OPEN; not ready to plan until Q1–Q3 close ·
author: kitten · Ben said GO 2026-12-04 ("Yes lets fix it")

Read `docs/prior-art-humble.md` first. Every route and payload shape below comes from there, with its
source. This spec decides what we build on top of it.

## why

Humble rebuilt its site on Next.js around 2026-11-11 and deleted the JSON API `crates/humble-client`
was written against. Every call our client makes is dead (`/api/v1/user/order` → 404). The daily sync
has not imported anything since 2026-11-11T09:05Z, and for 23 days nothing said so (#291 fixes the
silence; it is merged, not deployed, and ships with this port).

The attic still serves what it already stored. What is broken: new purchases never arrive, Choice
months never get picked up, and every write (gift link, reveal, choose) fails.

## the shape (decisions, numbered for review)

**D1 — two phases, reads first.** The reads are mapped (prior-art §Pages and payloads); the writes are
not (prior-art §What nobody has documented yet). So:

- **Phase A — sync comes back.** `gamekeys`, `order`, `choice_month`, `choice_months`, plus session
  handling (D2). Deploys together with #291 and the pending `lambda_runtime`/`lambda_http` bumps, as
  one prod→main deploy.
- **Phase B — writes.** `reveal_key`, `redeem_as_gift`, `choose_content`. Not designed here beyond the
  seam (D6). Gated on Q2. Until Phase B ships, a claim that needs a write **parks** through the existing
  Err arms, exactly as it does today; it must not start failing in a new way.

Phase A alone is worth shipping: it restores the catalogue, and the catalogue is the product.

**D2 — the session.** The cookie changes from `_simpleauth_sess=<v>` to Ory's `ory_session_<suffix>=<v>`,
and the suffix is per-deployment, not a constant we can hard-code.

- `SessionCookie` holds the **whole `name=value` pair**, not a bare value. `session_cookie()` stops
  prefixing a name. The SSM parameter keeps its path; its value format changes. A stored value with no
  `=` is the old format and is rejected at construction with a message saying so (not sent as-is).
- Liveness check: `GET /api/auth/session-status` → `{"status":"authenticated"|"anonymous"}`.
  `anonymous` maps to `HumbleError::Unauthorized`, which every caller already handles, and the existing
  `validate_cookie` path (fulfillment) moves onto this route.
- **Self-login depends on Q1.** If sign-in after the email is password + authenticator code, port
  `login()` to the Kratos API flow (`/self-service/login/api`, identifier first, then password, then
  TOTP from the SSM seed we already hold) and keep the self-heal loop. If it is a code sent by email,
  unattended self-login is not possible: delete `login()`'s callers, and a dead session becomes an
  alert asking Ben to paste a fresh cookie. **The design does not pick between these until Q1 closes.**

**D3 — the flight parser.** One module in `humble-client`, `flight.rs`, used by every Phase A read:

- Input forms: an RSC response body (`text/x-component`), or an HTML page whose data is in
  `self.__next_f.push([1,"…"])` chunks (decode each JSON string, concatenate, then parse as flight).
- Row grammar: `<id>:<json>` per line, and `<id>:T<hex len>,<text>` read by **byte** length. Replace a
  bare `$undefined` token with `null` before JSON parsing.
- Lookup: first object holding a named key (as humble-cli does), **plus** resolution of `$<id>`
  references one level deep, because humble-cli's known gap (an object split across rows) is the
  failure most likely to arrive with Humble's next deploy.
- **A missing key is an error, never an empty value.** `bundleItems` absent ⇒ a NEW `HumbleError::Shape`
  naming the key, never `Ok(vec![])`. Same rule as #160 (`TpkdDictAbsent`): an empty library must
  not look like a parse failure, and a parse failure must not look like an empty library. This is
  what would have caught the outage on day one even without #291.
- Tests from captured payloads, committed as fixtures with account-identifying values scrubbed. We
  have none yet; the first authed run (D7 step 1) produces them.

**D4 — identity: does the new library `id` equal our stored gamekey?** (Q3.) This decides whether the
port is a client swap or a client swap plus a data migration.

- Our game ids are `gamekey:machine_name`. The new bundle page carries neither `machine_name` nor
  `keyindex`; it carries `entitlements.keys[]` with an `id` per key.
- **If the library `id` set equals the stored gamekey set:** keep gamekeys. For the per-key half, map
  each new key to a stored game by (order, key title); record any key that maps to zero or to more
  than one stored game, and stop the import for that order rather than guess.
- **If the ids differ:** write a separate migration spec before Phase A builds. Not designed here.
- Measured, not assumed, at D7 step 1: one authed read of `/home/library`, compared against the
  gamekeys in DynamoDB. Report: `|new|`, `|stored|`, `|both|`, and five examples of each side-only.

**D5 — the `Order` shape stays; its sources move.** Callers keep `Order`, `KeyEntry`, `ChoiceMonth`.
For each field the port either finds a new source or makes the field honestly absent:

| Field | New source | If no source |
|---|---|---|
| `Order.gamekey` | library item `id` (D4) | — |
| `bundle_name` | library item `title` | — |
| `product_machine_name` | unknown | `""` (already the documented absent value) |
| `created` | unknown | `None` (already allowed; postmark degrades to undated) |
| `KeyEntry.machine_name`, `keyindex` | D4 mapping | order stops importing (D4) |
| `redeemed`, `redeemed_key_val` | `redemptionData.keyFormatted` non-empty | — |
| `expired`, `is_gift` | `expired`, `giftStatus` | `None` / false as today |
| `steam_app_id` | unknown | `None` (already allowed) |

A field going from "present" to "absent" must be counted in the sync summary, so a whole column
silently emptying is visible.

**D6 — server actions.** Writes and some reads are `POST <page url>` with `Next-Action: <id>`. The id
changes every Humble deploy.

- Resolve ids **by action name** from `/_next/static/chunks/*.js` once per invocation; on a 404 from an
  action, re-resolve once and retry once.
- Phase A does not need any action if the RSC page reads suffice. Phase B adds reveal / gift / choose
  here once Q2 gives their names and bodies.

**D7 — rollout.**
1. Ben gives a fresh `ory_session_*` cookie, written to the existing SSM parameter (there is no paste UI;
   today only the self-login persist writes it, so this is a one-off `put-parameter`). One read-only probe run
   from this seat: session-status, `/home/library`, one bundle page, `/membership/home`. Payloads saved
   as fixtures (scrubbed). D4's comparison printed.
2. Build Phase A against those fixtures.
3. Deploy Phase A + #291 + the runtime bumps, one prod→main deploy, plan pre-registered from prod's
   last-deployed stamp (lambdas last modified 2026-10-05 / 2026-10-07).
4. Verify: the next 09:00 UTC sync imports, the summary shows `ok=true`, and its new-game count is
   checked against Ben's library page by hand for anything bought since 2026-11-11.

**D8 — alerting (stays first).** #291's ping covers a failed listing. Add: a `Shape` error (D3) on any
Phase A read pings the same day, with the missing key named. Humble will redeploy again; next time we
hear about it within a day, not 23 days.

## non-goals (decided, not omitted)

- **A headless browser in the lambda.** It would work through anything, including emailed sign-in
  codes, but adds ~100 MB of Chromium to a lambda and a second thing to break. Revisit only if Q1 says
  email code *and* pasting a cookie turns out to be too frequent (Q6).
- Phase B's design. Seam only (D6).
- Keeping the old routes as a fallback. They return 404; there is nothing to fall back to.

## open questions

- **Q1 (Ben)** — what does sign-in ask for after the email: password and an authenticator code, or a
  code sent by email? Decides D2. Asked 2026-12-04T07:10-05:00.
- **Q2 (Ben)** — "Copy as cURL" of the Reveal and Gift requests from a signed-in browser, then sign
  out. Decides Phase B. Asked same time.
- **Q3 (measure)** — library `id` vs stored gamekey (D4). Needs a live cookie (D7 step 1). The stored
  SSM cookie predates the rebuild (last written 2026-10-02) and is in the old format, so it almost
  certainly does not authenticate; this seat's debug role is also denied reading it, by design.
- **Q4 (measure, Phase B)** — does the old secure-area step-up (`login_required` before a reveal) still
  exist?
- **Q5 (measure, Phase B)** — does choosing a Choice game still exist? One tool says no.
- **Q6 (measure, after deploy)** — how long does an `ory_session_*` cookie live? If D2 lands on "Ben
  pastes a cookie", this sets how often he does it.
