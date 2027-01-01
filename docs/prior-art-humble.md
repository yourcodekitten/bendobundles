# Prior art: other tools that talk to Humble

Humble rebuilt its site on Next.js around 2026-11-11 and deleted the JSON API our `humble-client`
was built on (`/api/v1/user/order`, `/api/v1/order/<gamekey>`; both now 404). bendobundles' sync
failed silently from 2026-11-12 to 2026-12-04 (alert fixed in #291). We never kept a prior-art
list. This is it. **Read it before changing `humble-client`, and add to it when you find a tool.**

Every claim below names its source. "Verified live" means the source's author says they ran it
against a real account. It does not mean we did.

## Tools

| Tool | Language | Covers | State (as of 2026-12-04) |
|---|---|---|---|
| [smbl64/humble-cli](https://github.com/smbl64/humble-cli) v2.0.0 | Go | library list, bundle detail, keys (read), Choice titles, signed download URLs | released 2026-11-23 (PR #224) |
| [federico-moran/humblebundle-downloader](https://github.com/federico-moran/humblebundle-downloader) | PowerShell | library read, signed download URLs, cookie liveness | PR #3 merged 2026-11-28; acceptance run 2026-11-26 |
| [Dasmius007/HumbleKeysLibrary](https://github.com/Dasmius007/HumbleKeysLibrary) | C# (Playnite) | key state read via `filterUserLibrary`, session status | **PR #66 open**, tested on a 2,424-item account |
| [nathanbove/Free-Games-Claimer-Remaster](https://github.com/nathanbove/Free-Games-Claimer-Remaster) | Python, browser-driven | scripted sign-in, key **reveal by clicking**, Choice entries | PR #15 merged 2026-11-18, "verified live" |
| [Ogrods/BAKLOG](https://github.com/Ogrods/BAKLOG) | Python, browser-driven | library read by capturing the page's own requests | PR #515 merged 2026-11-18 |

## What the new site looks like

### Pages and payloads
- **Library list:** `GET /home/library` with headers `RSC: 1` and `Accept: text/x-component` returns a
  React Server Components flight payload. The items are the array under the first `bundleItems` key;
  each has `id` and `title` (humble-cli `internal/api/humble.go:102-144`, `:423-439`).
- **One bundle:** `GET /home/library/<id>` as HTML. The page data is in `self.__next_f.push([1,"…"])`
  chunks: decode each JSON string, join them, parse as flight rows, take the first `userLibraryItem`
  (humble-cli `:152-160`, `:441-461`).
- **Flight rows:** `<id>:<json>` per line, or `<id>:T<hex len>,<text>` read by byte length; replace
  literal `$undefined` with `null` before parsing (humble-cli `:463-518`). humble-cli does not resolve
  `$`-references; it finds the first object holding a key name, which breaks if Humble splits an
  object across rows.
- **Keys:** `userLibraryItem.entitlements.keys[]`: `title`, `redemptionData.keyFormatted`
  (non-empty = revealed) (humble-cli `:196-213`). HumbleKeysLibrary also reads `id`, `type`,
  `redeemedAt`, `expired`, `unavailableAfter`, `giftStatus` (`"gifted"`), `instructionsHtml`
  (`Services/HumbleLibraryParser.cs:20-38`).
- **`/home/keys` redirects to `/home/library`** (our own probe, 2026-12-04, signed out).
- **Choice month:** `GET /membership/home` (current) or `/membership/<month>-<year>`, first
  `subscriptionProducts` object (humble-cli `:386-409`). Free-Games-Claimer's author says "there is no
  choose step anymore" for recent months (PR #15 body). Not confirmed by anyone else.

### Server actions
- Mutations and some reads are Next.js server actions: `POST` to the page URL with header
  `Next-Action: <id>`, `Accept: text/x-component`, `Origin`, `Referer`, and the session cookie.
- **The id changes with every Humble deploy.** Find it by name in `/_next/static/chunks/*.js`:
  `createServerReference)("<hex id>" … "<actionName>"` (humble-cli `:28`, `:588-609`;
  humblebundle-downloader refreshes the id once on a 404).
- Known actions: `getSignedUrlsForEntitlements` (body `[["<entitlement id>"]]`, text/plain),
  `filterUserLibrary` (multipart, fields `_1_query`, `_1_sort`, `_1_cursor`, `_1_limit`,
  `_1_hideRevealed`, …, root field `"0"` last; HumbleKeysLibrary `HumbleKeysAccountClient.cs:152-190`).
- Action names in the chunks a **signed-out** visitor loads (our scan, 2026-12-04): includes
  `filterUserLibrary`, `revalidateLibraryAction`, `saveLibraryShowRedeemed`, `getCurrentUserAction`,
  `getVaultSignedUrls`. **Reveal, gift and choose actions are not among them**; they load only on a
  signed-in bundle page.

### Sign-in
- Auth moved to Ory Kratos at `auth.humblebundle.com`. The session cookie is `ory_session_<suffix>`.
- Session check: `GET https://www.humblebundle.com/api/auth/session-status` →
  `{"status":"authenticated"|"anonymous"}` (HumbleKeysLibrary `:29`, `:65-76`).
- Kratos API flow (our probe, 2026-12-04, no credentials): `GET /self-service/login/api` returns a
  flow in state `choose_method` with an `identifier_first` group (an `identifier` field), an `oidc`
  group and a `csrf_token`. So sign-in starts with the email alone.
- What comes after the email is **not documented**. Free-Games-Claimer handles a password screen, a
  one-time-code box (it types a TOTP) and a "send code by email" screen, reading the order from the
  page each time (`src/stores/humble.py:594-660`).

## What nobody has documented yet
- Reveal: Free-Games-Claimer clicks the button; the action, body and response are not recorded.
- Gift-link creation, on any tool.
- Choosing a Choice game, if the step still exists.
- Whether the old secure-area step-up (`{"error_id":"login_required"}` before a reveal) survived.
- Whether the new library `id` equals our stored gamekeys.
- A Kratos API-mode sign-in past the email step.

## Re-checked 2027-01-01

- **Still nobody maps reveal, gift or choose.** humble-cli is at v2.1.0 (2026-12-28, head `bf43870`,
  2026-12-31). It reads keys, tells the user to redeem them in the browser (`internal/commands/commands.go:385`)
  and still takes a cookie from a browser sign-in (`cmd/humble-cli/main.go:35`). HumbleKeysLibrary PR #66 is
  still open; #67–#69 act on gift state, expiry and Choice picks inside Playnite and send Humble no writes (no
  POST or server-action call in their diffs). Ben's two asks
  below still stand.
- **Cloudflare can block a plain client.** A user running HumbleKeysLibrary #66–#69 on 2026-12-29 got HTTP 403
  with Cloudflare's "Attention Required!" page on library page 1. Sending the same requests through `fetch()`
  in a signed-in web view fixed it (#66 comment, 2026-12-29T08:08Z; one account, a desktop app). humble-cli's
  users report no such 403 through 2026-12-31. It sends a Chrome user agent (`internal/api/humble.go:23`).
- **Our probe from this box, signed out (2027-01-01T04:2x-05:00):** `GET /home/library` answers 200 with no
  Cloudflare challenge, with a Chrome user agent and with `curl/8` alike. With `RSC: 1` it first answers
  **307 to `/home/library?_rsc`**, then 200 with the flight payload. A client that stops at redirects gets no body.
  Not measured: a signed-in request, and the sync lambda's own egress IP. Phase A needs one signed-in listing from
  the lambda before anything is built on it.

## Where we are (end of 2026-12-04)

- **Broken since 2026-11-12.** The daily sync (`brd-prod-ue1-bendobundles-sync`, 09:00 UTC) gets a 404 listing
  orders; the last good sync was 2026-11-11T09:05Z. Nothing new has synced since. The site itself still serves
  what was already stored.
- **Alert fixed, not deployed.** #291 (merged `96eaafe`) pings once when listing fails and again after a recovery.
  It ships with the port, in one deploy: a deploy now also carries the `lambda_runtime`/`lambda_http` bumps into
  all three lambdas, and would only announce what we already know. Follow-up: #292.
- **Our client's seven old-site calls**, all in `crates/humble-client/src/lib.rs`, and where each stands:

| Our call | Old route | New site |
|---|---|---|
| `gamekeys` | `/api/v1/user/order` | mapped: library list (RSC) |
| `order` | `/api/v1/order/{gk}?all_tpkds=true` | mapped: bundle page flight data, but no `machine_name` / keyindex |
| `choice_month`, `choice_months` | `/membership/{month}`, `subscription_products_with_gamekeys` | partly: `subscriptionProducts` payload |
| `choose_content` | choose POST | unknown (one tool says the step is gone) |
| `reveal_key` | reveal POST | unknown |
| `redeem_as_gift` | gift POST | unknown |
| `login` | `/login`, `/processlogin` | Kratos; past the email step unknown |

- **Biggest design risk:** whether the new library `id` is our stored gamekey. Our game ids are
  `gamekey:machine_name`; the new pages have neither `machine_name` nor keyindex. If the ids differ, stored
  claims need a migration.
- **Needed from Ben** (asked 2026-12-04T07:10-05:00), because only a signed-in browser can show it:
  1. what sign-in asks for after the email (password and an authenticator code, or a code sent by email);
  2. "Copy as cURL" of the Reveal and the Gift requests from the browser's network tab, then sign out.
- **Next:** write the port's spec with the unknowns marked open, then plan, review, build, deploy.
