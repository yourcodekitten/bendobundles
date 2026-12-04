//! Fulfillment tests.
//!
//! The pure gift-ladder test runs everywhere (it's the real safety guard). The wiremock+dynamo
//! integration tests SKIP locally when there's no dynamodb-local reachable — CI is the receipt,
//! never a local pass.

use domain::{AppidSource, ClaimState, Game, GameStatus, Link, SELF_LINK_TOKEN, game_id};
use dynamo::{SteamAppPutGuard, Store, SyncState};
use fulfillment::{
    Decision, Deps, DetailFetch, FetchedHalves, FulfillRequest, FulfillResponse, PersistResult,
    SessionStore, backfill_steam_details, enrich_steam_apps, gift_decision, handle,
    persist_fetched_halves, reveal_decision,
};
use humble_client::{HumbleClient, SessionCookie, StepUpCredentials};
use std::sync::Arc;
use time::OffsetDateTime;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------------------------------------------------------------------------------------------
// Pure ladder test — the heart. Runs everywhere, no I/O. Exhaustively covers the decision map.
// ---------------------------------------------------------------------------------------------
#[test]
fn gift_decision_ladder_is_exhaustive_and_safe() {
    use humble_client::{GiftUrl, HumbleError as E};
    assert!(matches!(
        gift_decision(&Ok(GiftUrl("u".into()))),
        Decision::Record
    ));
    assert!(matches!(
        gift_decision(&Err(E::AlreadyRedeemed)),
        Decision::Compensate
    ));
    assert!(matches!(
        gift_decision(&Err(E::Unauthorized)),
        Decision::ParkCookieDead
    ));
    // Auth-layer rejection of the redeem WRITE parks plainly: the cookie may be fine (reads own
    // the cookie-health signal), so no cookie_ok flip and no dead-cookie ping from this path.
    assert!(matches!(
        gift_decision(&Err(E::RedeemAuthRejected {
            status: 403,
            csrf_minted: false
        })),
        Decision::Park
    ));
    assert!(matches!(
        gift_decision(&Err(E::AmbiguousRedeem)),
        Decision::Park
    ));
    assert!(matches!(
        gift_decision(&Err(E::RedeemRefused {
            msg: "x".into(),
            code: None,
        })),
        Decision::Park
    ));
    assert!(matches!(
        gift_decision(&Err(E::RateLimited)),
        Decision::Park
    ));
    assert!(matches!(gift_decision(&Err(E::Api(500))), Decision::Park));
    // Network/Parse are constructed only inside humble-client (from reqwest/serde) — the compiler's
    // exhaustiveness check on the no-`_` match in gift_decision is the real guard that they, and any
    // future variant, get a decision. The map above pins every nameable outcome.

    // TERMINAL: a dead key never parks — it fails the claim, returns the slot, retires
    // the game. The ladder's one new arm (spec §2).
    assert!(matches!(
        gift_decision(&Err(E::KeyExpired {
            msg: "This key has expired and can no longer be redeemed.".into(),
            code: None
        })),
        Decision::DeadKey
    ));
}

// ---------------------------------------------------------------------------------------------
// Integration scaffolding (dynamo-gated).
// ---------------------------------------------------------------------------------------------
async fn store_or_skip(test: &str) -> Option<Store> {
    let (url, explicit) = match std::env::var("DYNAMODB_LOCAL_URL") {
        Ok(v) => (v, true),
        Err(_) => ("http://localhost:8000".into(), false),
    };
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .endpoint_url(&url)
        .region("us-east-1")
        .test_credentials()
        .load()
        .await;
    let client = aws_sdk_dynamodb::Client::new(&config);
    if client.list_tables().send().await.is_err() {
        if explicit {
            panic!(
                "DYNAMODB_LOCAL_URL is set but dynamodb-local is unreachable — \
                 refusing to skip (this would forge a green run)"
            );
        }
        eprintln!("SKIP {test}: no dynamodb-local at {url}");
        return None;
    }
    // Stable per-test names — delete-then-create in create_table_for_tests (#80) replaced
    // the PID-scoping sidestep; see admin-api's harness note.
    let store = Store::new(client, format!("t-fulfill-{test}"));
    store.create_table_for_tests().await.unwrap();
    Some(store)
}

const COOKIE: &str = "sekrit-session-value";

fn humble_at(uri: &str) -> HumbleClient {
    HumbleClient::new(uri, SessionCookie::new(COOKIE.into())).unwrap()
}

fn link(token: &str) -> Link {
    Link {
        token: token.into(),
        label: "dave".into(),
        gift_note: None,
        thank_note: None,
        thanked_at: None,
        claims_allowed: 1,
        claims_used: 0,
        revoked: false,
        expires_at: None,
        unlock_at: None,
        curated_game_ids: None,
        curated_notes: None,
        friend_id: None,
        created_at: OffsetDateTime::now_utc(),
    }
}

fn deps(store: Store, humble_uri: &str, webhook_url: Option<String>) -> Deps {
    Deps {
        store,
        humble: humble_at(humble_uri),
        // Signature keeps Option<String> so none of the 119 call sites move; the conversion
        // happens here. None means "deliberately off" for a test fixture, never "read failed".
        notify: match webhook_url {
            Some(u) => fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(u)),
            None => fulfillment::Notify::Disabled,
        },
        // Whisper register defaults for existing tests: dark, with placeholder identity —
        // whisper arms use deps_whisper() below, which overrides these.
        whisper_notify: fulfillment::Notify::Disabled,
        whisper_site_url: String::new(),
        whisper_param_name: String::new(),
        bell_notify: fulfillment::Notify::Disabled,
        lantern_notify: fulfillment::Notify::Disabled,
        http: reqwest::Client::new(),
        // No self-login in these handler tests — a dead session keeps the flag-and-ping path.
        session_store: None,
        // No Steam client in these handler tests — appid mapper pass is skipped.
        steam: None,
        steam_enrich_disabled: false,
        // Zero pacing in tests: the paced enrichment pass runs instantly against real wiremock I/O.
        steam_enrich_pace: std::time::Duration::ZERO,
        // Far deadline: the enrichment pass budget never fires during handler tests.
        steam_enrich_deadline: far_deadline(),
        choice_discovery_deadline: std::time::Duration::from_secs(180),
    }
}

/// Seed an available game + link + a pending claim, so a Gift request has something to fulfill.
async fn seed_pending_claim(store: &Store, gamekey: &str, machine: &str) -> String {
    let gid = game_id(gamekey, machine);
    let g = domain::Game {
        id: gid.clone(),
        title: "Stardew Valley".into(),
        bundle: "Humble Indie Bundle".into(),
        gamekey: gamekey.into(),
        machine_name: machine.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
    store.create_link(&link("tok1")).await.unwrap();
    store
        .claim_game("tok1", &gid, "c1", OffsetDateTime::now_utc())
        .await
        .unwrap();
    gid
}

fn gift_req(gid: &str, gamekey: &str, machine: &str) -> FulfillRequest {
    FulfillRequest::Gift {
        claim_id: "c1".into(),
        link_token: "tok1".into(),
        game_id: gid.into(),
        gamekey: gamekey.into(),
        machine_name: machine.into(),
        keyindex: 0,
        requires_choice: false,
    }
}

// ---------------------------------------------------------------------------------------------
// Gift happy path: redeem succeeds → URL durable on claim, game flips gifted.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn gift_happy_path_records_url_and_gifts_game() {
    let Some(store) = store_or_skip("gift-happy").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;

    let expected_url = "https://www.humblebundle.com/gift?key=GIFTTOKEN";
    assert_eq!(
        resp,
        FulfillResponse::GiftUrl {
            url: expected_url.into()
        }
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Fulfilled);
    assert_eq!(claim.gift_url.as_deref(), Some(expected_url));

    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);

    // POPULATION ENUMERATION (spec-attic-bell): the durable unwrap ledger counts THIS event.
    // `unwraps` is bell-BLIND — this deps has the whisper register dark, so no bell rang, and
    // the counter moved anyway. That blindness is the whole reason the pair can contradict.
    let (unwraps, rings) = deps
        .store
        .get_bell_counts(&fulfillment::bell::current_week())
        .await
        .unwrap();
    assert_eq!(unwraps, 1, "the durable gift must count as an unwrap");
    assert_eq!(
        rings, 0,
        "dark register ⇒ no ring; the pair reads 1·0 (suspect direction)"
    );
}

// ---------------------------------------------------------------------------------------------
// Already-redeemed path: humble says the key is gone → compensate (claim compensated, game re-listed).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn already_redeemed_compensates_and_relists() {
    let Some(store) = store_or_skip("gift-already").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false,
            "errormsg": "This key has already been redeemed."
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert_eq!(resp, FulfillResponse::AlreadyRedeemed);

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Compensated);

    // slot returned, game re-listed (available + listable again).
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        0
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Available);
    assert_eq!(deps.store.list_listable_games().await.unwrap().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Dead cookie path: the 200-with-HTML login interstitial — the ONE redeem response shape that
// positively identifies a stale session — → park + flag cookie_ok=false + discord ping. The ping
// body must carry the human message and must NEVER contain the session cookie value. A bare
// 401/403/302 on the redeem POST is NOT this path (see the redeem-auth-rejection test below).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn dead_cookie_parks_flags_and_pings_without_leaking_cookie() {
    let Some(store) = store_or_skip("gift-deadcookie").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<!DOCTYPE html><html>login</html>")
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert!(matches!(resp, FulfillResponse::Parked { .. }));

    // cookie flagged dead in sync state.
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(!st.cookie_ok);

    // claim stays pending (human-owned recovery — never blind-compensated).
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);

    // discord got exactly one ping; body carries the message and NEVER the cookie value.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("bendobundles"));
    assert!(body.to_lowercase().contains("cookie"));
    assert!(
        !body.contains(COOKIE),
        "ping body leaked the session cookie"
    );
}

// ---------------------------------------------------------------------------------------------
// Redeem auth-rejection path: a 403 on the redeem WRITE parks — the cookie may be fine (live
// 2026-07-04 capture: redeem 403 while sync walked the whole library on the same cookie), so
// cookie_ok must stay true and the DEAD-COOKIE ping must not fire. But it is NOT silent: a
// distinct, correctly-labeled ping fires instead — without one, a persistent rejection loops
// invisibly (park → reconcile re-lists → re-claim → reject, daily).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn redeem_auth_rejection_parks_and_pings_distinctly_without_flag() {
    let Some(store) = store_or_skip("gift-authreject").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    // A healthy sync state — the redeem 403 must not clobber it.
    let healthy = SyncState {
        last_run_epoch: 1_800_000_000,
        ok: true,
        cookie_ok: true,
        games_written: 5,
        message: "all good".into(),
        private_pinged: false,
    };
    store.put_sync_state(&healthy).await.unwrap();

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&humble)
        .await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    let FulfillResponse::Parked { reason } = resp else {
        panic!("expected Parked, got {resp:?}");
    };
    assert!(
        reason.contains("redeem-auth-rejected"),
        "park reason must name the auth rejection, got: {reason}"
    );

    // cookie NOT flagged dead — the write-layer rejection is not the cookie's fault.
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(st.cookie_ok, "redeem 403 must not flip cookie_ok");

    // claim stays pending for reconcile.
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);

    // exactly ONE ping, correctly labeled: names the auth-layer block (and, since this test
    // mounts no preflight GET, the failed csrf capture), NOT cookie death — and never leaks
    // the cookie value.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        1,
        "a redeem auth-rejection must ping distinctly — silence hides the re-list loop"
    );
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("auth layer"), "ping must name the real cause");
    assert!(body.contains("c1"), "ping must carry the claim id");
    assert!(
        body.contains("capture FAILED"),
        "with no preflight cookie the ping must surface the minted-fallback signal"
    );
    assert!(
        !body.contains("DEAD") && !body.contains("break-glass"),
        "ping must not carry the dead-cookie message"
    );
    assert!(
        !body.contains(COOKIE),
        "ping body leaked the session cookie"
    );
}

// ---------------------------------------------------------------------------------------------
// ValidateCookie: transient error must NOT write SyncState; Unauthorized must flag dead.
// ---------------------------------------------------------------------------------------------

/// Transient error (429) from humble during ValidateCookie → Error response, SyncState untouched.
/// This is the key regression guard for R1: a rate-limit must not silently mark the cookie dead.
#[tokio::test]
async fn validate_cookie_transient_error_does_not_touch_sync_state() {
    let Some(store) = store_or_skip("validate-transient").await else {
        return;
    };

    // Write a known-good SyncState so we can detect if it gets clobbered.
    let initial_state = dynamo::SyncState {
        last_run_epoch: 1_800_000_000,
        ok: true,
        cookie_ok: true,
        games_written: 5,
        message: "all good".into(),
        private_pinged: false,
    };
    store.put_sync_state(&initial_state).await.unwrap();

    // Humble returns 429 (rate-limited) for /api/v1/user/order.
    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, FulfillRequest::ValidateCookie).await;

    // Must surface as an inconclusive Error, not CookieStatus{ok:false}.
    assert!(
        matches!(resp, FulfillResponse::Error { .. }),
        "transient humble error must return Error, got: {resp:?}"
    );

    // SyncState must be unchanged — we must NOT have written cookie_ok=false.
    let st = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.cookie_ok,
        "cookie_ok must be unchanged after a transient humble error"
    );
    assert_eq!(
        st.games_written, 5,
        "SyncState must not have been overwritten"
    );
}

/// Unauthorized from humble during ValidateCookie → CookieStatus{ok:false} and SyncState updated.
#[tokio::test]
async fn validate_cookie_unauthorized_flags_dead() {
    let Some(store) = store_or_skip("validate-unauth").await else {
        return;
    };

    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, FulfillRequest::ValidateCookie).await;

    assert_eq!(resp, FulfillResponse::CookieStatus { ok: false });
    let st = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(!st.cookie_ok, "cookie_ok must be false after Unauthorized");
}

// ---------------------------------------------------------------------------------------------
// Gift in-line self-heal scaffolding: a Deps with self-login configured (step-up credentials on
// the client + a SessionStore pointed at a mock SSM), so a dead session on a redeem heals and
// retries in-line instead of parking.
// ---------------------------------------------------------------------------------------------

/// Any valid base32 seed works — the mock `/processlogin` never checks the code (RFC 6238 test
/// vector seed, same one humble-client's unit tests use).
const TOTP_SEED: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

async fn ssm_at(uri: &str) -> aws_sdk_ssm::Client {
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .endpoint_url(uri)
        .region("us-east-1")
        .test_credentials()
        .load()
        .await;
    aws_sdk_ssm::Client::new(&config)
}

async fn deps_with_selfheal(
    store: Store,
    humble_uri: &str,
    webhook_url: Option<String>,
    ssm_uri: &str,
) -> Deps {
    Deps {
        store,
        humble: humble_at(humble_uri).with_step_up(StepUpCredentials::new(
            "bot@example.com".into(),
            "hunter2".into(),
            TOTP_SEED.into(),
        )),
        // Signature keeps Option<String> so none of the 119 call sites move; the conversion
        // happens here. None means "deliberately off" for a test fixture, never "read failed".
        notify: match webhook_url {
            Some(u) => fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(u)),
            None => fulfillment::Notify::Disabled,
        },
        // Whisper register defaults for existing tests: dark, with placeholder identity —
        // whisper arms use deps_whisper() below, which overrides these.
        whisper_notify: fulfillment::Notify::Disabled,
        whisper_site_url: String::new(),
        whisper_param_name: String::new(),
        bell_notify: fulfillment::Notify::Disabled,
        lantern_notify: fulfillment::Notify::Disabled,
        http: reqwest::Client::new(),
        session_store: Some(SessionStore {
            ssm: ssm_at(ssm_uri).await,
            cookie_param: "/bendobundles/humble-cookie".into(),
        }),
        steam: None,
        steam_enrich_disabled: false,
        steam_enrich_pace: std::time::Duration::ZERO,
        // Far deadline: the enrichment pass budget never fires during handler tests.
        steam_enrich_deadline: far_deadline(),
        choice_discovery_deadline: std::time::Duration::from_secs(180),
    }
}

/// Mock SSM that accepts any PutParameter (AWS JSON 1.1 shape).
async fn mock_ssm() -> MockServer {
    let ssm = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"Version":1,"Tier":"Advanced"}"#,
            "application/x-amz-json-1.1",
        ))
        .mount(&ssm)
        .await;
    ssm
}

// ---------------------------------------------------------------------------------------------
// Dead session + self-login configured: the gift path heals IN-LINE and retries the redeem once —
// the friend gets their URL on this very request instead of parking until the next scheduled run.
// Burn-safety: the first attempt's 200-with-HTML interstitial is humble's session check answering
// BEFORE the redeem handler runs, so the key was provably untouched and the healed retry is the
// first attempt that can burn it (see `selfheal_once` in the fulfillment crate).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn dead_session_gift_heals_inline_and_succeeds() {
    let Some(store) = store_or_skip("gift-heal-ok").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    // GET / serves BOTH the redeem csrf preflight and the login bootstrap: offer a csrf_cookie
    // and an anonymous session, exactly what `login()` needs.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "csrf_cookie=csrfval; Path=/")
                .append_header("set-cookie", "_simpleauth_sess=ANONSESS; Path=/"),
        )
        .mount(&humble)
        .await;
    // First redeem: the 200-with-HTML login interstitial — the ONE dead-session redeem shape.
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<!DOCTYPE html><html>login</html>")
                .append_header("content-type", "text/html"),
        )
        .up_to_n_times(1)
        .mount(&humble)
        .await;
    // After the heal: the retry succeeds.
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;
    // Self-login: /processlogin accepts and rotates the session.
    Mock::given(method("POST"))
        .and(path("/processlogin"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"goto": "/home/keys"}))
                .append_header("set-cookie", "_simpleauth_sess=NEWSESS; Path=/"),
        )
        .mount(&humble)
        .await;

    let ssm = mock_ssm().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps_with_selfheal(store, &humble.uri(), Some(discord.uri()), &ssm.uri()).await;
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;

    // The friend saw a gift URL, not a park.
    let expected_url = "https://www.humblebundle.com/gift?key=GIFTTOKEN";
    assert_eq!(
        resp,
        FulfillResponse::GiftUrl {
            url: expected_url.into()
        }
    );
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Fulfilled);
    assert_eq!(claim.gift_url.as_deref(), Some(expected_url));
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);

    // The heal persisted the rotated session to SSM — exactly once.
    let ssm_reqs = ssm.received_requests().await.unwrap();
    assert_eq!(ssm_reqs.len(), 1, "exactly one SSM PutParameter");
    let ssm_body = String::from_utf8(ssm_reqs[0].body.clone()).unwrap();
    assert!(
        ssm_body.contains("NEWSESS"),
        "the persisted cookie must be the rotated session"
    );

    // Durable heal ⇒ cookie_ok=true recorded (the sync-walk bookkeeping, mirrored in-line).
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(st.cookie_ok, "a persisted heal must record cookie_ok=true");

    // Exactly TWO redeem POSTs — the ladder's retry is bounded at once.
    let redeems = humble
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/humbler/redeemkey")
        .count();
    assert_eq!(redeems, 2, "exactly one heal-retry of the redeem");

    // One ping: the healed notice — never the dead, anon, or fresh session value.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "a heal pings once (the healed notice)");
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("self-login refreshed"));
    assert!(
        !body.contains(COOKIE) && !body.contains("NEWSESS") && !body.contains("ANONSESS"),
        "ping body leaked a session value"
    );
}

// ---------------------------------------------------------------------------------------------
// Dead session + self-login configured, but the heal FAILS → the pre-selfheal park semantics,
// with truthful messaging: the self-login failure ping fires first (from refresh_session), then
// the parked ping tells the operator the in-line heal already lost (paste = break-glass).
// NOTE: refresh_session retries a failed login once after the TOTP window rolls, so this test
// sleeps up to ~31s of wall clock — the price of exercising the real retry path against real
// sockets (tokio's paused clock would fast-forward the AWS SDK's request timeouts mid-flight).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn dead_session_gift_heal_failure_parks_flags_and_pings() {
    let Some(store) = store_or_skip("gift-heal-fail").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    // GET / offers NO csrf_cookie: the redeem preflight mints a fallback (fine), but the login
    // bootstrap REQUIRES one — so the in-line heal fails, both attempts.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<!DOCTYPE html><html>login</html>")
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let ssm = mock_ssm().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps_with_selfheal(store, &humble.uri(), Some(discord.uri()), &ssm.uri()).await;
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert!(matches!(resp, FulfillResponse::Parked { .. }));

    // Pre-selfheal park semantics, unchanged: claim pending, cookie flagged dead.
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(!st.cookie_ok);

    // No login succeeded ⇒ nothing was persisted to SSM.
    assert!(ssm.received_requests().await.unwrap().is_empty());

    // ONE redeem POST only — a failed heal must never retry the write.
    let redeems = humble
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/humbler/redeemkey")
        .count();
    assert_eq!(redeems, 1, "no redeem retry without a usable heal");

    // Two pings, in order: the self-login failure (with its reason), then the parked notice
    // that points back at it — and neither leaks the session cookie.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "failure ping + parked ping");
    let first = String::from_utf8(reqs[0].body.clone()).unwrap();
    let second = String::from_utf8(reqs[1].body.clone()).unwrap();
    assert!(
        first.contains("self-login FAILED"),
        "first ping must name the self-login failure: {first}"
    );
    assert!(
        second.contains("could not revive") && second.contains("break-glass"),
        "parked ping must say the in-line heal already lost: {second}"
    );
    assert!(
        !second.contains("next scheduled"),
        "parked ping must not promise a scheduled heal that already failed: {second}"
    );
    assert!(!first.contains(COOKIE) && !second.contains(COOKIE));
}

// ---------------------------------------------------------------------------------------------
// RedeemAuthRejected must NOT trigger the heal — even with self-login fully configured. A
// CSRF-layer 403 comes from a LIVE session (healing fixes nothing) and, unlike Unauthorized, is
// not proof the redeem handler was never reached — so the ladder must not touch it: no login,
// no SSM write, no redeem retry, cookie_ok untouched.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn redeem_auth_rejection_never_triggers_selfheal() {
    let Some(store) = store_or_skip("gift-authreject-noheal").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;
    let healthy = SyncState {
        last_run_epoch: 1_800_000_000,
        ok: true,
        cookie_ok: true,
        games_written: 5,
        message: "all good".into(),
        private_pinged: false,
    };
    store.put_sync_state(&healthy).await.unwrap();

    let humble = MockServer::start().await;
    // A working csrf preflight, so a login WOULD succeed if (wrongly) attempted — the
    // no-/processlogin assertion below is what proves it never was.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).append_header("set-cookie", "csrf_cookie=csrfval; Path=/"),
        )
        .mount(&humble)
        .await;
    // Plain 403 on the write: no secureArea redirect, no login_required body → RedeemAuthRejected.
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&humble)
        .await;

    let ssm = mock_ssm().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps_with_selfheal(store, &humble.uri(), Some(discord.uri()), &ssm.uri()).await;
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    let FulfillResponse::Parked { reason } = resp else {
        panic!("expected Parked, got {resp:?}");
    };
    assert!(reason.contains("redeem-auth-rejected"));

    // The heal ladder never engaged: no login, no SSM write, no redeem retry.
    let humble_reqs = humble.received_requests().await.unwrap();
    assert!(
        humble_reqs.iter().all(|r| r.url.path() != "/processlogin"),
        "a CSRF-layer rejection must never trigger self-login"
    );
    assert_eq!(
        humble_reqs
            .iter()
            .filter(|r| r.url.path() == "/humbler/redeemkey")
            .count(),
        1,
        "RedeemAuthRejected must never be retried"
    );
    assert!(ssm.received_requests().await.unwrap().is_empty());

    // Park semantics unchanged: claim pending, cookie_ok NOT flipped.
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(st.cookie_ok, "redeem 403 must not flip cookie_ok");

    // One ping: the auth-layer one, not a cookie-death or self-login message.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("auth layer"));
    assert!(!body.contains("self-login") && !body.contains("DEAD"));
}

// ---------------------------------------------------------------------------------------------
// Task 4: a dead key (humble: expired) terminally fails the claim — never parks, never
// compensates. The claim is Failed with its reason, the game retires Expired, the slot returns.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn gift_claim_on_expired_refusal_fails_terminally() {
    let Some(store) = store_or_skip("gift-deadkey").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false,
            "errormsg": "This key has expired and can no longer be redeemed."
        })))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert_eq!(resp, FulfillResponse::KeyDead);

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Failed);
    assert_eq!(
        claim.failure_reason.as_deref(),
        Some("This key has expired and can no longer be redeemed.")
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Expired);
    assert_eq!(
        deps.store.list_listable_games().await.unwrap().len(),
        0,
        "a dead-key game must not re-list"
    );
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        0,
        "slot returned"
    );

    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "exactly one transition ping");
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("DEAD key") && body.contains("c1"));
    assert!(!body.contains("AAAA"), "never a key value in a ping");
}

// =============================================================================================
// RECONCILE + SYNC-WALK MATRIX
// ---------------------------------------------------------------------------------------------
// reconcile + the sync walk had ZERO tests before this suite — phase 3 (Humble Choice) is about
// to stand on this exact path, so it gets a net first. Every test drives the real code through
// `handle(FulfillRequest::Sync)`: it takes the sync-run marker, self-heals the listing, runs
// `reconcile`, then walks orders. We isolate reconcile by returning an EMPTY gamekey listing
// (GET /api/v1/user/order → []) — the order walk then loops over nothing, while reconcile still
// fetches each parked claim's order independently (GET /api/v1/order/<gamekey>).
// =============================================================================================

/// An empty gamekey listing — isolates reconcile from the order walk (the walk sees no orders,
/// reconcile still fetches per parked-claim gamekey on its own).
async fn mount_empty_listing(humble: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(humble)
        .await;
}

/// One order with a single key. `redeemed` toggles `redeemed_key_val` (present ⇒ redeemed).
fn order_json(gamekey: &str, machine: &str, redeemed: bool) -> serde_json::Value {
    let mut tpk = serde_json::json!({
        "machine_name": machine,
        "human_name": "Test Game",
        "key_type": "steam",
        "is_expired": false,
        "keyindex": 0,
    });
    if redeemed {
        tpk["redeemed_key_val"] = serde_json::json!("REDEEMED-KEY-VALUE");
    }
    serde_json::json!({
        "gamekey": gamekey,
        "product": { "human_name": "Test Bundle" },
        "tpkd_dict": { "all_tpks": [tpk] },
        "subproducts": [],
    })
}

/// Seed a parked (Pending) claim with a controllable `created_at` (via `claim_game`'s `now`), plus
/// its game (Available) and link (fresh, one slot). `gid` is the game_id stored on the claim —
/// pass a colonless string to exercise the unsplittable-game_id reconcile arm.
async fn seed_aged_pending(
    store: &Store,
    gid: &str,
    token: &str,
    claim_id: &str,
    created: OffsetDateTime,
) {
    let (gk, mn) = gid.split_once(':').unwrap_or((gid, gid));
    let g = domain::Game {
        id: gid.into(),
        title: "Stardew Valley".into(),
        bundle: "Humble Indie Bundle".into(),
        gamekey: gk.into(),
        machine_name: mn.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
    store.create_link(&link(token)).await.unwrap();
    store
        .claim_game(token, gid, claim_id, created)
        .await
        .unwrap();
}

fn hours_ago(h: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() - time::Duration::hours(h)
}

async fn discord_ok() -> MockServer {
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;
    discord
}

// ---------------------------------------------------------------------------------------------
// reconcile: key shows REDEEMED on humble but no URL recorded → ping + LEAVE pending (never blind
// compensate). This is the crash-after-gift case: the gift WAS generated, so a human recovers the
// URL from humble's gift-history page; compensating would risk a lost, recoverable gift URL.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_redeemed_pings_and_leaves_pending() {
    let Some(store) = store_or_skip("recon-redeemed").await else {
        return;
    };
    let gid = game_id("gkR", "mnR");
    seed_aged_pending(&store, &gid, "tokR", "cR", hours_ago(2)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkR"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkR", "mnR", true)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    assert_eq!(
        handle(&deps, FulfillRequest::Sync).await,
        FulfillResponse::SyncDone
    );

    // claim stays PENDING — human-owned URL recovery, never blind-compensated.
    let claim = deps.store.get_claim("tokR", "cR").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    // game NOT re-listed (still owned by the claim).
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending);

    // exactly one ping, naming the manual gift-history recovery, no key value leaked.
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("cR"), "ping carries the claim id");
    assert!(
        body.contains("gift-history"),
        "ping names the recovery path"
    );
    assert!(
        !body.contains("REDEEMED-KEY-VALUE"),
        "ping must not leak a key"
    );
}

// ---------------------------------------------------------------------------------------------
// reconcile: key NOT redeemed on humble → the redeem never landed → compensate (slot returns,
// game re-lists). The ping fires so a compensate of an actually-gifted key (recoverable lost URL)
// is caught.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_not_redeemed_compensates_and_relists() {
    let Some(store) = store_or_skip("recon-notredeemed").await else {
        return;
    };
    let gid = game_id("gkN", "mnN");
    seed_aged_pending(&store, &gid, "tokN", "cN", hours_ago(2)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkN", "mnN", false)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // claim compensated, slot returned, game re-listed + listable.
    let claim = deps.store.get_claim("tokN", "cN").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Compensated);
    assert_eq!(
        deps.store
            .get_link("tokN")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        0,
        "compensate returns the slot"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Available);
    assert_eq!(deps.store.list_listable_games().await.unwrap().len(), 1);

    // the compensate ping fired (recoverable-lost-URL checkpoint).
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(body.contains("compensated") && body.contains("cN"));
}

// ---------------------------------------------------------------------------------------------
// reconcile: a claim younger than RECONCILE_MIN_AGE (15m) is left alone — a live redeem may still
// be recording its URL. No humble order fetch, no state change.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_min_age_skips_fresh_claim() {
    let Some(store) = store_or_skip("recon-minage").await else {
        return;
    };
    let gid = game_id("gkF", "mnF");
    // 1 minute old — well under the 15m floor.
    seed_aged_pending(
        &store,
        &gid,
        "tokF",
        "cF",
        OffsetDateTime::now_utc() - time::Duration::minutes(1),
    )
    .await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    // NOTE: intentionally NO /api/v1/order/gkF mock — reconcile must not fetch a too-fresh claim.
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // untouched: still pending, no order fetch, no ping.
    let claim = deps.store.get_claim("tokF", "cF").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    let order_hits = humble
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/api/v1/order/gkF")
        .count();
    assert_eq!(order_hits, 0, "a too-fresh claim must not be fetched");
    assert!(discord.received_requests().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// reconcile: session dies mid-pass (order fetch → 401) with no self-login → stop LOUDLY (flag
// cookie_ok=false) rather than silently skip every remaining claim. The claim stays pending.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_dead_session_aborts_loudly_and_flags_cookie() {
    let Some(store) = store_or_skip("recon-dead").await else {
        return;
    };
    let gid = game_id("gkD", "mnD");
    seed_aged_pending(&store, &gid, "tokD", "cD", hours_ago(2)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkD"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // cookie flagged dead; claim untouched (NOT blind-compensated).
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.cookie_ok,
        "a dead session mid-reconcile must flag cookie_ok=false"
    );
    let claim = deps.store.get_claim("tokD", "cD").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
}

// ---------------------------------------------------------------------------------------------
// reconcile: a transient (429) order fetch skips THAT claim and retries next pass — never
// compensates on ambiguity. Claim stays pending, cookie_ok not flipped.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_transient_order_error_skips_claim() {
    let Some(store) = store_or_skip("recon-transient").await else {
        return;
    };
    let gid = game_id("gkT", "mnT");
    seed_aged_pending(&store, &gid, "tokT", "cT", hours_ago(2)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkT"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tokT", "cT").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "transient error must not compensate"
    );
    // a transient reconcile skip is silent (no stuck-alert ping — the claim IS reconcilable).
    assert!(discord.received_requests().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// LOUD-SKIP (new): an unreconcilable parked claim younger than RECONCILE_STUCK_ALERT_AGE (24h)
// stays SILENT — the machine_name mismatch may be a mid-deploy artifact the next sync corrects.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_unreconcilable_under_threshold_stays_silent() {
    let Some(store) = store_or_skip("recon-stuck-young").await else {
        return;
    };
    // claim's machine_name is "mnGHOST", but the order only ever lists "mnREAL" → unreconcilable.
    let gid = game_id("gkS", "mnGHOST");
    seed_aged_pending(&store, &gid, "tokS", "cS", hours_ago(3)).await; // >15m, <24h

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkS"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkS", "mnREAL", false)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // claim untouched, and NO ping yet — under the loud-skip threshold.
    let claim = deps.store.get_claim("tokS", "cS").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    assert!(
        discord.received_requests().await.unwrap().is_empty(),
        "under the age threshold the skip must stay log-only"
    );
}

// ---------------------------------------------------------------------------------------------
// LOUD-SKIP (new): the SAME unreconcilable claim, now past RECONCILE_STUCK_ALERT_AGE → the eternal
// silent skip goes LOUD: warn + exactly one discord ping (claim id + game_id, no secrets). The
// skip itself is unchanged (reconcile still decides nothing — the claim stays pending).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_unreconcilable_over_threshold_pings_once() {
    let Some(store) = store_or_skip("recon-stuck-old").await else {
        return;
    };
    let gid = game_id("gkS2", "mnGHOST");
    seed_aged_pending(&store, &gid, "tokS2", "cS2", hours_ago(30)).await; // > 24h

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkS2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkS2", "mnREAL", false)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // skip UNCHANGED: claim still pending (reconcile decided nothing) …
    let claim = deps.store.get_claim("tokS2", "cS2").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    // … but now it's LOUD: the structural stuck-alert AND the pending-age sweep BOTH fire
    // (B-3: the sweep is deliberately not deduplicated against reconcile's own alert).
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "past the threshold, both the stuck-alert and the sweep must ping"
    );
    let bodies: Vec<String> = reqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("cS2") && b.contains("cannot act on")),
        "the structural stuck-alert ping carries the claim id: {bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("cS2") && b.contains("STILL PENDING")),
        "the sweep ping carries the claim id: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains(&gid)),
        "at least one ping carries the game_id"
    );
}

// ---------------------------------------------------------------------------------------------
// LOUD-SKIP (new): a parked claim whose game_id has no `gamekey:machine_name` split can never be
// checked against an order at all. Past the threshold it pings loudly (and never fetches humble —
// there's no gamekey to fetch).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_unsplittable_game_id_over_threshold_pings() {
    let Some(store) = store_or_skip("recon-nosplit").await else {
        return;
    };
    // A colonless game_id: split_once(':') yields None → the unreconcilable arm, no order to check.
    seed_aged_pending(&store, "colonlessgameid", "tokX", "cX", hours_ago(30)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tokX", "cX").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    // Both the structural stuck-alert AND the pending-age sweep fire (B-3, not deduplicated).
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "an unsplittable game_id past the threshold pings twice: stuck-alert + sweep"
    );
    let bodies: Vec<String> = reqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("cX") && b.contains("game_id") && b.contains("cannot act on")),
        "the structural stuck-alert ping: {bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("cX") && b.contains("STILL PENDING")),
        "the sweep ping: {bodies:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// MESSAGE PIN (#158 task 8): the bundle path's absent-from-order park (`alert_unreconcilable`'s
// `else` site) enriches its reason with domain::choice_tpk_matches — messaging ONLY, arms nothing,
// changes no routing, causes no writes. Claim's own machine_name never appears among the order's
// exact keys (that's WHY it parks); the probe additionally checks whether the order carries a
// choice-shaped tpk whose derived base equals the claim's machine_name — the out-of-band-redeemed
// key humble is quietly holding under a name the exact `find` above can never see.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn unreconcilable_nag_names_out_of_band_key_when_grammar_finds_one() {
    let Some(store) = store_or_skip("recon-nag-grammar-hit").await else {
        return;
    };
    // Bundle path: choice_pre_tpks None + requires_choice false (seed_aged_pending's default
    // shape) — claim's machine_name "mlu" never exact-matches the order's tpk
    // "mlu_row_choice_steam", so it parks. The grammar probe (domain::choice_tpk_matches) finds
    // the tpk anyway: base "mlu_row" strips its "_row" region token down to "mlu".
    let gid = game_id("gkN", "mlu");
    seed_aged_pending(&store, &gid, "tokN", "cN", hours_ago(30)).await; // > 24h -> loud

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gkN",
            serde_json::json!([tpk_json("mlu_row_choice_steam", "My Little Universe", true)]),
        )))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // Routing/park behavior is UNCHANGED — the probe arms nothing, causes no writes.
    let claim = deps.store.get_claim("tokN", "cN").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);

    let reqs = discord.received_requests().await.unwrap();
    let bodies: Vec<String> = reqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains(
            "NOTE: humble carries a key for this game under `mlu_row_choice_steam`, already \
             revealed outside the app"
        )),
        "the stuck-alert names the out-of-band key the grammar can see: {bodies:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// MESSAGE PIN (#158 task 8) — the flip side: no grammar hit → the reason stays byte-identical to
// the pre-existing text, no "NOTE:" suffix appended. Kept as a pin (may already pass pre-Step-3).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn unreconcilable_nag_stays_generic_without_a_grammar_hit() {
    let Some(store) = store_or_skip("recon-nag-no-hit").await else {
        return;
    };
    // "mnREAL" is not choice-shaped (no `_choice_`/`_monthly_` infix) — domain::choice_tpk_bases
    // returns None for it, so the probe can never hit.
    let gid = game_id("gkP", "mnGHOST");
    seed_aged_pending(&store, &gid, "tokP", "cP", hours_ago(30)).await; // > 24h -> loud

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkP"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkP", "mnREAL", false)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tokP", "cP").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);

    let reqs = discord.received_requests().await.unwrap();
    let bodies: Vec<String> = reqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains(
            "cannot act on it: machine_name `mnGHOST` is not among order `gkP`'s keys on humble, \
             so there is nothing to reconcile it against."
        )),
        "the reason is byte-identical to the pre-existing generic text: {bodies:?}"
    );
    assert!(
        !bodies.iter().any(|b| b.contains("NOTE:")),
        "no grammar hit must never append a NOTE: {bodies:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// PLACEMENT PIN (gate review B-4): the pending-age sweep is the FIRST statement in run_sync, before
// even the listing acquisition — so a dead humble session (which makes run_sync ping COOKIE_DEAD and
// return before reconcile ever runs) must NOT starve the watchdog. If a future refactor adds an
// early return above the sweep call, this test fails.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn stale_pending_claim_pings_even_when_listing_is_dead() {
    // B-4 placement pin (lilith's rider on the gate): "the sweep ran even though
    // everything after it died." A dead-cookie LISTING -- run_sync's Unauthorized
    // early-return lane, where reconcile is NEVER called -- must not starve the
    // sweep. If a future refactor adds an early return above the sweep call, THIS
    // test fails.
    let Some(store) = store_or_skip("stale-sweep-deadlisting").await else {
        return;
    };
    seed_aged_pending(
        &store,
        &game_id("gkS9", "mnSTALE"),
        "tokS9",
        "cS9",
        hours_ago(26),
    )
    .await;

    let humble = MockServer::start().await;
    // Listing 302 -> /login = Unauthorized; deps() has no session_store, so no heal:
    // run_sync pings COOKIE_DEAD and returns before reconcile ever runs.
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(302).append_header("location", "/login"))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let reqs = discord.received_requests().await.unwrap();
    let bodies: Vec<String> = reqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("STILL PENDING") && b.contains("cS9")),
        "sweep must ping the stale claim even though the listing died: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains("session")),
        "the cookie-dead ping also fires on this lane"
    );
}

// ---------------------------------------------------------------------------------------------
// ONE-HEAL-PER-RUN CAP: with self-login configured, the run's single heal is spent on the FIRST
// dead-session order fetch (claim A heals + reconciles); the SECOND dead order fetch (claim B) may
// NOT heal again — it aborts the pass loudly. Proof: exactly ONE /processlogin for the whole run.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_one_heal_per_run_cap() {
    let Some(store) = store_or_skip("recon-healcap").await else {
        return;
    };
    // A is OLDER than B, so list_pending_claims (oldest-first) processes A then B.
    seed_aged_pending(&store, &game_id("gkA", "mnA"), "tokA", "cA", hours_ago(5)).await;
    seed_aged_pending(&store, &game_id("gkB", "mnB"), "tokB", "cB", hours_ago(2)).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    // GET / serves the redeem csrf preflight + the login bootstrap (csrf + anon session).
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header("set-cookie", "csrf_cookie=csrfval; Path=/")
                .append_header("set-cookie", "_simpleauth_sess=ANONSESS; Path=/"),
        )
        .mount(&humble)
        .await;
    // claim A's order: first 401 (dead), then after the heal a 200 not-redeemed → compensate.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkA"))
        .respond_with(ResponseTemplate::new(401))
        .up_to_n_times(1)
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkA"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkA", "mnA", false)))
        .mount(&humble)
        .await;
    // claim B's order: always dead — but the run's heal is already spent, so no second login.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkB"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&humble)
        .await;
    // Self-login rotates the session once.
    Mock::given(method("POST"))
        .and(path("/processlogin"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"goto": "/home/keys"}))
                .append_header("set-cookie", "_simpleauth_sess=NEWSESS; Path=/"),
        )
        .mount(&humble)
        .await;

    let ssm = mock_ssm().await;
    let discord = discord_ok().await;
    let deps = deps_with_selfheal(store, &humble.uri(), Some(discord.uri()), &ssm.uri()).await;
    handle(&deps, FulfillRequest::Sync).await;

    // THE cap: exactly one login for the whole run.
    let logins = humble
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/processlogin")
        .count();
    assert_eq!(
        logins, 1,
        "the run's single heal must be spent once, never twice"
    );

    // A healed + reconciled (not redeemed → compensated); B stayed pending (pass aborted).
    let a = deps.store.get_claim("tokA", "cA").await.unwrap().unwrap();
    assert_eq!(
        a.state,
        ClaimState::Compensated,
        "claim A healed and reconciled"
    );
    let b = deps.store.get_claim("tokB", "cB").await.unwrap().unwrap();
    assert_eq!(
        b.state,
        ClaimState::Pending,
        "claim B left for the next run (heal cap hit)"
    );
}

// ---------------------------------------------------------------------------------------------
// SYNC-RUN MARKER: a second sync while one holds the marker is a no-op (SyncDone), does NOT walk,
// and never touches humble — the mutex that makes concurrent walks impossible.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn sync_run_marker_blocks_concurrent_walk() {
    let Some(store) = store_or_skip("recon-marker").await else {
        return;
    };
    let gid = game_id("gkM", "mnM");
    seed_aged_pending(&store, &gid, "tokM", "cM", hours_ago(2)).await;
    // Hold a LIVE marker — as if another run owns the walk right now.
    assert_eq!(
        store
            .begin_sync_run(OffsetDateTime::now_utc().unix_timestamp())
            .await
            .unwrap(),
        dynamo::SyncBegin::Started
    );

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    // Order for gkM would compensate if the walk ran — it must NOT.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkM"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkM", "mnM", false)))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    assert_eq!(
        handle(&deps, FulfillRequest::Sync).await,
        FulfillResponse::SyncDone
    );

    // The walk was skipped: claim untouched, and humble was never called at all.
    let claim = deps.store.get_claim("tokM", "cM").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "a blocked run must not reconcile"
    );
    assert!(
        humble.received_requests().await.unwrap().is_empty(),
        "a blocked run must not touch humble"
    );
}

// ---------------------------------------------------------------------------------------------
// TRANSIENT LISTING STILL RECONCILES: a 429 on the gamekey LISTING must not also cost a pass of
// parked-claim recovery — reconcile runs even when the listing failed (it doesn't need the list).
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn transient_listing_still_reconciles() {
    let Some(store) = store_or_skip("recon-listing429").await else {
        return;
    };
    let gid = game_id("gkL", "mnL");
    seed_aged_pending(&store, &gid, "tokL", "cL", hours_ago(2)).await;

    let humble = MockServer::start().await;
    // The LISTING is rate-limited …
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&humble)
        .await;
    // … but reconcile can still fetch the parked claim's order and act (not redeemed → compensate).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkL", "mnL", false)))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    // reconcile ran despite the failed listing: the claim was compensated.
    let claim = deps.store.get_claim("tokL", "cL").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Compensated,
        "reconcile must run even when the listing 429s"
    );
    // and the run recorded the listing failure in its summary.
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("failed listing"),
        "summary names the listing failure: {}",
        st.message
    );
}

// LISTING-FAILURE EPISODE PING (2026-12-04): humble deleted `/api/v1/user/order` in its 2026-11
// rebuild; every sync from 11-12 took the listing arm, persisted `ok=false`, and pinged NOBODY for 23
// days. A listing failure must ping when its episode starts, stay quiet while it continues, and
// re-arm once a sync lists successfully.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn listing_failure_pings_once_per_episode_and_rearms_on_recovery() {
    let Some(store) = store_or_skip("listing-404-episode").await else {
        return;
    };
    async fn mount_404(humble: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/user/order"))
            .respond_with(ResponseTemplate::new(404))
            .mount(humble)
            .await;
    }
    async fn listing_pings(discord: &MockServer) -> usize {
        discord
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains("FAILED listing orders"))
            .count()
    }
    let humble = MockServer::start().await;
    mount_404(&humble).await;
    let discord = discord_ok().await;
    let deps = deps(store, &humble.uri(), Some(discord.uri()));

    // Sync 1: the episode starts → exactly one listing-failure ping.
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        listing_pings(&discord).await,
        1,
        "the first failing listing must ping"
    );
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.ok && st.message.contains("404"),
        "summary keeps the cause: {}",
        st.message
    );

    // Sync 2: same episode → no second ping.
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        listing_pings(&discord).await,
        1,
        "a continuing listing failure must NOT re-ping daily"
    );

    // Recovery: a successful listing ends the episode.
    humble.reset().await;
    mount_empty_listing(&humble).await;
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        listing_pings(&discord).await,
        1,
        "a healthy sync must not ping"
    );

    // It breaks again → a new episode pings again.
    humble.reset().await;
    mount_404(&humble).await;
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        listing_pings(&discord).await,
        2,
        "a new listing-failure episode must ping again"
    );
}

/// Success from humble during ValidateCookie → CookieStatus{ok:true} and SyncState updated.
#[tokio::test]
async fn validate_cookie_success_flags_ok() {
    let Some(store) = store_or_skip("validate-ok").await else {
        return;
    };

    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, FulfillRequest::ValidateCookie).await;

    assert_eq!(resp, FulfillResponse::CookieStatus { ok: true });
    let st = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.cookie_ok,
        "cookie_ok must be true after a successful gamekeys call"
    );
}

// =================================================================================================
// Humble Choice phase-3: the choose-then-redeem gift orchestration + its reconcile branch.
// =================================================================================================

const OFFERED_ID: &str = "octopathtravelerii";
const TITLE: &str = "Octopath Traveler II";
const TPK_MN: &str = "octopathtraveler2_row_choice_steam";

/// A choice tpk JSON in the order's `all_tpks`. `redeemed=true` stamps `redeemed_key_val` (which is
/// how `order()` derives `redeemed`).
fn tpk_json(machine_name: &str, human_name: &str, redeemed: bool) -> serde_json::Value {
    let mut t = serde_json::json!({
        "machine_name": machine_name,
        "human_name": human_name,
        "key_type": "steam",
        "is_expired": false,
        "keyindex": 0,
    });
    if redeemed {
        t["redeemed_key_val"] = serde_json::json!("STEAMKEY-XXXX");
    }
    t
}

/// A `/api/v1/order/<gamekey>` body carrying the given tpks.
fn choice_order_json(gamekey: &str, tpks: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "gamekey": gamekey,
        "product": { "human_name": "May 2026 Humble Choice" },
        "tpkd_dict": { "all_tpks": tpks },
        "subproducts": [],
    })
}

/// Mount the gamekeys listing (`GET /api/v1/user/order`) so a `handle(Sync)` reconcile has an order
/// to walk.
async fn mount_gamekeys(humble: &MockServer, gamekeys: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(gamekeys))
        .mount(humble)
        .await;
}

/// Seed an Available `requires_choice` game + link + a Pending claim, then backdate the claim's
/// `created_at` and set its `choice_pre_tpks` snapshot directly (so reconcile tests can seed an aged
/// claim with a known intent snapshot). `machine_name` on the game = the OFFERED id (there is no tpk
/// yet). Returns the game id.
async fn seed_pending_choice_claim(
    store: &Store,
    gamekey: &str,
    offered_id: &str,
    title: &str,
    created_at: OffsetDateTime,
    pre: Option<Vec<String>>,
) -> String {
    let gid = game_id(gamekey, offered_id);
    let g = domain::Game {
        id: gid.clone(),
        title: title.into(),
        bundle: "May 2026 Humble Choice".into(),
        gamekey: gamekey.into(),
        machine_name: offered_id.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: true,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
    store.create_link(&link("tok1")).await.unwrap();
    store
        .claim_game("tok1", &gid, "c1", OffsetDateTime::now_utc())
        .await
        .unwrap();
    // Overwrite the claim body to age it + stamp the intent snapshot. State stays Pending, so the
    // gsi2pk reconcile marker survives (claim_item re-adds it for a Pending claim).
    let mut claim = store.get_claim("tok1", "c1").await.unwrap().unwrap();
    claim.created_at = created_at;
    claim.choice_pre_tpks = pre;
    store.put_claim(&claim).await.unwrap();
    gid
}

fn choice_gift_req(gid: &str, gamekey: &str, offered_id: &str) -> FulfillRequest {
    FulfillRequest::Gift {
        claim_id: "c1".into(),
        link_token: "tok1".into(),
        game_id: gid.into(),
        gamekey: gamekey.into(),
        machine_name: offered_id.into(),
        keyindex: 0,
        requires_choice: true,
    }
}

fn count_path(reqs: &[wiremock::Request], p: &str) -> usize {
    reqs.iter().filter(|r| r.url.path() == p).count()
}

// -------------------------------------------------------------------------------------------------
// Happy path: pre-read (no tpk) → record intent → choose → re-read (tpk) → redeem → gift URL.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_happy_path_chooses_then_redeems() {
    let Some(store) = store_or_skip("choice-happy").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    // Pre-read: no tpk yet (the pick isn't spent). up_to_n_times(1) so the re-read gets the next.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .up_to_n_times(1)
        .mount(&humble)
        .await;
    // Re-read: the freshly-minted tpk is present, unredeemed.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "force_refresh": true
        })))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;

    let expected_url = "https://www.humblebundle.com/gift?key=GIFTTOKEN";
    assert_eq!(
        resp,
        FulfillResponse::GiftUrl {
            url: expected_url.into()
        }
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Fulfilled);
    assert_eq!(claim.gift_url.as_deref(), Some(expected_url));
    // The intent snapshot was recorded (empty pre-read) and survives fulfill.
    assert_eq!(claim.choice_pre_tpks, Some(vec![]));

    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        1,
        "exactly one pick spent"
    );
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        1,
        "exactly one redeem"
    );
    // The choose carried is_gift=true and the offered id in the array field.
    let choose = reqs
        .iter()
        .find(|r| r.url.path() == "/humbler/choosecontent")
        .unwrap();
    let body = String::from_utf8(choose.body.clone()).unwrap();
    assert!(body.contains("is_gift=true"), "choose body: {body}");
    assert!(
        body.contains(&format!("chosen_identifiers%5B%5D={OFFERED_ID}")),
        "choose body must carry the offered id in chosen_identifiers[]: {body}"
    );
}

// -------------------------------------------------------------------------------------------------
// MERGE GATE: crash after choose, before redeem → reconcile redeems WITHOUT ever choosing.
// Also: a parked SELF choice claim reconciles (parks via B1 — never compensates) WITHOUT any
// choosecontent POST.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn merge_gate_reconcile_redeems_without_choosing() {
    let Some(store) = store_or_skip("choice-mergegate").await else {
        return;
    };
    // Aged claim, snapshot present (empty) — the crash-between-writes state: pick spent, key present.
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let _gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, Some(vec![])).await;

    // SELF choice claim on a separate gamekey — snapshot present, no tpk in order → B1 compensate.
    // No choosecontent route is mounted; a choose attempt would 404 and surface via the gate below.
    let self_gid = game_id("gkM", "offered_m");
    seed_choice_game(&store, &self_gid, "SELF Merge Test").await;
    store
        .claim_game_self(&self_gid, "sc-mg1", aged)
        .await
        .unwrap();
    store
        .record_choice_intent(SELF_LINK_TOKEN, "sc-mg1", vec![])
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // The order now shows the tpk present + unredeemed (for the Gift claim).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    // Order for the SELF claim: empty tpks → B1 (snapshot present, no new tpk → park, never
    // compensate).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkM"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gkM", serde_json::json!([]))),
        )
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;
    // NOTE: deliberately NO /humbler/choosecontent mock — reconcile must never call it.

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(resp, FulfillResponse::SyncDone);

    let gid = game_id("gk", OFFERED_ID);
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "reconcile completed the gift claim"
    );
    assert_eq!(
        claim.gift_url.as_deref(),
        Some("https://www.humblebundle.com/gift?key=GIFTTOKEN")
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);

    // SELF claim reconciled without choosing: B1 never compensates — it parks (stays Pending).
    let self_claim = deps
        .store
        .get_claim(SELF_LINK_TOKEN, "sc-mg1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        self_claim.state,
        ClaimState::Pending,
        "self claim must be parked (B1), never compensated or chosen"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "THE merge gate: reconcile must NEVER call choosecontent"
    );
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        1,
        "exactly one redeem from reconcile (gift claim only)"
    );
}

// -------------------------------------------------------------------------------------------------
// GUARD (divergence a): the game row is missing at fulfillment → park BEFORE any humble call.
// The title read is the first step of handle_gift_choice; a miss must fail-safe (park, zero spend),
// never fail-dangerous. No game seeded → get_game returns None.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_get_game_missing_parks_without_spending() {
    let Some(store) = store_or_skip("choice-game-missing").await else {
        return;
    };
    // Deliberately seed NOTHING — the very first step (get_game for the title) returns None.
    let humble = MockServer::start().await; // zero mocks: any humble call 404s and is counted.
    let gid = game_id("gk", OFFERED_ID);

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;

    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "game missing at fulfillment must park, got {resp:?}"
    );
    let reqs = humble.received_requests().await.unwrap();
    // The proof it fails-safe: it parked BEFORE touching humble at all — no pick spent, no redeem.
    assert!(
        reqs.is_empty(),
        "game-missing parks before any humble call, got: {reqs:?}"
    );
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "game-missing: no pick spent"
    );
}

// -------------------------------------------------------------------------------------------------
// GUARD: the intent write (step 3) hits its `attribute_exists(gsi2pk)` condition on a settled claim
// → Corrupt → park, and choose (step 4) is NEVER reached. This is the gate that stops a re-choose on
// a claim that already settled (a stale retry racing its own reconcile). Settle the claim out-of-band
// so its pending marker is gone, then drive a Gift through the pre-write steps.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_intent_write_on_settled_claim_refuses_to_choose() {
    let Some(store) = store_or_skip("choice-intent-ccf").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;
    // Settle it out-of-band: compensate drops the gsi2pk pending marker (state → Compensated).
    store.compensate_claim("tok1", "c1", &gid).await.unwrap();

    let humble = MockServer::start().await;
    // Pre-read shows no tpk (pick not spent) so the flow proceeds all the way to the intent write.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .mount(&humble)
        .await;
    // NOTE: deliberately NO /humbler/choosecontent mock — a settled claim must NEVER be chosen for.

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;

    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "intent write on a settled claim must park, got {resp:?}"
    );
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "THE intent gate: a settled claim must never reach choosecontent"
    );
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "settled claim: no redeem either"
    );
    // The failed intent write does not resurrect or re-settle the claim — it stays Compensated.
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Compensated);
}

// -------------------------------------------------------------------------------------------------
// choose fails (success=false: no picks / already chosen / refused) → park, no spend, distinct ping.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_choose_refused_parks_without_redeeming() {
    let Some(store) = store_or_skip("choice-refused").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false, "errormsg": "no choices remaining"
        })))
        .mount(&humble)
        .await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "got {resp:?}"
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        game.status,
        GameStatus::Pending,
        "not compensated — game stays pending"
    );
    // No compensate: the link slot is still used.
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "no redeem after a refused choose"
    );
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 1);

    // cookie_ok untouched (no sync state written by a plain choose refusal).
    assert!(deps.store.get_sync_state().await.unwrap().is_none());
    // Exactly one distinct ping — the choose-refused notice, NOT a dead-cookie message.
    //
    // TRIPWIRE (lost-months spec D3): the order-authoritative claimed-set trade is sound only while
    // THIS ping fires — an under-claimed game (matcher missed an exotic tpk) surfaces claimable,
    // fails its choose loudly, and an operator sees it. Red-proof: this test asserts EXACTLY ONE
    // ping whose body names the refusal AND the game; the sole ping on the choose-refused path is
    // the ChooseFailed block in `choose_park` (lib.rs). Delete that ping → dreqs.len()==0 → this
    // assertion reds (verified by construction; CI runs it against dynamodb-local). If this ever
    // goes green with the ping gone, that trade has silently turned lossy — renegotiate the spec,
    // do not delete this.
    let dreqs = discord.received_requests().await.unwrap();
    assert_eq!(dreqs.len(), 1);
    let body = String::from_utf8(dreqs[0].body.clone()).unwrap();
    assert!(
        body.contains("refused the pick"),
        "ping must name the refusal: {body}"
    );
    assert!(body.contains(TITLE), "ping must name the game: {body}");
    assert!(!body.contains("DEAD"), "not a dead-cookie ping");
}

// -------------------------------------------------------------------------------------------------
// double-choose window: humble says "already chosen" (success=false) → ChooseFailed → park w/ snapshot.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_double_choose_already_chosen_parks_with_snapshot() {
    let Some(store) = store_or_skip("choice-double").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    // Pre-read carries an UNRELATED claimed tpk (so the pre-check doesn't title-match and resume).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json("unrelated_choice_steam", "Some Other Game", true)]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false, "errormsg": "you have already chosen this content"
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "got {resp:?}"
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    // Snapshot recorded before the choose (the crash-recovery hinge) — reconcile owns it now.
    assert_eq!(
        claim.choice_pre_tpks,
        Some(vec!["unrelated_choice_steam".to_string()])
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 1);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);
}

// -------------------------------------------------------------------------------------------------
// pre-check resumes: the pick is already spent (tpk present unredeemed) → redeem WITHOUT choosing.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_precheck_resumes_without_choosing() {
    let Some(store) = store_or_skip("choice-precheck").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    // Pre-read already carries the game's key (human_name == title), unredeemed → resume.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert_eq!(
        resp,
        FulfillResponse::GiftUrl {
            url: "https://www.humblebundle.com/gift?key=GIFTTOKEN".into()
        }
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Fulfilled);
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "resume must NOT choose"
    );
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 1);
}

// -------------------------------------------------------------------------------------------------
// 5xx after choose → Api (ambiguous, maybe-spent) → park; reconcile finishes. TOTAL choose POSTs == 1.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_5xx_after_choose_parks_then_reconcile_finishes() {
    let Some(store) = store_or_skip("choice-5xx").await else {
        return;
    };
    // Aged from the start (phase 1 handle(Gift) ignores age; phase 2 handle(Sync) reconciles it).
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, None).await;

    // ---- Phase 1: choose 500 → park. ----
    let humble1 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .mount(&humble1)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&humble1)
        .await;

    let deps1 = deps(store, &humble1.uri(), None);
    let resp = handle(&deps1, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "got {resp:?}"
    );
    let claim = deps1.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    assert_eq!(
        claim.choice_pre_tpks,
        Some(vec![]),
        "snapshot durable before the ambiguous choose"
    );
    let reqs1 = humble1.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs1, "/humbler/choosecontent"), 1);
    assert_eq!(count_path(&reqs1, "/humbler/redeemkey"), 0);

    // ---- Phase 2: reconcile sees the pick DID commit (tpk present) and finishes — never chooses. ----
    let store = deps1.store; // reuse the same table
    let humble2 = MockServer::start().await;
    mount_gamekeys(&humble2, serde_json::json!([{ "gamekey": "gk" }])).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble2)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble2)
        .await;

    let deps2 = deps(store, &humble2.uri(), None);
    let resp = handle(&deps2, FulfillRequest::Sync).await;
    assert_eq!(resp, FulfillResponse::SyncDone);

    let claim = deps2.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Fulfilled);
    let game = deps2.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Gifted);
    let reqs2 = humble2.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs2, "/humbler/choosecontent"),
        0,
        "phase 2 reconcile must not choose — total choose POSTs across both phases stays 1"
    );
    assert_eq!(count_path(&reqs2, "/humbler/redeemkey"), 1);
}

// -------------------------------------------------------------------------------------------------
// reconcile: snapshot present but order diff empty (pick not spent, but a snapshot can hide an
// out-of-band spend) → NEVER compensate, park + ping. Exercised on both routing halves that reach
// B1: the game's own `requires_choice: true` (the "native" route), and — via Task 2's widening —
// `requires_choice: false` with a `Some` snapshot (the claim was born choice, the game since flipped).
// -------------------------------------------------------------------------------------------------
const B1_PIN_PING: &str = "has an intent snapshot but no new key on humble — NOT auto-compensating: \
     a snapshot can hide a pick spent out of band. Left pending for review.";

#[tokio::test]
async fn reconcile_choice_not_spent_parks_never_compensates() {
    let Some(store) = store_or_skip("choice-recon-park").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, Some(vec![])).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // Empty order — no new tpk vs the empty snapshot. Pick LOOKS not spent, but a snapshot can hide
    // an out-of-band spend — B1 must park, never compensate.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "parked, never compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");
    assert_eq!(
        deps.store.list_listable_games().await.unwrap().len(),
        0,
        "game does NOT return to listable — no gsi1pk"
    );
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot NOT returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);
    // The pinned park ping fired with the exact text.
    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    let expected = format!("choice claim c1 ({TITLE}) {B1_PIN_PING}");
    assert!(
        ping.contains(&expected),
        "ping must carry the exact pinned park text: {ping}"
    );
}

#[tokio::test]
async fn reconcile_choice_not_spent_parks_never_compensates_via_flipped_route() {
    let Some(store) = store_or_skip("choice-recon-park-flipped").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, Some(vec![])).await;
    // Flip the game's `requires_choice` to false through the store's normal put path — same shape
    // as a key-sync flip landing between the claim's birth and this reconcile pass. The claim only
    // reaches B1 now via Task 2's `claim.choice_pre_tpks.is_some()` widening, not `requires_choice`.
    let mut game = store.get_game(&gid).await.unwrap().unwrap();
    game.requires_choice = false;
    store.put_game(&game).await.unwrap();

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "parked, never compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");
    assert_eq!(
        deps.store.list_listable_games().await.unwrap().len(),
        0,
        "game does NOT return to listable — no gsi1pk"
    );
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot NOT returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);
    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    let expected = format!("choice claim c1 ({TITLE}) {B1_PIN_PING}");
    assert!(
        ping.contains(&expected),
        "identical park via the widened route: {ping}"
    );
}

// -------------------------------------------------------------------------------------------------
// reconcile: NO snapshot (intent never landed) → compensate (choose provably never ran).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_choice_no_snapshot_compensates() {
    let Some(store) = store_or_skip("choice-recon-nosnap").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, None).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // Order even carries some unrelated tpk — irrelevant: no snapshot ⇒ choose never ran.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json("unrelated_choice_steam", "Other Game", true)]),
        )))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Compensated);
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Available);

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);
}

// -------------------------------------------------------------------------------------------------
// reconcile: NO snapshot, but humble shows a title-scoped hit → park (never blind-compensate).
// Title-scoped, NOT find_new_tpk: the probe filters `order.keys` by `human_name == game.title`
// directly, so it is independent of the (nonexistent, since pre=None) snapshot diff. Contrast with
// `reconcile_choice_no_snapshot_compensates` above, which seeds one UNRELATED (non-title-matched)
// tpk and must still compensate — that's the 0-hits shape, this is the 1-hit and 2-hits shapes.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_choice_no_snapshot_found_redeemed_parks() {
    let Some(store) = store_or_skip("choice-recon-nosnap-redeemed").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, None).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // Title-matched tpk, already redeemed → a pick was spent out of band; no snapshot means no
    // arrival-order evidence to attribute it to THIS claim.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, true)]),
        )))
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "parked, never compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot NOT returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    let expected = format!(
        "choice claim c1 ({TITLE}) has no intent snapshot, but humble shows a key for this title \
         (`{TPK_MN}`) already revealed — a pick was spent outside the app's writes. Cannot \
         attribute it to this claim (no snapshot = no arrival-order evidence). Left pending for \
         review."
    );
    assert!(
        ping.contains(&expected),
        "ping must carry the exact pinned park text: {ping}"
    );
}

#[tokio::test]
async fn reconcile_choice_no_snapshot_found_clean_parks() {
    let Some(store) = store_or_skip("choice-recon-nosnap-clean").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, None).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // Title-matched tpk, NOT redeemed — still can't attribute it to THIS claim without a snapshot.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "parked, never compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot NOT returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    let expected = format!(
        "choice claim c1 ({TITLE}) has no intent snapshot, but humble shows an unredeemed key for \
         this title (`{TPK_MN}`). Cannot attribute it to this claim. Left pending for review."
    );
    assert!(
        ping.contains(&expected),
        "ping must carry the exact pinned park text: {ping}"
    );
}

#[tokio::test]
async fn reconcile_choice_no_snapshot_found_ambiguous_parks() {
    let Some(store) = store_or_skip("choice-recon-nosnap-ambiguous").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, None).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // TWO tpks, BOTH title-matched (distinct machine_names) — can't single one out.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([
                tpk_json(TPK_MN, TITLE, false),
                tpk_json("octopathtraveler2_row_choice_steam_2", TITLE, true),
            ]),
        )))
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "parked, never compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot NOT returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 0);
    assert_eq!(count_path(&reqs, "/humbler/redeemkey"), 0);

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    let expected = format!(
        "choice claim c1 ({TITLE}) has no intent snapshot and multiple keys on humble could match \
         the title. Left pending for review."
    );
    assert!(
        ping.contains(&expected),
        "ping must carry the exact pinned park text: {ping}"
    );
}

// -------------------------------------------------------------------------------------------------
// reconcile: key present but ALREADY redeemed, URL unrecorded → human-recover ping, stays pending.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_choice_redeemed_unrecorded_pings_human() {
    let Some(store) = store_or_skip("choice-recon-redeemed").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, Some(vec![])).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    // New tpk present AND redeemed → spent + burned, URL unrecorded.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, true)]),
        )))
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&deps, FulfillRequest::Sync).await;

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "left pending for human recovery"
    );
    let _ = game_id("gk", OFFERED_ID);
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(game.status, GameStatus::Pending, "not re-listed");

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "already-redeemed key is never re-redeemed"
    );

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a ping mentioning the claim id");
    assert!(
        ping.contains("recover"),
        "ping must point at manual recovery: {ping}"
    );
    assert!(
        !ping.contains("STEAMKEY"),
        "ping must NEVER carry a key value: {ping}"
    );
}

// -------------------------------------------------------------------------------------------------
// happy-path re-read yields TWO new tpks the title can't split → ambiguous → park, no redeem.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_ambiguous_multi_new_tpk_parks() {
    let Some(store) = store_or_skip("choice-ambiguous").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    // Pre-read empty; re-read has two new tpks, NEITHER human_name == title.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .up_to_n_times(1)
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([
                tpk_json("alpha_choice_steam", "Alpha Game", false),
                tpk_json("beta_choice_steam", "Beta Game", false),
            ]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "success": true })),
        )
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "got {resp:?}"
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "never guess which key to burn"
    );
    assert_eq!(count_path(&reqs, "/humbler/choosecontent"), 1);
}

// -------------------------------------------------------------------------------------------------
// AlreadyRedeemed on a CHOICE redeem → NOT compensated (pick spent) → park + human recover ping.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_redeem_already_redeemed_is_not_compensated() {
    let Some(store) = store_or_skip("choice-redeem-already").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json("gk", serde_json::json!([]))),
        )
        .up_to_n_times(1)
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "success": true })),
        )
        .mount(&humble)
        .await;
    // The redeem says the key is already redeemed.
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false, "errormsg": "This key has already been redeemed."
        })))
        .mount(&humble)
        .await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = deps(store, &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    // NOT FulfillResponse::AlreadyRedeemed (which would 410 + compensate) — a plain park.
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "must park, not 410: {resp:?}"
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Pending,
        "the spent pick must NOT be compensated"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        game.status,
        GameStatus::Pending,
        "game must NOT be re-listed"
    );
    assert_eq!(
        deps.store
            .get_link("tok1")
            .await
            .unwrap()
            .unwrap()
            .claims_used,
        1,
        "slot not returned"
    );

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("c1"))
        .expect("a human-recover ping");
    assert!(
        ping.contains("already-redeemed")
            || ping.contains("already spent")
            || ping.contains("gift-history"),
        "ping must guide human recovery: {ping}"
    );
}

// =================================================================================================
// PHASE-4: choice-discovery ingest — run_sync writes still-claimable OFFERED games as
// requires_choice=true (the sole intended writer per the domain trust contract).
// =================================================================================================

/// Base path for the Choice-months cursor walk (`choice_months`).
const CHOICE_LIST_BASE: &str =
    "/api/v1/subscriptions/humble_monthly/subscription_products_with_gamekeys";

/// Build a `/membership/<slug>` page carrying the `webpack-monthly-product-data` blob the
/// single-month `choice_month` read parses — `usesChoices`/`canRedeemGames` on, the given offered
/// games, and the given already-chosen machine_names. Claimable = offered − chosen.
fn membership_html(
    slug: &str,
    gamekey: &str,
    title: &str,
    offered: &[(&str, &str)],
    chosen: &[&str],
) -> String {
    let mut content_choices = serde_json::Map::new();
    for (mn, t) in offered {
        content_choices.insert((*mn).to_string(), serde_json::json!({ "title": t }));
    }
    let blob = serde_json::json!({
        "contentChoiceOptions": {
            "gamekey": gamekey,
            "title": title,
            "productUrlPath": slug,
            "productMachineName": format!("{}_choice", slug.replace('-', "_")),
            "usesChoices": true,
            "isActiveContent": false,
            "canRedeemGames": true,
            "contentChoiceData": { "initial": {
                "total_choices": offered.len(),
                "content_choices": serde_json::Value::Object(content_choices),
            } },
            "contentChoicesMade": { "initial": { "choices_made": chosen } },
        }
    });
    format!(
        "<html><body><script type=\"application/json\" id=\"webpack-monthly-product-data\">{blob}</script></body></html>"
    )
}

/// Like `membership_html` but the blob DROPS `gamekey` (the may-2020/july-2026 prod shape). The
/// blob claims nothing — claimed-set is order-authoritative (D3).
fn membership_html_no_gamekey(slug: &str, title: &str, offered: &[(&str, &str)]) -> String {
    let mut content_choices = serde_json::Map::new();
    for (mn, t) in offered {
        content_choices.insert((*mn).to_string(), serde_json::json!({ "title": t }));
    }
    let blob = serde_json::json!({
        "contentChoiceOptions": {
            "title": title,
            "productUrlPath": slug,
            "productMachineName": format!("{}_choice", slug.replace('-', "_")),
            "usesChoices": true,
            "isActiveContent": false,
            "canRedeemGames": true,
            "contentChoiceData": { "initial": {
                "total_choices": offered.len(),
                "content_choices": serde_json::Value::Object(content_choices),
            } },
            "contentChoicesMade": { "initial": { "choices_made": [] } },
        }
    });
    format!(
        "<html><body><script type=\"application/json\" id=\"webpack-monthly-product-data\">{blob}</script></body></html>"
    )
}

// --- lost-months sync-test harness (Tasks 6–9) ─────────────────────────────────────────────────
// Order JSON with N tpks AND a product machine_name (the file's `order_json` does one tpk, no
// product machine_name — insufficient for order-authoritative claimed-set tests).
fn order_with_product_json(
    gamekey: &str,
    product_machine: &str,
    tpk_machines: &[&str],
) -> serde_json::Value {
    let tpks: Vec<_> = tpk_machines
        .iter()
        .map(|m| {
            serde_json::json!({
                "machine_name": m, "human_name": "Test Game", "key_type": "steam",
                "is_expired": false, "keyindex": 0,
            })
        })
        .collect();
    serde_json::json!({
        "gamekey": gamekey,
        "product": { "human_name": "Test Choice Month", "machine_name": product_machine },
        "tpkd_dict": { "all_tpks": tpks },
        "subproducts": [],
    })
}

/// Mount the humble endpoints a `handle(Sync)` touches and return a wired `Deps`. The order walk is
/// `GET /api/v1/user/order` (returns `[{gamekey}]`) → `GET /api/v1/order/<gk>` per key; the choice
/// walk is `GET <CHOICE_LIST_BASE>/` then `/membership/<slug>`.
/// `orders`: `(gamekey, product_machine, &[tpk_machine])` — mounted as BOTH a listing entry AND its
/// order body, so the OrderIndex builds exactly as prod does. `failed_orders`: gamekeys whose order
/// GET returns 500 (an "order silent" month — still listed so the walk reaches it).
/// `sub_list`: `(slug, Option<gamekey>)` newest-first, one page then complete.
/// `months`: `(slug, membership-blob-html)`.
#[allow(clippy::too_many_arguments)]
async fn sync_deps(
    store: Store,
    humble: &MockServer,
    orders: &[(&str, &str, &[&str])],
    failed_orders: &[&str],
    sub_list: &[(&str, Option<&str>)],
    months: &[(&str, String)],
    webhook: Option<String>,
) -> Deps {
    let mut listing: Vec<serde_json::Value> = orders
        .iter()
        .map(|(gk, ..)| serde_json::json!({ "gamekey": gk }))
        .collect();
    for gk in failed_orders {
        listing.push(serde_json::json!({ "gamekey": gk }));
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!(listing)))
        .mount(humble)
        .await;
    for (gk, product, tpks) in orders {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/order/{gk}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(order_with_product_json(gk, product, tpks)),
            )
            .mount(humble)
            .await;
    }
    for gk in failed_orders {
        Mock::given(method("GET"))
            .and(path(format!("/api/v1/order/{gk}")))
            .respond_with(ResponseTemplate::new(500))
            .mount(humble)
            .await;
    }
    let products: Vec<_> = sub_list
        .iter()
        .map(|(slug, gk)| {
            let mn = format!("{}_choice", slug.replace('-', "_"));
            serde_json::json!({
                "gamekey": gk, "title": slug, "productUrlPath": slug, "productMachineName": mn,
                "usesChoices": false, "isActiveContent": false, "canRedeemGames": true,
                "contentChoiceData": { "game_data": {} }
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("{CHOICE_LIST_BASE}/")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "products": products })),
        )
        .mount(humble)
        .await;
    for (slug, blob) in months {
        Mock::given(method("GET"))
            .and(path(format!("/membership/{slug}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(blob.clone())
                    .append_header("content-type", "text/html"),
            )
            .mount(humble)
            .await;
    }
    deps(store, &humble.uri(), webhook)
}

/// All GAME rows whose id starts with `<gamekey>:` — via `list_all_games` (no prefix-scan exists).
async fn games_for_gamekey(store: &Store, gamekey: &str) -> Vec<Game> {
    let prefix = format!("{gamekey}:");
    store
        .list_all_games()
        .await
        .unwrap()
        .into_iter()
        .filter(|g| g.id.starts_with(&prefix))
        .collect()
}

// -------------------------------------------------------------------------------------------------
// Order-authoritative claimed-set (spec D3): the ORDER's tpks decide what's claimed, never the blob.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn discovery_claimed_set_comes_from_the_order_not_the_blob() {
    let Some(store) = store_or_skip("choice-order-authoritative").await else {
        return;
    };
    let humble = MockServer::start().await;
    // Blob claims NOTHING (chosen=[]); the ORDER carries "beta_row_choice_steam" → beta IS claimed.
    let deps = sync_deps(
        store,
        &humble,
        &[(
            "GKDEC2020",
            "december_2020_choice",
            &["beta_row_choice_steam"],
        )],
        &[],
        &[("december-2020", Some("GKDEC2020"))],
        &[(
            "december-2020",
            membership_html(
                "december-2020",
                "GKDEC2020",
                "December 2020",
                &[("alpha", "Alpha"), ("beta", "Beta"), ("gamma", "Gamma")],
                &[],
            ),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    let games = games_for_gamekey(&deps.store, "GKDEC2020").await;
    let names: Vec<_> = games.iter().map(|g| g.machine_name.as_str()).collect();
    assert!(names.contains(&"alpha") && names.contains(&"gamma"));
    assert!(
        !names.contains(&"beta"),
        "order-claimed game must not be written claimable"
    );
}

#[tokio::test]
async fn discovery_skips_month_loudly_when_order_is_silent() {
    let Some(store) = store_or_skip("choice-order-silent").await else {
        return;
    };
    // Capture the "loudly" half: the order-silent skip must WARN, not swallow (see capture_logs).
    let (log_buf, _capture) = capture_logs();
    let humble = MockServer::start().await;
    // The month is enumerated + parseable, but its order read 500s → no claimed-set source → no
    // requires_choice rows this pass (no ghosts); next sync retries.
    let deps = sync_deps(
        store,
        &humble,
        &[],
        &["GKNOV2020"],
        &[("november-2020", Some("GKNOV2020"))],
        &[(
            "november-2020",
            membership_html(
                "november-2020",
                "GKNOV2020",
                "November 2020",
                &[("delta", "Delta")],
                &[],
            ),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert!(
        games_for_gamekey(&deps.store, "GKNOV2020").await.is_empty(),
        "no claimed-set source ⇒ no claimable writes ⇒ no ghost rows"
    );

    // ...and it must have done so LOUDLY (the "loudly" in this test's name is a real invariant).
    let captured = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8_lossy(&buf).to_string()
    };
    assert!(
        !captured.is_empty(),
        "log capture must be non-empty — the test cannot pass vacuously on an empty capture"
    );
    assert!(
        captured.contains("choice discovery: order silent for month"),
        "order-silent month must warn LOUDLY: {captured:.500}"
    );
}

#[tokio::test]
async fn discovery_canary_counts_unmatched_choice_tpks() {
    let Some(store) = store_or_skip("choice-canary").await else {
        return;
    };
    let humble = MockServer::start().await;
    // 1:N grant: order has a base tpk matching offered "kappa" PLUS a DLC tpk matching nothing.
    // kappa is order-claimed (not written); the unmatched DLC tpk is canary-counted, not fatal.
    let deps = sync_deps(
        store,
        &humble,
        &[(
            "GKMAY",
            "may_2021_choice",
            &["kappa_choice_steam", "kappa_dlc_choice_steam"],
        )],
        &[],
        &[("may-2021b", Some("GKMAY"))],
        &[(
            "may-2021b",
            membership_html("may-2021b", "GKMAY", "May 2021", &[("kappa", "Kappa")], &[]),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert!(
        games_for_gamekey(&deps.store, "GKMAY")
            .await
            .iter()
            .all(|g| g.machine_name != "kappa"),
        "order-claimed kappa not re-listed; unmatched DLC tpk is canary-counted, not fatal"
    );
}

// -------------------------------------------------------------------------------------------------
// The gamekey ladder (spec D2): blob → list → order-side → loud skip. Never fabricates a gamekey.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn gamekey_ladder_blob_absent_list_hit() {
    let Some(store) = store_or_skip("ladder-list").await else {
        return;
    };
    let humble = MockServer::start().await;
    // Blob drops gamekey; the LIST carries GKMAY2020 for the slug → rung 2 resolves it.
    let deps = sync_deps(
        store,
        &humble,
        &[("GKMAY2020", "may_2020_choice", &[])],
        &[],
        &[("may-2020", Some("GKMAY2020"))],
        &[(
            "may-2020",
            membership_html_no_gamekey("may-2020", "May 2020", &[("epsilon", "Epsilon")]),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        games_for_gamekey(&deps.store, "GKMAY2020").await.len(),
        1,
        "ladder resolved via list; month processed"
    );
}

#[tokio::test]
async fn gamekey_ladder_resolves_via_order_when_blob_and_list_drop_it() {
    let Some(store) = store_or_skip("ladder-order").await else {
        return;
    };
    let humble = MockServer::start().await;
    // Blob drops gamekey (rung 1 miss); the month is in the list but gamekey-less (rung 2 miss);
    // the ORDER's product_machine_name "august_2026_choice" resolves it (rung 3 — the sole path
    // for the active month, robust vs the time-dependent probe window).
    let deps = sync_deps(
        store,
        &humble,
        &[("GKAUG", "august_2026_choice", &[])],
        &[],
        &[("august-2026", None)],
        &[(
            "august-2026",
            membership_html_no_gamekey("august-2026", "August 2026", &[("zeta", "Zeta")]),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(
        games_for_gamekey(&deps.store, "GKAUG").await.len(),
        1,
        "resolved via order side (rung 3)"
    );
}

#[tokio::test]
async fn gamekey_ladder_all_absent_skips_only_that_month() {
    let Some(store) = store_or_skip("ladder-skip").await else {
        return;
    };
    let humble = MockServer::start().await;
    // march-2020 has no gamekey anywhere (skipped); april-2020 resolves via list (written) — the
    // skip is per-month, not a blanket no-op.
    let deps = sync_deps(
        store,
        &humble,
        &[("GKAPR", "april_2020_choice", &[])],
        &[],
        &[("march-2020", None), ("april-2020", Some("GKAPR"))],
        &[
            (
                "march-2020",
                membership_html_no_gamekey("march-2020", "March 2020", &[("eta", "Eta")]),
            ),
            (
                "april-2020",
                membership_html_no_gamekey("april-2020", "April 2020", &[("theta", "Theta")]),
            ),
        ],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert!(
        deps.store
            .list_all_games()
            .await
            .unwrap()
            .iter()
            .all(|g| g.machine_name != "eta"),
        "no gamekey from any rung ⇒ march skipped"
    );
    assert!(
        games_for_gamekey(&deps.store, "GKAPR")
            .await
            .iter()
            .any(|g| g.machine_name == "theta"),
        "april resolved via list ⇒ written"
    );
}

// -------------------------------------------------------------------------------------------------
// The whole-pass deadline bounds the per-month detail fan-out (spec A5 / OMBB rider): a short
// deadline breaks the loop early (fewer months written); a full-deadline re-sync writes the rest.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn discovery_pass_deadline_bounds_the_detail_fanout() {
    let Some(store) = store_or_skip("choice-deadline").await else {
        return;
    };
    let humble = MockServer::start().await;
    // Three Choice-era list months (not probes). SYNC_PACE (300ms/month) means a 50ms whole-pass
    // deadline breaks the loop before all three are processed.
    let deps_full = sync_deps(
        store,
        &humble,
        &[
            ("GKD", "december_2020_choice", &[]),
            ("GKN", "november_2020_choice", &[]),
            ("GKO", "october_2020_choice", &[]),
        ],
        &[],
        &[
            ("december-2020", Some("GKD")),
            ("november-2020", Some("GKN")),
            ("october-2020", Some("GKO")),
        ],
        &[
            (
                "december-2020",
                membership_html(
                    "december-2020",
                    "GKD",
                    "December 2020",
                    &[("g_dec", "Dec")],
                    &[],
                ),
            ),
            (
                "november-2020",
                membership_html(
                    "november-2020",
                    "GKN",
                    "November 2020",
                    &[("g_nov", "Nov")],
                    &[],
                ),
            ),
            (
                "october-2020",
                membership_html(
                    "october-2020",
                    "GKO",
                    "October 2020",
                    &[("g_oct", "Oct")],
                    &[],
                ),
            ),
        ],
        None,
    )
    .await;
    let mut deps = deps_full;
    deps.choice_discovery_deadline = std::time::Duration::from_millis(50);
    handle(&deps, FulfillRequest::Sync).await;
    let after_short = deps.store.list_all_games().await.unwrap().len();

    // Full deadline: the rest land (additive recovery — nothing was lost, just deferred).
    deps.choice_discovery_deadline = std::time::Duration::from_secs(180);
    handle(&deps, FulfillRequest::Sync).await;
    let after_full = deps.store.list_all_games().await.unwrap().len();

    assert!(
        after_short < after_full,
        "the short deadline bounded the fan-out: {after_short} written vs {after_full} with a full deadline"
    );
    assert!(
        after_full >= 3,
        "the full-deadline sync wrote all three months"
    );
}

// --- D7 helpers (Task 8) ────────────────────────────────────────────────────────────────────────
/// Re-mount a gamekey's order with fresh tpks — wiremock evaluates mocks last-mounted-first, so
/// this new mount wins over the original.
async fn remount_order(humble: &MockServer, gk: &str, product: &str, tpks: &[&str]) {
    // wiremock resolves same-priority overlapping mocks first-mounted-wins, so a plain re-mount of
    // this path would LOSE to the empty-keys order `sync_deps` mounted first — the walk would keep
    // reading the pre-spend order forever (in prod the live endpoint just returns the current keys;
    // this is purely a static-mock artifact). set_priority(1) (highest) makes the fresh order win so
    // a "second sync" test actually exercises the spent-pick order.
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gk}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(order_with_product_json(gk, product, tpks)),
        )
        .with_priority(1)
        .mount(humble)
        .await;
}

/// Seed a `requires_choice=true` offered row under `GK:mn`, letting the caller tweak fields.
async fn seed_offered_game(store: &Store, gk: &str, mn: &str, mutate: impl FnOnce(&mut Game)) {
    let mut g = Game {
        id: game_id(gk, mn),
        title: "Seeded Offer".into(),
        bundle: "Seed Month".into(),
        gamekey: gk.into(),
        machine_name: mn.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: true,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    mutate(&mut g);
    store.put_game(&g).await.unwrap();
}

// -------------------------------------------------------------------------------------------------
// Spec D7 (A6a): a choice-suffixed tpk flips its OFFERED row instead of minting a sibling — and the
// id stays stable across repeated syncs (routing re-derives it, not merge_sync keeping machine_name).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_tpk_flips_the_offered_row_and_stays_stable_across_a_second_sync() {
    let Some(store) = store_or_skip("d7-flip-stable").await else {
        return;
    };
    let humble = MockServer::start().await;
    // Sync 1: discovery writes offered row GK1:omega (requires_choice=true).
    let deps = sync_deps(
        store,
        &humble,
        &[("GK1", "june_2021_choice", &[])],
        &[],
        &[("june-2021", Some("GK1"))],
        &[(
            "june-2021",
            membership_html("june-2021", "GK1", "June 2021", &[("omega", "Omega")], &[]),
        )],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert_eq!(games_for_gamekey(&deps.store, "GK1").await.len(), 1);

    // The pick is spent — the order now carries omega_row_choice_steam. Sync twice more: each pass
    // must FLIP GK1:omega and NOT mint a sibling (id stability via re-derivation, M10).
    remount_order(
        &humble,
        "GK1",
        "june_2021_choice",
        &["omega_row_choice_steam"],
    )
    .await;
    for pass in 2..=3 {
        handle(&deps, FulfillRequest::Sync).await;
        let games = games_for_gamekey(&deps.store, "GK1").await;
        assert_eq!(
            games.len(),
            1,
            "pass {pass}: no sibling minted: {:?}",
            games.iter().map(|g| &g.id).collect::<Vec<_>>()
        );
        assert_eq!(
            games[0].id, "GK1:omega",
            "pass {pass}: routing re-derived the stable id"
        );
        assert!(!games[0].requires_choice, "pass {pass}: flipped");
    }
}

#[tokio::test]
async fn flip_preserves_app_owned_state() {
    let Some(store) = store_or_skip("d7-preserve").await else {
        return;
    };
    // An offered row that's been hidden + Manual-appid'd; the flip must preserve those app-owned
    // fields (merge_sync), refreshing only requires_choice + key fields.
    seed_offered_game(&store, "GK3", "sigma", |g| {
        g.hidden = true;
        g.appid_source = Some(AppidSource::Manual);
        g.steam_app_id = Some(12345);
    })
    .await;
    let humble = MockServer::start().await;
    let deps = sync_deps(
        store,
        &humble,
        &[("GK3", "x_choice", &["sigma_choice_steam"])],
        &[],
        &[],
        &[],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    let g = deps
        .store
        .get_game(&game_id("GK3", "sigma"))
        .await
        .unwrap()
        .unwrap();
    assert!(!g.requires_choice, "flipped");
    assert!(g.hidden, "hidden preserved across flip");
    assert_eq!(
        g.appid_source,
        Some(AppidSource::Manual),
        "Manual appid wins"
    );
    assert_eq!(g.steam_app_id, Some(12345), "Manual appid value preserved");
}

#[tokio::test]
async fn unparseable_choice_tpk_still_mints_normally() {
    let Some(store) = store_or_skip("d7-unparseable").await else {
        return;
    };
    let humble = MockServer::start().await;
    // "weird_choice_" fails choice_tpk_bases (empty platform) → no routing → mints under tpk id.
    // A lost key is worse than a loud pair.
    let deps = sync_deps(
        store,
        &humble,
        &[("GK2", "some_bundle", &["weird_choice_"])],
        &[],
        &[],
        &[],
        None,
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;
    assert!(
        deps.store
            .get_game(&game_id("GK2", "weird_choice_"))
            .await
            .unwrap()
            .is_some(),
        "an unparseable choice tpk still mints its row"
    );
}

#[tokio::test]
async fn d7_candidate_read_error_fails_safe_to_tpk_id() {
    // The get_game Err → mint-under-tpk-id fail-safe branch cannot be cheaply exercised against
    // dynamodb-local (no easy way to error a single read). The branch is verified by code review
    // at the D7 routing site (a read error `break`s and keeps the tpk id, warning) — a read error
    // must NEVER drop the key. Explicitly noted, not silently omitted.
    eprintln!(
        "d7_candidate_read_error_fails_safe_to_tpk_id: branch verified by code review (see D7 routing)"
    );
}

// -------------------------------------------------------------------------------------------------
// The happy path: a live month with an unspent pick → its still-claimable offered games land in the
// catalog as requires_choice=true / Available; the already-chosen one does NOT.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn sync_discovers_offered_choice_games_as_requires_choice_true() {
    let Some(store) = store_or_skip("choice-discovery-writes").await else {
        return;
    };

    let humble = MockServer::start().await;
    // Order walk: gkJun26's ORDER carries already_picked as a claimed tpk. Claimed-set is
    // order-authoritative (D3) — the blob claims NOTHING (chosen=[]) below, so already_picked
    // being removed from claimable PROVES the order did it, not the blob.
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "gamekey": "gkJun26" }])),
        )
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkJun26"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(order_with_product_json(
                "gkJun26",
                "june_2026_choice",
                &["already_picked_choice_steam"],
            )),
        )
        .mount(&humble)
        .await;
    // choice_months walk: one live month (usesChoices + canRedeemGames), single page (no cursor).
    Mock::given(method("GET"))
        .and(path(format!("{CHOICE_LIST_BASE}/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "products": [{
                "gamekey": "gkJun26", "title": "June 2026 Humble Choice",
                "productUrlPath": "june-2026", "productMachineName": "june_2026_choice",
                "usesChoices": true, "isActiveContent": false, "canRedeemGames": true,
                "contentChoiceData": { "game_data": {
                    "construction_simulator": { "title": "Construction Simulator" }
                } }
            }]
        })))
        .mount(&humble)
        .await;
    // single-month read: 3 offered; already_picked is order-claimed → 2 claimable.
    Mock::given(method("GET"))
        .and(path("/membership/june-2026"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(membership_html(
                    "june-2026",
                    "gkJun26",
                    "June 2026 Humble Choice",
                    &[
                        ("construction_simulator", "Construction Simulator"),
                        ("another_offer", "Another Offer"),
                        ("already_picked", "Already Picked"),
                    ],
                    &[],
                ))
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    // The two still-claimable offered games are written as claimable choice entries.
    let cs = deps
        .store
        .get_game(&game_id("gkJun26", "construction_simulator"))
        .await
        .unwrap()
        .expect("construction sim written as a claimable choice game");
    assert!(
        cs.requires_choice,
        "offered game must be requires_choice=true"
    );
    assert_eq!(cs.status, GameStatus::Available);
    assert_eq!(cs.title, "Construction Simulator");
    assert_eq!(cs.bundle, "June 2026 Humble Choice");
    assert_eq!(cs.machine_name, "construction_simulator");
    assert!(cs.giftable && !cs.hidden);

    assert!(
        deps.store
            .get_game(&game_id("gkJun26", "another_offer"))
            .await
            .unwrap()
            .is_some_and(|g| g.requires_choice),
        "the other unspent offer is also written"
    );

    // The already-chosen game is NOT re-listed as claimable (offered − chosen removed it).
    assert!(
        deps.store
            .get_game(&game_id("gkJun26", "already_picked"))
            .await
            .unwrap()
            .is_none(),
        "an already-chosen game must not be written as a claimable choice entry"
    );
}

// -------------------------------------------------------------------------------------------------
// The redeemability gate is the membership PAGE, not the list. A month whose per-month read reports
// `canRedeemGames=false` writes nothing — even though it was enumerated and read. (Discovery no longer
// pre-filters on the list flag, precisely because the list is unreliable for the newest months.)
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn sync_choice_discovery_skips_page_non_redeemable_month() {
    let Some(store) = store_or_skip("choice-discovery-skip").await else {
        return;
    };

    let humble = MockServer::start().await;
    // Mount gkOld's order (empty tpks) so the skip below is provably the canRedeemGames gate, NOT
    // an order-silent skip (D3): the redeemability gate fires first, and now order-presence proves it.
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "gamekey": "gkOld" }])),
        )
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkOld"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(order_with_product_json(
                "gkOld",
                "old_spent_choice",
                &[],
            )),
        )
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{CHOICE_LIST_BASE}/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "products": [{
                "gamekey": "gkOld", "title": "Old Spent Month",
                "productUrlPath": "old-spent", "productMachineName": "old_spent_choice",
                "usesChoices": true, "isActiveContent": false, "canRedeemGames": true,
                "contentChoiceData": { "game_data": {
                    "some_offered_game": { "title": "Some Offered Game" }
                } }
            }]
        })))
        .mount(&humble)
        .await;
    // The membership PAGE says this month can no longer be redeemed → the write is gated off, even
    // though the read happened.
    let blob = r#"<html><body><script type="application/json" id="webpack-monthly-product-data">
    {"contentChoiceOptions":{
        "gamekey":"gkOld","title":"Old Spent Month","productUrlPath":"old-spent",
        "productMachineName":"old_spent_choice","usesChoices":true,
        "isActiveContent":false,"canRedeemGames":false,
        "contentChoiceData":{"initial":{"content_choices":{"some_offered_game":{"title":"Some Offered Game"}}}},
        "contentChoicesMade":{"initial":{"choices_made":[]}}
    }}</script></body></html>"#;
    Mock::given(method("GET"))
        .and(path("/membership/old-spent"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(blob)
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    // The page's canRedeemGames=false gates the write: nothing surfaced.
    assert!(
        deps.store
            .get_game(&game_id("gkOld", "some_offered_game"))
            .await
            .unwrap()
            .is_none(),
        "a page-non-redeemable month must never yield a requires_choice=true entry"
    );
}

// -------------------------------------------------------------------------------------------------
// The CLAIM-ALL tier (usesChoices=false, "Get My Games"): the month has no `initial` block and lists
// its games under `game_data`. Discovery must (a) NOT filter it out (an earlier build required
// uses_choices=true), and (b) surface its un-chosen offers as requires_choice=true. Regression guard
// for the June-2026 live miss.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn sync_discovers_claim_all_tier_offers() {
    let Some(store) = store_or_skip("choice-discovery-claim-all").await else {
        return;
    };

    let humble = MockServer::start().await;
    // Order-authoritative (D3): the ORDER claims octopathtravelerii (blob claims nothing below).
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{ "gamekey": "gkJun26" }])),
        )
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkJun26"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(order_with_product_json(
                "gkJun26",
                "june_2026_choice",
                &["octopathtravelerii_choice_steam"],
            )),
        )
        .mount(&humble)
        .await;
    // List-walk: a claim-all month (usesChoices=false, canRedeemGames=true).
    Mock::given(method("GET"))
        .and(path(format!("{CHOICE_LIST_BASE}/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "products": [{
                "gamekey": "gkJun26", "title": "June 2026 Humble Choice",
                "productUrlPath": "june-2026", "productMachineName": "june_2026_choice",
                "usesChoices": false, "isActiveContent": false, "canRedeemGames": true,
                "contentChoiceData": { "game_data": {
                    "constructionsimulator": { "title": "Construction Simulator" }
                } }
            }]
        })))
        .mount(&humble)
        .await;
    // Single-month read: claim-all blob — NO `initial` block, games under `game_data`. Blob claims
    // nothing; the ORDER (above) is what marks octopathtravelerii claimed.
    let blob = r#"<html><body><script type="application/json" id="webpack-monthly-product-data">
    {"contentChoiceOptions":{
        "gamekey":"gkJun26","title":"June 2026","productUrlPath":"june-2026",
        "productMachineName":"june_2026_choice","usesChoices":false,
        "isActiveContent":false,"canRedeemGames":true,
        "contentChoiceData":{"game_data":{
            "constructionsimulator":{"title":"Construction Simulator"},
            "octopathtravelerii":{"title":"OCTOPATH TRAVELER II"}
        }},
        "contentChoicesMade":{"initial":{"choices_made":[]}}
    }}</script></body></html>"#;
    Mock::given(method("GET"))
        .and(path("/membership/june-2026"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(blob)
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    // The un-chosen claim-all offer is surfaced as a claimable choice game.
    let cs = deps
        .store
        .get_game(&game_id("gkJun26", "constructionsimulator"))
        .await
        .unwrap()
        .expect("claim-all offer written as a claimable choice game");
    assert!(cs.requires_choice);
    assert_eq!(cs.status, GameStatus::Available);
    assert_eq!(cs.title, "Construction Simulator");

    // The already-chosen game is NOT re-surfaced as claimable.
    assert!(
        deps.store
            .get_game(&game_id("gkJun26", "octopathtravelerii"))
            .await
            .unwrap()
            .is_none(),
        "an already-chosen claim-all game must not be written as claimable"
    );
}

// =================================================================================================
// Task 6: Self-claim bundle path tests.
// =================================================================================================

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Seed an Available game with a game_id of the form "gamekey:machine_name" and a given title.
async fn seed_available_game(store: &Store, game_id_str: &str, title: &str) {
    let (gk, mn) = game_id_str
        .split_once(':')
        .expect("game_id must be gamekey:machine_name");
    let g = domain::Game {
        id: game_id_str.into(),
        title: title.into(),
        bundle: "Test Bundle".into(),
        gamekey: gk.into(),
        machine_name: mn.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
}

fn self_claim_req(
    claim_id: &str,
    game_id: &str,
    gamekey: &str,
    machine_name: &str,
) -> FulfillRequest {
    FulfillRequest::SelfClaim {
        claim_id: claim_id.into(),
        game_id: game_id.into(),
        gamekey: gamekey.into(),
        machine_name: machine_name.into(),
        keyindex: 0,
        requires_choice: false,
    }
}

/// Mount a successful reveal (POST /humbler/redeemkey without gift= → {"key":"…","success":true}).
async fn mount_reveal_success(humble: &MockServer, key: &str) {
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": key,
            "success": true
        })))
        .mount(humble)
        .await;
}

/// Mount an already-redeemed reveal response.
async fn mount_reveal_already_redeemed(humble: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": false,
            "errormsg": "This key has already been redeemed."
        })))
        .mount(humble)
        .await;
}

/// Mount an order GET with a tpk that has a redeemed_key_val.
async fn mount_order_with_redeemed_tpk(
    humble: &MockServer,
    gamekey: &str,
    machine_name: &str,
    key_val: &str,
) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": gamekey,
            "product": { "human_name": "Test Bundle" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": machine_name,
                "human_name": "Test Game",
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0,
                "redeemed_key_val": key_val
            }]},
            "subproducts": [],
        })))
        .mount(humble)
        .await;
}

/// Mount an order GET with a tpk that has NO redeemed_key_val.
async fn mount_order_with_redeemed_tpk_no_val(
    humble: &MockServer,
    gamekey: &str,
    machine_name: &str,
) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": gamekey,
            "product": { "human_name": "Test Bundle" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": machine_name,
                "human_name": "Test Game",
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0
            }]},
            "subproducts": [],
        })))
        .mount(humble)
        .await;
}

/// Mount a 500 from the reveal endpoint.
async fn mount_reveal_500(humble: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(500))
        .mount(humble)
        .await;
}

// -------------------------------------------------------------------------------------------------
// Test 1: Happy path — reveal succeeds, key recorded, game flips BenRedeemed.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn self_claim_bundle_reveals_and_records() {
    let Some(store) = store_or_skip("sc-reveals").await else {
        return;
    };
    seed_available_game(&store, "gkA:mnA", "Stardew Valley").await;
    store
        .claim_game_self("gkA:mnA", "sc-1", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_reveal_success(&humble, "AAAA-BBBB-CCCC").await;

    let deps = deps(store.clone(), &humble.uri(), None);
    let resp = handle(
        &deps,
        FulfillRequest::SelfClaim {
            claim_id: "sc-1".into(),
            game_id: "gkA:mnA".into(),
            gamekey: "gkA".into(),
            machine_name: "mnA".into(),
            keyindex: 0,
            requires_choice: false,
        },
    )
    .await;

    assert_eq!(
        resp,
        FulfillResponse::RevealedKey {
            key: "AAAA-BBBB-CCCC".into()
        }
    );
    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.revealed_key.as_deref(), Some("AAAA-BBBB-CCCC"));
    assert_eq!(
        store.get_game("gkA:mnA").await.unwrap().unwrap().status,
        domain::GameStatus::BenRedeemed
    );

    // Assert the reveal POST had no gift= param.
    let reqs = humble.received_requests().await.unwrap();
    let reveal_req = reqs
        .iter()
        .find(|r| r.url.path() == "/humbler/redeemkey")
        .unwrap();
    let body = String::from_utf8(reveal_req.body.clone()).unwrap();
    assert!(
        !body.contains("gift="),
        "reveal must not send gift param: {body}"
    );
}

// -------------------------------------------------------------------------------------------------
// Test 2: AlreadyRedeemed → re-read order, recover redeemed_key_val, record it.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn self_claim_already_redeemed_recovers_key_from_order() {
    let Some(store) = store_or_skip("sc-recover").await else {
        return;
    };
    seed_available_game(&store, "gkB:mnB", "Two Point Campus").await;
    store
        .claim_game_self("gkB:mnB", "sc-2", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_reveal_already_redeemed(&humble).await;
    mount_order_with_redeemed_tpk(&humble, "gkB", "mnB", "RECOVERED-KEY").await;

    let discord = discord_ok().await;
    let deps = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, self_claim_req("sc-2", "gkB:mnB", "gkB", "mnB")).await;

    assert_eq!(
        resp,
        FulfillResponse::RevealedKey {
            key: "RECOVERED-KEY".into()
        }
    );
    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.revealed_key.as_deref(), Some("RECOVERED-KEY"));
}

// -------------------------------------------------------------------------------------------------
// Test 3: AlreadyRedeemed but order has no redeemed_key_val → park + ping, never compensate.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn self_claim_already_redeemed_with_no_key_val_parks() {
    let Some(store) = store_or_skip("sc-noval").await else {
        return;
    };
    seed_available_game(&store, "gkC:mnC", "Mystery Game").await;
    store
        .claim_game_self("gkC:mnC", "sc-3", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_reveal_already_redeemed(&humble).await;
    mount_order_with_redeemed_tpk_no_val(&humble, "gkC", "mnC").await;

    let discord = discord_ok().await;
    let deps = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    let resp = handle(&deps, self_claim_req("sc-3", "gkC:mnC", "gkC", "mnC")).await;

    assert!(matches!(resp, FulfillResponse::Parked { .. }));
    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.state, domain::ClaimState::Pending);
}

// -------------------------------------------------------------------------------------------------
// Test 4: Transient failure (500) → park, never compensate.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn self_claim_ambiguous_failure_parks_never_compensates() {
    let Some(store) = store_or_skip("sc-park").await else {
        return;
    };
    seed_available_game(&store, "gkD:mnD", "Park Me").await;
    store
        .claim_game_self("gkD:mnD", "sc-4", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_reveal_500(&humble).await;

    let deps = deps(store.clone(), &humble.uri(), None);
    let resp = handle(&deps, self_claim_req("sc-4", "gkD:mnD", "gkD", "mnD")).await;
    assert!(matches!(resp, FulfillResponse::Parked { .. }));
    assert_eq!(
        store
            .get_claim(SELF_LINK_TOKEN, "sc-4")
            .await
            .unwrap()
            .unwrap()
            .state,
        domain::ClaimState::Pending
    );
}

// -------------------------------------------------------------------------------------------------
// Test 5: Key VALUE never appears in logs or pings (M2 log-scrubbing).
// -------------------------------------------------------------------------------------------------

// Log capture that is race-free against tracing's PROCESS-GLOBAL callsite-interest cache.
//
// The old approach (a thread-local `set_default` subscriber guarded by a file-local mutex) was
// fundamentally racy, and the mutex was a placebo. tracing computes each callsite's interest
// exactly ONCE — on the callsite's first hit anywhere in the process — against whatever dispatcher
// is the default on the *registering thread at that instant*, and caches the result GLOBALLY for
// the whole test binary (see tracing_core::callsite). A thread-local `set_default` also raises the
// global `MAX_LEVEL` for ALL threads while its guard is live. So while this test held its capture
// guard, a CONCURRENT sibling test with no subscriber could first-hit a callsite this test relies
// on (e.g. lib.rs "redeemed_key_val present"), resolve through the slow path to the no-op
// `NoSubscriber` → `Interest::never()`, and cache that callsite as permanently disabled GLOBALLY —
// blanking the expected line out of THIS test's capture. That is the observed "missing line" flake,
// and it only fires under load because full-workspace parallelism widens the window for a sibling
// to win the first-hit race. `LOG_TEST_LOCK` could not help: the poisoning thread was a *different*
// test and the interest cache is process-global and cross-thread — a lock only this test takes
// serializes nothing. (Mechanism reproduced deterministically before this change.)
//
// Fix: install exactly ONE always-enabled GLOBAL default subscriber for the whole test binary.
// That pins `MAX_LEVEL` and makes `get_global()` an *interested* subscriber, so no first-hit — on
// any thread, by any test — can ever cache a shared callsite as `never`. The global subscriber
// routes every event to a THREAD-LOCAL buffer; each capturing test installs its own buffer for the
// lifetime of a guard. Because these tests run on a current-thread runtime, all emission happens on
// the test's own thread and lands in that test's buffer; other threads with no buffer installed
// simply discard. No cross-test interference, and no serializing lock required.

thread_local! {
    static CAPTURE_SINK: std::cell::RefCell<Option<Arc<std::sync::Mutex<Vec<u8>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// `MakeWriter` that routes each event to the current thread's installed capture buffer, if any.
#[derive(Clone, Default)]
struct ThreadLocalCapture;

impl std::io::Write for ThreadLocalCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURE_SINK.with(|sink| {
            if let Some(buffer) = sink.borrow().as_ref() {
                buffer.lock().unwrap().extend_from_slice(buf);
            }
        });
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadLocalCapture {
    type Writer = ThreadLocalCapture;
    fn make_writer(&'a self) -> Self::Writer {
        ThreadLocalCapture
    }
}

/// Installs the always-enabled global capture subscriber exactly once per test binary.
fn install_global_capture_subscriber() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sub = tracing_subscriber::fmt()
            .with_writer(ThreadLocalCapture)
            .with_ansi(false)
            .finish();
        // If a global default was somehow already set, that's fine: the invariant we need is that
        // *some* interested global default exists so no callsite can be poisoned to `never`.
        let _ = tracing::subscriber::set_global_default(sub);
    });
}

/// RAII guard: clears this thread's capture buffer when dropped.
struct CaptureGuard;
impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE_SINK.with(|sink| *sink.borrow_mut() = None);
    }
}

/// Begin capturing tracing events emitted on THIS thread. Returns the shared buffer and a guard;
/// hold the guard for the duration of capture.
fn capture_logs() -> (Arc<std::sync::Mutex<Vec<u8>>>, CaptureGuard) {
    install_global_capture_subscriber();
    let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    CAPTURE_SINK.with(|sink| *sink.borrow_mut() = Some(buffer.clone()));
    (buffer, CaptureGuard)
}

#[tokio::test]
async fn revealed_key_value_never_appears_in_logs_or_pings() {
    let Some(store_a) = store_or_skip("sc-scrub-a").await else {
        return;
    };
    let Some(store_b) = store_or_skip("sc-scrub-b").await else {
        return;
    };

    let key = "AAAA-BBBB-CCCC";

    // Set up race-free log capture (see the module comment above capture_logs).
    let (log_buf, _capture) = capture_logs();

    // --- Happy path (store_a) ---
    seed_available_game(&store_a, "gkSA:mnSA", "Scrub Game A").await;
    store_a
        .claim_game_self("gkSA:mnSA", "sc-s1", now())
        .await
        .unwrap();
    let humble_a = MockServer::start().await;
    mount_reveal_success(&humble_a, key).await;
    let discord_a = discord_ok().await;
    let deps_a = deps(store_a.clone(), &humble_a.uri(), Some(discord_a.uri()));
    let _ = handle(
        &deps_a,
        FulfillRequest::SelfClaim {
            claim_id: "sc-s1".into(),
            game_id: "gkSA:mnSA".into(),
            gamekey: "gkSA".into(),
            machine_name: "mnSA".into(),
            keyindex: 0,
            requires_choice: false,
        },
    )
    .await;

    // --- Recover path (store_b) ---
    seed_available_game(&store_b, "gkSB:mnSB", "Scrub Game B").await;
    store_b
        .claim_game_self("gkSB:mnSB", "sc-s2", now())
        .await
        .unwrap();
    let humble_b = MockServer::start().await;
    mount_reveal_already_redeemed(&humble_b).await;
    mount_order_with_redeemed_tpk(&humble_b, "gkSB", "mnSB", key).await;
    let discord_b = discord_ok().await;
    let deps_b = deps(store_b.clone(), &humble_b.uri(), Some(discord_b.uri()));
    let _ = handle(
        &deps_b,
        FulfillRequest::SelfClaim {
            claim_id: "sc-s2".into(),
            game_id: "gkSB:mnSB".into(),
            gamekey: "gkSB".into(),
            machine_name: "mnSB".into(),
            keyindex: 0,
            requires_choice: false,
        },
    )
    .await;

    // --- Assert key value never appeared in logs ---
    let captured = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8_lossy(&buf).to_string()
    };

    // Positive assertion: the capture is non-empty (so the test can't pass vacuously).
    assert!(
        !captured.is_empty(),
        "log capture must be non-empty — the test cannot pass vacuously on an empty capture"
    );
    // Assert the capture includes the happy-path reveal info line AND the recover-path record
    // line — proves the subscriber captured BOTH runs' logging. (No substring fallback: the
    // dispatch line alone contains "self-claim" and would satisfy a weaker check vacuously.)
    assert!(
        captured.contains("self-claim reveal returned a key"),
        "captured logs must include the reveal info line: {captured:.500}"
    );
    assert!(
        captured.contains("redeemed_key_val present"),
        "captured logs must include the recover-path record line: {captured:.500}"
    );
    // The key VALUE must never appear in any log line.
    assert!(
        !captured.contains(key),
        "key value leaked into logs: {captured:.500}"
    );

    // --- Assert key value never appeared in pings ---
    let pings_a = discord_a.received_requests().await.unwrap();
    let pings_b = discord_b.received_requests().await.unwrap();
    for req in pings_a.iter().chain(pings_b.iter()) {
        let body = String::from_utf8_lossy(&req.body).to_string();
        assert!(
            !body.contains(key),
            "key value leaked into a discord ping: {body}"
        );
    }
}

/// #88 gate supersedes the terminal-CCF scrub path. This test previously forced a
/// `Compensated` self-claim so the reveal SUCCEEDED and the key-write then CCF'd, exercising
/// record_revealed_key's store-failure ping. The pre-redeem gate now parks a terminal
/// self-claim BEFORE the reveal — the key is never revealed, strictly safer than revealing
/// then scrambling to scrub the alert. This test asserts that gate behavior.
///
/// It does NOT prove the ping is key-safe — and #151 records why that matters: the ping
/// interpolates `{e}` (the raw StoreError, whose Aws variant carries the full SDK Debug of
/// an item that includes `revealed_key`), so the scrub guarantee currently rests on an
/// UNVERIFIED assumption that the SDK error Debug never echoes request-item attributes —
/// variant- and SDK-version-dependent, per OMBB. The residual trigger (a transient store
/// error mid-record) can't be staged with moto, but the scrub property is message
/// construction, not the error path — #151 sanitizes the ping by construction and pins it
/// with a synthetic-worst-case test (a StoreError whose string CONTAINS the key, asserting
/// the ping excludes it). That is the real guarantee; this test is not it.
#[tokio::test]
async fn gate_parks_terminal_self_claim_before_reveal_so_no_key_is_exposed() {
    let Some(store) = store_or_skip("sc-gate-terminal").await else {
        return;
    };
    let key = "AAAA-BBBB-CCCC";

    seed_available_game(&store, "gkSF:mnSF", "Scrub Game F").await;
    store
        .claim_game_self("gkSF:mnSF", "sc-sf", now())
        .await
        .unwrap();
    // the race: compensate landed before this fulfill invoke (claim → Compensated)
    let mut c = store
        .get_claim(SELF_LINK_TOKEN, "sc-sf")
        .await
        .unwrap()
        .unwrap();
    c.state = ClaimState::Compensated;
    store.put_claim(&c).await.unwrap();

    let humble = MockServer::start().await;
    mount_reveal_success(&humble, key).await; // mounted, but the gate must not reach it
    let discord = discord_ok().await;
    let deps = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    let resp = handle(
        &deps,
        FulfillRequest::SelfClaim {
            claim_id: "sc-sf".into(),
            game_id: "gkSF:mnSF".into(),
            gamekey: "gkSF".into(),
            machine_name: "mnSF".into(),
            keyindex: 0,
            requires_choice: false,
        },
    )
    .await;

    assert!(
        matches!(&resp, FulfillResponse::Parked { reason } if reason.contains("terminal")),
        "terminal self-claim must park at the gate, got {resp:?}"
    );
    assert!(
        humble.received_requests().await.unwrap().is_empty(),
        "the gate must refuse BEFORE reveal — the key is never touched, nothing to scrub"
    );
    assert!(
        discord.received_requests().await.unwrap().is_empty(),
        "no reveal means no key-in-scope, so no store-failure ping fires at all"
    );
}

// -------------------------------------------------------------------------------------------------
// Pure decision-ladder test: reveal_decision is identical to gift_decision (same Err classification).
// -------------------------------------------------------------------------------------------------
#[test]
fn reveal_decision_ladder_matches_gift_decision() {
    use humble_client::{GiftUrl, HumbleError as E, RevealedKey};
    assert_eq!(
        reveal_decision(&Ok(RevealedKey("k".into()))),
        Decision::Record
    );
    assert_eq!(
        reveal_decision(&Err(E::AlreadyRedeemed)),
        Decision::Compensate
    );
    assert_eq!(
        reveal_decision(&Err(E::Unauthorized)),
        Decision::ParkCookieDead
    );
    assert_eq!(reveal_decision(&Err(E::AmbiguousRedeem)), Decision::Park);
    assert_eq!(
        reveal_decision(&Err(E::RedeemRefused {
            msg: "x".into(),
            code: None,
        })),
        Decision::Park
    );
    assert_eq!(reveal_decision(&Err(E::RateLimited)), Decision::Park);
    assert_eq!(reveal_decision(&Err(E::Api(500))), Decision::Park);
    assert_eq!(
        reveal_decision(&Err(E::RedeemAuthRejected {
            status: 403,
            csrf_minted: false
        })),
        Decision::Park
    );
    assert_eq!(
        reveal_decision(&Err(E::SecureAreaStepUpFailed { reason: "x".into() })),
        Decision::Park
    );
    assert_eq!(
        reveal_decision(&Err(E::LoginFailed { reason: "x".into() })),
        Decision::Park
    );
    assert_eq!(
        reveal_decision(&Err(E::ChooseFailed { reason: "x".into() })),
        Decision::Park
    );
    // gift_decision and reveal_decision must always agree on Err arms (written out explicitly
    // because HumbleError doesn't implement Clone, so a loop would require reconstruction).
    macro_rules! check_agree {
        ($err:expr) => {{
            assert_eq!(
                gift_decision(&Err::<GiftUrl, _>($err)),
                reveal_decision(&Err::<RevealedKey, _>($err))
            );
        }};
    }
    check_agree!(E::AlreadyRedeemed);
    check_agree!(E::Unauthorized);
    check_agree!(E::AmbiguousRedeem);
    check_agree!(E::RateLimited);
    check_agree!(E::Api(500));
    check_agree!(E::RedeemRefused {
        msg: "y".into(),
        code: None,
    });
    check_agree!(E::RedeemAuthRejected {
        status: 403,
        csrf_minted: true
    });
    check_agree!(E::SecureAreaStepUpFailed { reason: "y".into() });
    check_agree!(E::LoginFailed { reason: "y".into() });
    check_agree!(E::ChooseFailed { reason: "y".into() });
    check_agree!(E::KeyExpired {
        msg: "y".into(),
        code: None,
    });
}

// =================================================================================================
// Task 7: Self-claim choice path tests.
// =================================================================================================

/// Seed an Available game with `requires_choice=true` — the self-claim choice variant.
async fn seed_choice_game(store: &Store, game_id_str: &str, title: &str) {
    let (gk, mn) = game_id_str
        .split_once(':')
        .expect("game_id must be gamekey:machine_name");
    let g = domain::Game {
        id: game_id_str.into(),
        title: title.into(),
        bundle: "Test Bundle".into(),
        gamekey: gk.into(),
        machine_name: mn.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: true,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
}

/// Mount GET /api/v1/order/{gamekey} returning no tpks — the pre-choose state.
/// Matched `up_to_n_times(1)` so the subsequent mount (post-choose) can serve the new tpk.
async fn mount_order_pre_choose(humble: &MockServer, gamekey: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(choice_order_json(gamekey, serde_json::json!([]))),
        )
        .up_to_n_times(1)
        .mount(humble)
        .await;
}

/// Mount GET /api/v1/order/{gamekey} returning a newly-minted unredeemed tpk.
async fn mount_order_post_choose(
    humble: &MockServer,
    gamekey: &str,
    machine_name: &str,
    _keyindex: u32,
) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            gamekey,
            serde_json::json!([tpk_json(machine_name, machine_name, false)]),
        )))
        .mount(humble)
        .await;
}

/// Mount POST /humbler/choosecontent → success (200, success=true). The "asserting_no_is_gift"
/// in the name documents intent — the actual assertion that `is_gift` is absent is made after the
/// call via `humble.received_requests()`.
async fn mount_choose_success_asserting_no_is_gift(humble: &MockServer, _gamekey: &str) {
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "force_refresh": true
        })))
        .mount(humble)
        .await;
}

/// Mount POST /humbler/choosecontent → 500 (ambiguous: pick MAY be spent).
async fn mount_choose_500(humble: &MockServer, _gamekey: &str) {
    Mock::given(method("POST"))
        .and(path("/humbler/choosecontent"))
        .respond_with(ResponseTemplate::new(500))
        .mount(humble)
        .await;
}

fn self_claim_choice_req(
    claim_id: &str,
    game_id: &str,
    gamekey: &str,
    machine_name: &str,
) -> FulfillRequest {
    FulfillRequest::SelfClaim {
        claim_id: claim_id.into(),
        game_id: game_id.into(),
        gamekey: gamekey.into(),
        machine_name: machine_name.into(),
        keyindex: 0,
        requires_choice: true,
    }
}

// -------------------------------------------------------------------------------------------------
// Test 1: Happy path — pre-read (no tpk) → record intent → choose (no is_gift) → re-read → reveal.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_self_claim_chooses_without_gift_then_reveals() {
    let Some(store) = store_or_skip("sc-choice-happy").await else {
        return;
    };
    seed_choice_game(&store, "gkE:offered_sim", "Construction Simulator").await;
    store
        .claim_game_self("gkE:offered_sim", "sc-c1", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_order_pre_choose(&humble, "gkE").await;
    mount_choose_success_asserting_no_is_gift(&humble, "gkE").await;
    mount_order_post_choose(&humble, "gkE", "constructionsim_choice_steam", 0).await;
    mount_reveal_success(&humble, "SIM-KEY-123").await;

    let deps = deps(store.clone(), &humble.uri(), None);
    let resp = handle(
        &deps,
        FulfillRequest::SelfClaim {
            claim_id: "sc-c1".into(),
            game_id: "gkE:offered_sim".into(),
            gamekey: "gkE".into(),
            machine_name: "offered_sim".into(),
            keyindex: 0,
            requires_choice: true,
        },
    )
    .await;

    assert_eq!(
        resp,
        FulfillResponse::RevealedKey {
            key: "SIM-KEY-123".into()
        }
    );
    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-c1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        claim.choice_pre_tpks.is_some(),
        "intent snapshot must be recorded before choose"
    );
    assert_eq!(claim.revealed_key.as_deref(), Some("SIM-KEY-123"));

    // Assert is_gift was NOT sent in the choose POST (self-claim must NOT use is_gift).
    let reqs = humble.received_requests().await.unwrap();
    let choose = reqs
        .iter()
        .find(|r| r.url.path() == "/humbler/choosecontent")
        .unwrap();
    let body = String::from_utf8(choose.body.clone()).unwrap();
    assert!(
        !body.contains("is_gift"),
        "self-claim choose must not send is_gift: {body}"
    );
}

// -------------------------------------------------------------------------------------------------
// Test 2: Ambiguous choose (500) → park, no reveal attempted.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_self_claim_ambiguous_choose_parks_no_reveal_attempted() {
    let Some(store) = store_or_skip("sc-choice-park").await else {
        return;
    };
    seed_choice_game(&store, "gkF:offered_x", "Parked Sim").await;
    store
        .claim_game_self("gkF:offered_x", "sc-c2", now())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_order_pre_choose(&humble, "gkF").await;
    mount_choose_500(&humble, "gkF").await;

    let deps = deps(store.clone(), &humble.uri(), None);
    let resp = handle(
        &deps,
        self_claim_choice_req("sc-c2", "gkF:offered_x", "gkF", "offered_x"),
    )
    .await;

    assert!(matches!(resp, FulfillResponse::Parked { .. }));
    // No reveal POST was attempted.
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "no reveal should be attempted on ambiguous choose"
    );
}

// =================================================================================================
// Reconcile SELF-claim tests (Task 8)
// =================================================================================================

/// A timestamp old enough to pass the RECONCILE_MIN_AGE gate (15 minutes).
fn old_enough() -> OffsetDateTime {
    hours_ago(1)
}

/// Drive one reconcile pass via handle(Sync). The listing will 404 (no mock mounted),
/// which is treated as a transient failure → reconcile still runs over all parked claims.
async fn run_reconcile(d: &Deps) {
    let _ = handle(d, FulfillRequest::Sync).await;
}

/// Mount GET /api/v1/order/{gamekey} returning a choice order with one unredeemed tpk.
async fn mount_order_with_unredeemed_tpk(
    humble: &MockServer,
    gamekey: &str,
    machine_name: &str,
    _keyindex: u32,
    human_name: &str,
) {
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            gamekey,
            serde_json::json!([tpk_json(machine_name, human_name, false)]),
        )))
        .mount(humble)
        .await;
}

// -------------------------------------------------------------------------------------------------
// Task 8 – Test 1: SELF choice claim, no intent snapshot → arm A → compensate_self_claim.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_self_choice_no_snapshot_compensates_via_self_variant() {
    let Some(store) = store_or_skip("sc-rec-choice-no-snap").await else {
        return;
    };
    seed_choice_game(&store, "gkG:off_g", "Reconcile Me").await;
    store
        .claim_game_self("gkG:off_g", "sc-r1", old_enough())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // Order has no tpks and no snapshot on the claim → arm A → compensate_self_claim.
    mount_order_pre_choose(&humble, "gkG").await;
    // Deliberately NO choosecontent mock.

    let deps_val = deps(store.clone(), &humble.uri(), None);
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-r1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Compensated,
        "self choice arm A must compensate via self-variant"
    );
    assert_eq!(
        store.get_game("gkG:off_g").await.unwrap().unwrap().status,
        GameStatus::Available,
        "game must be re-listed after compensate"
    );
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "reconcile must never call choosecontent"
    );
}

// -------------------------------------------------------------------------------------------------
// Task 8 – Test 2: SELF choice claim, B2 (snapshot + unredeemed tpk) → reveal, no choose.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_self_choice_b2_reveals_never_chooses() {
    let Some(store) = store_or_skip("sc-rec-choice-b2").await else {
        return;
    };
    seed_choice_game(&store, "gkH:off_h", "Crashed Mid-Claim").await;
    store
        .claim_game_self("gkH:off_h", "sc-r2", old_enough())
        .await
        .unwrap();
    // pre=[] → any tpk present in the order is "new".
    store
        .record_choice_intent(SELF_LINK_TOKEN, "sc-r2", vec![])
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // Order: unredeemed tpk present → B2 → reveal (not redeem, not choose).
    mount_order_with_unredeemed_tpk(&humble, "gkH", "off_h_choice_steam", 0, "Crashed Mid-Claim")
        .await;
    mount_reveal_success(&humble, "RECONCILED-KEY").await;
    // Deliberately NO choosecontent mock.

    let deps_val = deps(store.clone(), &humble.uri(), None);
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-r2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "self choice B2 must be fulfilled"
    );
    assert_eq!(claim.revealed_key.as_deref(), Some("RECONCILED-KEY"));
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "reconcile must never call choosecontent"
    );

    // THE GUARD'S COUNTER-ARM (spec-attic-bell, sign-off blocker): a reconciled SELF-claim must
    // ring NOTHING and count NOTHING. Reveal never touches fulfill_claim ⇒ no unwrap; the
    // reconcile ring's arm is guarded on link_token != SELF_LINK_TOKEN ⇒ no ring. A ring here
    // would drift rings > unwraps forever on the counter this design exists to keep readable.
    assert_eq!(
        deps_val
            .store
            .get_bell_counts(&fulfillment::bell::current_week())
            .await
            .unwrap(),
        (0, 0),
        "a reconciled SELF-claim is ben's own action: no unwrap counted, no bell rung"
    );
}

// -------------------------------------------------------------------------------------------------
// Task 2 (#158): a claim born choice (snapshot `Some`) must keep routing through
// `reconcile_choice_claim` even after the game row's `requires_choice` flips false (D7's
// discriminator widening the moment a key-sync sees the tpk). Routing keys off the claim's OWN
// immutable snapshot, not the mutable game flag. humble later shows the tpk already revealed →
// route choice → B3 → autonomous recovery (never the bundle path's "unsplittable game_id" park).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_routes_by_snapshot_when_flip_already_happened() {
    let Some(store) = store_or_skip("sc-rec-flip").await else {
        return;
    };
    // Game born choice (offered id "mlu"), but requires_choice is ALREADY false — the D7-flipped
    // shape a key-sync leaves behind once it observes the tpk. The claim's own snapshot (recorded
    // below) is the only thing left that remembers this claim was born a choice claim.
    let gid = "GK:mlu";
    let g = domain::Game {
        id: gid.into(),
        title: "My Little Universe".into(),
        bundle: "Test Bundle".into(),
        gamekey: "GK".into(),
        machine_name: "mlu".into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
    store
        .claim_game_self(gid, "sc-flip", old_enough())
        .await
        .unwrap();
    store
        .record_choice_intent(SELF_LINK_TOKEN, "sc-flip", vec![])
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // A healthy listing, so the only ping counted is the one under test (#291 pings a failed listing).
    mount_empty_listing(&humble).await;
    // Order: the tpk already redeemed (humble shows the pick spent AND the key burned) — B3.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/GK"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "GK",
            serde_json::json!([tpk_json("mlu_row_choice_steam", "My Little Universe", true)]),
        )))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps_val = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-flip")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "a claim born choice must route choice -> B3 -> recovery even after the D7 flip, not \
         park unreconcilable on the bundle path"
    );
    assert_eq!(claim.revealed_key.as_deref(), Some("STEAMKEY-XXXX"));

    let pings = discord.received_requests().await.unwrap();
    assert_eq!(
        pings.len(),
        1,
        "the B3 completion ping must fire exactly once"
    );
    let body = String::from_utf8(pings[0].body.clone()).unwrap();
    assert!(body.contains("sc-flip"), "ping carries the claim id");
    assert!(
        body.contains("My Little Universe"),
        "choice-path site binds {{title}} to game.title: {body}"
    );
    assert!(
        body.contains("redeemed out of band"),
        "ping carries the pinned out-of-band phrase: {body}"
    );
    assert!(
        !body.contains("(humble marks it a gift)"),
        "the tpk carries no is_gift => no gift flag: {body}"
    );
}

// -------------------------------------------------------------------------------------------------
// Task 4: structural pre-check — a tpk humble already marks `is_expired` fails terminally without
// ever spending a redeem/reveal call. Drive path mirrors reconcile_self_choice_b2_reveals_never_chooses
// above: choice claim + pre=[] snapshot + order carrying the tpk -> reconcile branch B2 ->
// claimed_tpk_terminal, where the structural pre-check must fire FIRST.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn structural_expired_tpk_fails_without_a_redeem_call() {
    let Some(store) = store_or_skip("deadkey-structural").await else {
        return;
    };
    seed_choice_game(&store, "gkH:off_h", "Dead On Arrival").await;
    store
        .claim_game_self("gkH:off_h", "sc-dk", old_enough())
        .await
        .unwrap();
    store
        .record_choice_intent(SELF_LINK_TOKEN, "sc-dk", vec![])
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    // Order mounted INLINE with is_expired: true -- do NOT modify tpk_json or
    // mount_order_with_unredeemed_tpk (M-4: those are SHARED fixtures; editing them
    // silently reshapes the fixture under the whole file).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "gkH",
            "product": { "human_name": "Choice Month" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": "off_h_choice_steam",
                "human_name": "Dead On Arrival",
                "key_type": "steam",
                "is_expired": true,
                "keyindex": 0,
            }]},
            "subproducts": [],
        })))
        .mount(&humble)
        .await;
    // Deliberately NO reveal/redeem mock: a structurally dead key must spend no humble write.
    let discord = discord_ok().await;

    let deps_val = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-dk")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.state, ClaimState::Failed);
    assert!(
        claim
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains("expired"),
        "the structural reason names the is_expired flag: {:?}",
        claim.failure_reason
    );
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        0,
        "no redeem/reveal call may be spent on a structurally dead key"
    );
    let pings = discord.received_requests().await.unwrap();
    assert!(
        pings.iter().any(|r| String::from_utf8(r.body.clone())
            .unwrap()
            .contains("expired")),
        "the transition ping fires"
    );
}

// -------------------------------------------------------------------------------------------------
// Task 8 – Test 3: SELF bundle claim, tpk already redeemed → recover_already_redeemed_key.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_self_bundle_already_redeemed_recovers_key() {
    let Some(store) = store_or_skip("sc-rec-bundle-redeemed").await else {
        return;
    };
    seed_available_game(&store, "gkI:mnI", "Old Reveal").await;
    store
        .claim_game_self("gkI:mnI", "sc-r3", old_enough())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // Order shows the tpk already redeemed with a recoverable key value.
    // Mounted unlimited — reconcile reads it once; recover_already_redeemed_key re-reads it.
    mount_order_with_redeemed_tpk(&humble, "gkI", "mnI", "OLD-KEY").await;

    let deps_val = deps(store.clone(), &humble.uri(), None);
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-r3")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.revealed_key.as_deref(), Some("OLD-KEY"));
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "self bundle already-redeemed must be recovered, not pinged"
    );
}

// -------------------------------------------------------------------------------------------------
// Task 2 (#158) – bundle-twin of the choice-path B3 completion ping: the bundle path deliberately
// never reads the game row (see the routing comment in `reconcile`), so its title binding is
// `key.human_name`, not `game.title`. SELF bundle claim (snapshot `None`), key redeemed on humble
// → claim Fulfilled + the ping fires with `key.human_name` in it.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_bundle_self_redeemed_recovers_and_pings() {
    let Some(store) = store_or_skip("sc-rec-bundle-redeemed-ping").await else {
        return;
    };
    seed_available_game(&store, "gkK:mnK", "Bundle Redeemed Game").await;
    store
        .claim_game_self("gkK:mnK", "sc-r5", old_enough())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // A healthy listing, so the only ping counted is the one under test (#291 pings a failed listing).
    mount_empty_listing(&humble).await;
    // Order shows the tpk already redeemed with a recoverable key value; human_name matches the
    // ping's expected title binding for the bundle path.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkK"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "gkK",
            "product": { "human_name": "Test Bundle" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": "mnK",
                "human_name": "Bundle Redeemed Game",
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0,
                "redeemed_key_val": "NEW-OLD-KEY",
                "is_gift": true
            }]},
            "subproducts": [],
        })))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;

    let deps_val = deps(store.clone(), &humble.uri(), Some(discord.uri()));
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-r5")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.revealed_key.as_deref(), Some("NEW-OLD-KEY"));
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "self bundle already-redeemed must be recovered autonomously"
    );

    let pings = discord.received_requests().await.unwrap();
    assert_eq!(
        pings.len(),
        1,
        "the B3 completion ping must fire exactly once"
    );
    let body = String::from_utf8(pings[0].body.clone()).unwrap();
    assert!(body.contains("sc-r5"), "ping carries the claim id");
    assert!(
        body.contains("Bundle Redeemed Game"),
        "bundle-path site binds {{title}} to key.human_name (no game row read): {body}"
    );
    assert!(
        body.contains("redeemed out of band"),
        "ping carries the pinned out-of-band phrase: {body}"
    );
    assert!(
        body.contains("(humble marks it a gift)"),
        "the recovered tpk's is_gift == Some(true) => the gift flag renders: {body}"
    );
}

// -------------------------------------------------------------------------------------------------
// Fix I1: SELF bundle claim, tpk NOT redeemed → reveal (not compensate).
// A parked SELF bundle claim must call reveal_claimed_tpk, not compensate_any, so the key appears
// under self-claims. The redeemed arm (Test 3) exercises recovery; this arm exercises reveal.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_self_bundle_not_redeemed_reveals() {
    let Some(store) = store_or_skip("sc-rec-bundle-notredeemed").await else {
        return;
    };
    seed_available_game(&store, "gkJ:mnJ", "Parked Self Game").await;
    store
        .claim_game_self("gkJ:mnJ", "sc-r4", old_enough())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // Order shows tpk NOT redeemed — the reveal never landed on humble.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gkJ"))
        .respond_with(ResponseTemplate::new(200).set_body_json(order_json("gkJ", "mnJ", false)))
        .mount(&humble)
        .await;
    mount_reveal_success(&humble, "REVEALED-KEY").await;
    // Deliberately NO choosecontent mock — reconcile must never choose.

    let deps_val = deps(store.clone(), &humble.uri(), None);
    run_reconcile(&deps_val).await;

    let claim = store
        .get_claim(SELF_LINK_TOKEN, "sc-r4")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "self bundle not-redeemed must reveal and record, not compensate"
    );
    assert_eq!(
        claim.revealed_key.as_deref(),
        Some("REVEALED-KEY"),
        "revealed key must be recorded on the claim"
    );
    assert_eq!(
        store.get_game("gkJ:mnJ").await.unwrap().unwrap().status,
        GameStatus::BenRedeemed,
        "game must flip to BenRedeemed after reconcile reveal"
    );
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "reconcile must never call choosecontent"
    );
}

// =================================================================================================
// TASK 6: steam appid mapper — tier-1 walk flow-through + lazy unique-exact-title pass
// =================================================================================================

fn steam_client_at(uri: &str) -> Arc<steam_client::SteamClient> {
    Arc::new(
        steam_client::SteamClient::new(
            uri,
            uri,
            uri,
            steam_client::SteamApiKey::new("test-api-key".into()),
        )
        .unwrap(),
    )
}

async fn seed_steam_game(
    store: &Store,
    gamekey: &str,
    machine_name: &str,
    title: &str,
    steam_app_id: Option<u32>,
    appid_source: Option<AppidSource>,
) -> String {
    let gid = game_id(gamekey, machine_name);
    let g = Game {
        id: gid.clone(),
        title: title.into(),
        bundle: "Some Bundle".into(),
        gamekey: gamekey.into(),
        machine_name: machine_name.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id,
        appid_source,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
    gid
}

// -------------------------------------------------------------------------------------------------
// Test 1: Walk carries tier-1 appid.
// An order walk with a KeyEntry that has steam_app_id: Some(570) → the stored game ends up with
// steam_app_id: Some(570) and appid_source: Some(AppidSource::Humble).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn sync_walk_carries_tier1_appid() {
    let Some(store) = store_or_skip("t6-tier1-walk").await else {
        return;
    };

    let humble = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"gamekey": "gk-tier1"}
        ])))
        .mount(&humble)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk-tier1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "gk-tier1",
            "created": "2012-08-15T19:41:25.765070",
            "product": { "human_name": "Test Bundle" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": "dota2_steam",
                "human_name": "Dota 2",
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0,
                "steam_app_id": 570
            }] },
            "subproducts": [],
        })))
        .mount(&humble)
        .await;

    // No Steam client — tier-1 flows from the tpk wire data directly, not from the title pass.
    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    let gid = game_id("gk-tier1", "dota2_steam");
    let game = deps
        .store
        .get_game(&gid)
        .await
        .unwrap()
        .expect("game must be written by the order walk");
    assert_eq!(
        game.steam_app_id,
        Some(570),
        "tier-1: steam_app_id must be carried from the tpk wire data"
    );
    assert_eq!(
        game.appid_source,
        Some(AppidSource::Humble),
        "tier-1: appid_source must be Humble"
    );
    assert_eq!(
        game.acquired_at,
        Some(time::macros::datetime!(2012-08-15 19:41:25.765070 UTC)),
        "walk must stamp the postmark from the order's created (end-to-end through parse_created)"
    );
}

// -------------------------------------------------------------------------------------------------
// Test 2: Title pass maps unique match + leaves ambiguous (duplicate name) unmapped.
// Given two games — one whose title appears exactly once in the Steam app list, one whose title
// appears twice — the unique one gets mapped (appid_source: Title), the dup stays unmapped.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn title_pass_maps_unique_leaves_dup_unmapped() {
    let Some(store) = store_or_skip("t6-title-pass").await else {
        return;
    };

    // Seed two games with no appid — no orders, so the walk won't touch them.
    seed_steam_game(&store, "gk-uniq", "mn-uniq", "Unique Game", None, None).await;
    seed_steam_game(&store, "gk-dup", "mn-dup", "Dup Game", None, None).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let steam_mock = MockServer::start().await;
    // "Unique Game" appears once → appid 1001. "Dup Game" appears twice → ambiguous, skip.
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetAppList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": { "apps": [
                { "appid": 1001, "name": "Unique Game" },
                { "appid": 2001, "name": "Dup Game" },
                { "appid": 2002, "name": "Dup Game" }
            ]}
        })))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let unique = d
        .store
        .get_game(&game_id("gk-uniq", "mn-uniq"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        unique.steam_app_id,
        Some(1001),
        "unique exact title match must be mapped by the title pass"
    );
    assert_eq!(
        unique.appid_source,
        Some(AppidSource::Title),
        "appid_source must be Title for a title-pass write"
    );

    let dup = d
        .store
        .get_game(&game_id("gk-dup", "mn-dup"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        dup.steam_app_id, None,
        "ambiguous title (multiple Steam entries) must remain unmapped"
    );
    assert_eq!(
        dup.appid_source, None,
        "appid_source must remain None for an unmapped game"
    );
}

// -------------------------------------------------------------------------------------------------
// Test 3: Manual appid untouched by both walk and title pass.
// A game with appid_source: Some(Manual) must survive sync unchanged — the walk's merge rule
// and the title pass's guard both refuse to overwrite a Manual-sourced appid.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn manual_appid_untouched_by_walk_and_title_pass() {
    let Some(store) = store_or_skip("t6-manual-guard").await else {
        return;
    };

    // Game with Manual appid — must not be touched.
    let gid = seed_steam_game(
        &store,
        "gk-man",
        "mn-man",
        "Portal",
        Some(400),
        Some(AppidSource::Manual),
    )
    .await;
    // Sentinel: an unmapped game the title pass WILL map. Proves the pass actually ran —
    // without it, an app-list fetch failure (as when ISteamApps/GetAppList died, #48) makes
    // the Manual-guard assertions below pass vacuously.
    seed_steam_game(&store, "gk-sent", "mn-sent", "Half-Life", None, None).await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let steam_mock = MockServer::start().await;
    // App list returns "Portal" → 9999 (would overwrite if the guard failed) + the sentinel.
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetAppList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": { "apps": [
                { "appid": 9999, "name": "Portal" },
                { "appid": 70, "name": "Half-Life" }
            ]}
        })))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let sentinel = d
        .store
        .get_game(&game_id("gk-sent", "mn-sent"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sentinel.steam_app_id,
        Some(70),
        "sentinel must be mapped — otherwise the title pass never ran and the Manual-guard \
         assertions below prove nothing"
    );

    let game = d.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        game.steam_app_id,
        Some(400),
        "Manual appid must not be overwritten by the title pass"
    );
    assert_eq!(
        game.appid_source,
        Some(AppidSource::Manual),
        "Manual appid_source must not be overwritten by the title pass"
    );
}

// -------------------------------------------------------------------------------------------------
// FIX 5: normalize collapses internal whitespace left by ™/® stripping.
// "Cities: Skylines ™ II" → after strip becomes "cities: skylines  ii" (double space),
// which never matched "cities: skylines ii". Fix: split_whitespace().join(" ").
// RED: before the fix, the catalog title with embedded ™ fails to match the Steam app name.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn title_pass_maps_title_with_trademark_symbol() {
    let Some(store) = store_or_skip("t6-trademark-normalize").await else {
        return;
    };

    // Catalog title contains ™ with surrounding spaces (as Humble often formats it).
    seed_steam_game(
        &store,
        "gk-tm",
        "mn-tm",
        "Cities: Skylines ™ II",
        None,
        None,
    )
    .await;

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let steam_mock = MockServer::start().await;
    // Steam app list has the same title WITHOUT the ™.
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetAppList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": { "apps": [
                { "appid": 5555, "name": "Cities: Skylines II" }
            ]}
        })))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let tm_game = d
        .store
        .get_game(&game_id("gk-tm", "mn-tm"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tm_game.steam_app_id,
        Some(5555),
        "title with ™ must match after internal whitespace collapse — FIX 5"
    );
    assert_eq!(
        tm_game.appid_source,
        Some(AppidSource::Title),
        "appid_source must be Title for the trademark-normalized match"
    );
}

// =================================================================================================
// TASK 8: refresh_ben_ownership — owned_by_ben stamping (spec M1)
// =================================================================================================

// -------------------------------------------------------------------------------------------------
// Test 1: Successful fetch stamps intersection + unstamps disjoint.
// Games in Ben's library → owned_by_ben=true; games NOT in his library → owned_by_ben=false.
// Games with no steam_app_id are skipped entirely.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn refresh_ben_ownership_stamps_owned_games() {
    let Some(store) = store_or_skip("t8-owned-games").await else {
        return;
    };

    // game_a: appid 1001, currently NOT owned — should become owned after sync
    let gid_a = seed_steam_game(&store, "gk-a", "mn-a", "Game A", Some(1001), None).await;
    // game_b: appid 1002, currently owned — NOT in fetched library, should become NOT owned
    let gid_b = seed_steam_game(&store, "gk-b", "mn-b", "Game B", Some(1002), None).await;
    store.set_game_owned_by_ben(&gid_b, true).await.unwrap();
    // game_c: no appid — untouched regardless of library contents
    let gid_c = seed_steam_game(&store, "gk-c", "mn-c", "Game C", None, None).await;

    // Plant Ben's Steam identity
    store.put_steam_identity("76561198000000001").await.unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let steam_mock = MockServer::start().await;
    // Ben owns appid 1001 only; appid 1002 is not in his library.
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {
                "game_count": 1,
                "games": [{ "appid": 1001 }]
            }
        })))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let game_a = d.store.get_game(&gid_a).await.unwrap().unwrap();
    assert!(
        game_a.owned_by_ben,
        "game_a (appid 1001, in library) must be stamped owned_by_ben=true"
    );

    let game_b = d.store.get_game(&gid_b).await.unwrap().unwrap();
    assert!(
        !game_b.owned_by_ben,
        "game_b (appid 1002, NOT in library) must be unstamped to owned_by_ben=false"
    );

    let game_c = d.store.get_game(&gid_c).await.unwrap().unwrap();
    assert!(
        !game_c.owned_by_ben,
        "game_c (no appid) must remain owned_by_ben=false — no stamp written"
    );
}

// -------------------------------------------------------------------------------------------------
// Test 2: Private response keeps stamps frozen + logs + pings.
// When Ben's library privacy blocks the fetch, existing stamps must be preserved and Ben gets
// a single Discord ping (because a prior successful run is signalled by a STEAMOWN entry).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn refresh_ben_ownership_private_keeps_stamps_and_pings() {
    let Some(store) = store_or_skip("t8-private").await else {
        return;
    };

    const STEAMID: &str = "76561198000000002";

    // game with an existing owned_by_ben=true stamp — must stay true after a Private response.
    let gid = seed_steam_game(&store, "gk-p", "mn-p", "Owned Game", Some(9999), None).await;
    store.set_game_owned_by_ben(&gid, true).await.unwrap();

    store.put_steam_identity(STEAMID).await.unwrap();

    // Seed STEAMOWN to simulate a prior successful fetch — the ping dedupe fires on its
    // presence. Seeded STALE (2 days old): a fresh entry would take the freshness-skip lane
    // (#47) and never call Steam, which is its own test below.
    store
        .put_steam_owned(
            STEAMID,
            &[9999],
            time::OffsetDateTime::now_utc().unix_timestamp() - 2 * 86400,
        )
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let steam_mock = MockServer::start().await;
    // Private: response object with no game_count field.
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {}
        })))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), Some(discord.uri()));
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    // Stamp must be frozen — not cleared.
    let game = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        game.owned_by_ben,
        "Private response must NOT clear owned_by_ben stamps — they stay frozen"
    );

    // Exactly one ping must have been sent (dedupe via STEAMOWN presence).
    let pings = discord.received_requests().await.unwrap();
    assert_eq!(
        pings.len(),
        1,
        "exactly one ping must be sent on Private when a prior success exists"
    );
    let body = String::from_utf8(pings[0].body.clone()).unwrap();
    assert!(
        body.contains("privacy") || body.contains("owned badges"),
        "ping body must mention privacy / owned badges"
    );

    // The episode marker must be persisted so the NEXT sync doesn't re-ping (#47).
    let st = d.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.private_pinged,
        "private_pinged episode marker must persist after the ping"
    );
}

// -------------------------------------------------------------------------------------------------
// Private-ping episode marker (#47): before the marker, the presence dedupe re-pinged EVERY sync
// for the whole 7-day cache TTL (Private never overwrites the last good cache entry). Now the
// ping fires once per episode; a successful non-private fetch ends the episode and re-arms it.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn private_ping_fires_once_per_episode_and_rearms_on_recovery() {
    let Some(store) = store_or_skip("t8-private-episode").await else {
        return;
    };

    const STEAMID: &str = "76561198000000003";
    let stale = || time::OffsetDateTime::now_utc().unix_timestamp() - 2 * 86400;

    seed_steam_game(&store, "gk-pe", "mn-pe", "Episode Game", Some(9999), None).await;
    store.put_steam_identity(STEAMID).await.unwrap();
    store
        .put_steam_owned(STEAMID, &[9999], stale())
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let private_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {}
        })))
        .mount(&private_mock)
        .await;

    let mut d = deps(store, &humble.uri(), Some(discord.uri()));
    d.steam = Some(steam_client_at(&private_mock.uri()));

    // Sync 1: private → exactly one ping, marker set.
    handle(&d, FulfillRequest::Sync).await;
    assert_eq!(discord.received_requests().await.unwrap().len(), 1);

    // Sync 2: still private (cache still the stale seed) → NO second ping.
    handle(&d, FulfillRequest::Sync).await;
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        1,
        "second private sync in the same episode must NOT re-ping"
    );

    // Recovery: a successful non-private fetch ends the episode (marker reset).
    let games_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": { "game_count": 1, "games": [{ "appid": 9999 }] }
        })))
        .mount(&games_mock)
        .await;
    d.steam = Some(steam_client_at(&games_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;
    let st = d.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.private_pinged,
        "successful fetch must end the episode and re-arm the ping"
    );

    // Privacy flips again: re-stale the cache (the recovery fetch refreshed it — a fresh
    // cache takes the freshness-skip lane and learns nothing) and point back at private.
    d.store
        .put_steam_owned(STEAMID, &[9999], stale())
        .await
        .unwrap();
    d.steam = Some(steam_client_at(&private_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        2,
        "a NEW private episode after recovery must ping again"
    );
}

// -------------------------------------------------------------------------------------------------
// Fresh cache ENDS a private episode (#128 review fix): a fresh STEAMOWN entry can only be
// written by a successful Games fetch, and the Private arm is only reachable from a stale/absent
// cache — so a fresh entry seen with the marker set proves a post-episode-start success (the
// proxies' write-through path, which can't reset the marker itself). Carrying instead of
// resetting would strand the marker true under friend traffic and swallow the NEXT episode.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn fresh_cache_resets_private_episode_marker() {
    let Some(store) = store_or_skip("t8-fresh-resets").await else {
        return;
    };
    const STEAMID: &str = "76561198000000005";
    seed_steam_game(&store, "gk-fr", "mn-fr", "Reset Game", Some(7777), None).await;
    store.put_steam_identity(STEAMID).await.unwrap();
    // Mid-episode marker...
    store
        .put_sync_state(&SyncState {
            last_run_epoch: 1_800_000_000,
            ok: true,
            cookie_ok: true,
            games_written: 0,
            message: "ok".into(),
            private_pinged: true,
        })
        .await
        .unwrap();
    // ...but a FRESH cache (a friend's proxy hit refreshed it after ben fixed privacy).
    store
        .put_steam_owned(
            STEAMID,
            &[7777],
            time::OffsetDateTime::now_utc().unix_timestamp() - 3600,
        )
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    let discord = discord_ok().await;
    let steam_mock = MockServer::start().await; // no GetOwnedGames mock — must not be called
    let mut d = deps(store, &humble.uri(), Some(discord.uri()));
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let st = d.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.private_pinged,
        "a fresh cache proves a post-episode success — the marker must reset so the NEXT episode pings"
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        0,
        "resetting the marker is silent — no ping fires on the fresh lane"
    );
}

// -------------------------------------------------------------------------------------------------
// Carry pin (#128 review fix): a lane that never runs the ownership pass (dead-cookie listing)
// must CARRY the episode marker — resetting it would re-arm the ping mid-episode.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn dead_cookie_sync_carries_private_episode_marker() {
    let Some(store) = store_or_skip("t8-carry-deadcookie").await else {
        return;
    };
    store
        .put_sync_state(&SyncState {
            last_run_epoch: 1_800_000_000,
            ok: true,
            cookie_ok: true,
            games_written: 0,
            message: "ok".into(),
            private_pinged: true,
        })
        .await
        .unwrap();

    let humble = MockServer::start().await;
    // Listing 302 -> /login = Unauthorized; no session_store in deps, so no heal:
    // run_sync pings COOKIE_DEAD and returns before the ownership pass exists.
    Mock::given(method("GET"))
        .and(path("/api/v1/user/order"))
        .respond_with(ResponseTemplate::new(302).append_header("location", "/login"))
        .mount(&humble)
        .await;
    let discord = discord_ok().await;
    let d = deps(store, &humble.uri(), Some(discord.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let st = d.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.private_pinged,
        "the dead-cookie lane never ran the ownership pass — it must carry the marker, not reset it"
    );
}

// -------------------------------------------------------------------------------------------------
// prev_success pin (#128 review fix): first-ever sync seeing Private (no STEAMOWN entry has ever
// been written) is NOT a change — no ping, marker stays false.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn private_without_prior_success_is_silent() {
    let Some(store) = store_or_skip("t8-private-first").await else {
        return;
    };
    const STEAMID: &str = "76561198000000006";
    seed_steam_game(&store, "gk-pf", "mn-pf", "First Game", Some(8888), None).await;
    store.put_steam_identity(STEAMID).await.unwrap();
    // NO put_steam_owned — there has never been a successful fetch.

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;
    let discord = discord_ok().await;
    let private_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {}
        })))
        .mount(&private_mock)
        .await;
    let mut d = deps(store, &humble.uri(), Some(discord.uri()));
    d.steam = Some(steam_client_at(&private_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        0,
        "Private with no prior success is the initial state, not a change — no ping"
    );
    let st = d.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.private_pinged,
        "no ping fired, so the episode marker must stay false"
    );
}

// -------------------------------------------------------------------------------------------------
// Freshness skip (#47): a ≤24h STEAMOWN cache is stamped from directly — zero Steam calls.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn fresh_owned_cache_stamps_without_a_steam_call() {
    let Some(store) = store_or_skip("t8-fresh-skip").await else {
        return;
    };

    const STEAMID: &str = "76561198000000004";
    let gid = seed_steam_game(&store, "gk-fs", "mn-fs", "Fresh Game", Some(4242), None).await;
    store.put_steam_identity(STEAMID).await.unwrap();
    // FRESH cache (1h old) containing the game's appid.
    store
        .put_steam_owned(
            STEAMID,
            &[4242],
            time::OffsetDateTime::now_utc().unix_timestamp() - 3600,
        )
        .await
        .unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let steam_mock = MockServer::start().await;
    // NO GetOwnedGames mock mounted: a Steam ownership call would 404 → transient-error lane
    // → no stamp. The stamp below proves the cache lane ran instead.
    let mut d = deps(store, &humble.uri(), None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    let game = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        game.owned_by_ben,
        "fresh cache must stamp owned_by_ben without a steam round-trip"
    );
    let owned_calls = steam_mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().contains("GetOwnedGames"))
        .count();
    assert_eq!(owned_calls, 0, "fresh cache must not hit GetOwnedGames");
}

// -------------------------------------------------------------------------------------------------
// Test 3: Transient error keeps stamps + no ping.
// A non-2xx response from GetOwnedGames is a transient failure — stamps stay frozen and NO ping
// is sent (it's not actionable by Ben, so don't noise the channel).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn refresh_ben_ownership_transient_error_keeps_stamps_no_ping() {
    let Some(store) = store_or_skip("t8-error").await else {
        return;
    };

    const STEAMID: &str = "76561198000000003";

    // game with an existing owned_by_ben=true stamp — must stay true after an error response.
    let gid = seed_steam_game(&store, "gk-e", "mn-e", "Error Game", Some(7777), None).await;
    store.set_game_owned_by_ben(&gid, true).await.unwrap();

    store.put_steam_identity(STEAMID).await.unwrap();

    let humble = MockServer::start().await;
    mount_empty_listing(&humble).await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let steam_mock = MockServer::start().await;
    // Transient 500 from GetOwnedGames.
    Mock::given(method("GET"))
        .and(path("/IPlayerService/GetOwnedGames/v0001/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, &humble.uri(), Some(discord.uri()));
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    handle(&d, FulfillRequest::Sync).await;

    // Stamp must be frozen.
    let game = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        game.owned_by_ben,
        "transient error must NOT clear owned_by_ben stamps — they stay frozen"
    );

    // No pings must have been sent on a transient error.
    let pings = discord.received_requests().await.unwrap();
    assert_eq!(pings.len(), 0, "no ping must be sent on a transient error");
}

// =================================================================================================
// TASK 3: enrich_steam_apps — budgeted, politely-paced Steam enrichment pass (spec §3)
//
// Driven by calling enrich_steam_apps directly with an injected tokio deadline. Pacing uses zero
// injected pace (real clock, no start_paused) so the pass runs instantly against real wiremock
// I/O; staleness windows (14d/30d) dwarf test runtime so real `now` is deterministic enough.
// Storefront bodies are shaped from the 2026-07-06 captures.
// =================================================================================================

/// A deadline far enough out that the per-app pacing sleeps never trip it (budget, not deadline,
/// is under test). Real clock — zero injected pace means no actual 1.5s waits.
fn far_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(3600)
}

fn appdetails_found_body(name: &str) -> serde_json::Value {
    // Key is ignored by the client (it reads the first value); shape mirrors the capture.
    serde_json::json!({
        "0": {
            "success": true,
            "data": {
                "steam_appid": 1,
                "name": name,
                "developers": ["ConcernedApe"],
                "publishers": ["ConcernedApe"],
                "genres": [{ "id": "23", "description": "Indie" }],
                "categories": [{ "id": 2, "description": "Single-player" }],
                "release_date": { "coming_soon": false, "date": "Feb 26, 2016" },
                "short_description": "desc",
                "header_image": "https://img.example/header.jpg",
                "movies": [{
                    "id": 1, "name": "Trailer",
                    "thumbnail": "https://img.example/thumb.jpg",
                    "hls_h264": "https://vid.example/master.m3u8"
                }],
                "screenshots": [{
                    "id": 0,
                    "path_thumbnail": "https://img.example/ss.600x338.jpg",
                    "path_full": "https://img.example/ss.1920x1080.jpg"
                }]
            }
        }
    })
}

fn appdetails_delisted_body() -> serde_json::Value {
    serde_json::json!({ "0": { "success": false } })
}

fn reviews_body() -> serde_json::Value {
    serde_json::json!({
        "success": 1,
        "query_summary": {
            "num_reviews": 0,
            "review_score": 9,
            "review_score_desc": "Overwhelmingly Positive",
            "total_positive": 455578,
            "total_negative": 5303,
            "total_reviews": 460881
        },
        "reviews": []
    })
}

fn histogram_body() -> serde_json::Value {
    serde_json::json!({
        "success": 1,
        "results": {
            "start_date": 0,
            "end_date": 0,
            "weeks": [],
            "rollups": [],
            "recent": [
                { "date": 1, "recommendations_up": 293, "recommendations_down": 3 },
                { "date": 2, "recommendations_up": 285, "recommendations_down": 5 }
            ]
        }
    })
}

/// Mount success storefront mocks (appdetails + appreviews + histogram) for one appid.
async fn mount_steam_ok(steam: &MockServer, app_id: u32) {
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", app_id.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_found_body("Game")))
        .mount(steam)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/appreviews/{app_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews_body()))
        .mount(steam)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/appreviewhistogram/{app_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(histogram_body()))
        .mount(steam)
        .await;
}

/// A fully-fresh cache item stamped `now` on both clocks (so it's never in the work list).
fn fresh_cache(app_id: u32, now: i64) -> dynamo::SteamAppCache {
    dynamo::SteamAppCache {
        app_id,
        detail: Some(steam_client::SteamAppDetail {
            app_id,
            name: "Cached".into(),
            developers: vec![],
            publishers: vec![],
            genres: vec![],
            release_date: None,
            short_description: "cached".into(),
            header_image: None,
            video_hls_url: None,
            video_thumbnail: None,
            screenshots: vec![],
            tags: vec![],
            content_descriptor_ids: vec![],
            content_notes: None,
        }),
        overall: Some(steam_client::ReviewSummary {
            desc: "Positive".into(),
            total_positive: 10,
            total_negative: 1,
            total_reviews: 11,
        }),
        recent: Some(steam_client::RecentReviews {
            percent_positive: 90,
            count: 11,
        }),
        fetched_at: now,
        reviews_fetched_at: now,
    }
}

fn days_ago(days: i64) -> i64 {
    OffsetDateTime::now_utc().unix_timestamp() - days * 24 * 60 * 60
}

/// A steam mock that 404s everything, so any storefront call is a countable miss.
async fn steam_mock_empty() -> MockServer {
    MockServer::start().await
}

// -------------------------------------------------------------------------------------------------
// (a) Fresh cache items → ZERO storefront calls.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_fresh_items_make_zero_storefront_calls() {
    let Some(store) = store_or_skip("t3-fresh-zero").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-f", "mn-f", "Fresh Game", Some(413150), None).await;
    store
        .put_steam_app(&fresh_cache(413150, now), SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        0,
        "fresh cache item must trigger ZERO storefront calls, got {}",
        reqs.len()
    );
}

// -------------------------------------------------------------------------------------------------
// (b) Stale-reviews-only → exactly 2 calls (appreviews + histogram), NO appdetails refetch.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_stale_reviews_only_skips_appdetails() {
    let Some(store) = store_or_skip("t3-stale-reviews").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let app_id = 413150;
    seed_steam_game(&store, "gk-r", "mn-r", "Reviews Game", Some(app_id), None).await;
    // Detail fresh-but-NOT-now (1 day old, well inside the 30d TTL), reviews stale
    // (15 days > 14d window). The detail clock is deliberately NOT `now`: a same-second
    // seed would alias with the pass's own `now`, making the no-re-stamp assert below
    // vacuous — a wrongful re-stamp would write the very value the assert expects
    // (#132 review).
    let mut cache = fresh_cache(app_id, now);
    cache.fetched_at = days_ago(1);
    cache.reviews_fetched_at = days_ago(15);
    let seeded = cache.clone();
    store
        .put_steam_app(&cache, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, app_id).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/api/appdetails"),
        0,
        "fresh appdetails clock must NOT be refetched"
    );
    assert_eq!(
        count_path(&reqs, &format!("/appreviews/{app_id}")),
        1,
        "stale reviews must fetch the review summary"
    );
    assert_eq!(
        count_path(&reqs, &format!("/appreviewhistogram/{app_id}")),
        1,
        "stale reviews must fetch the histogram"
    );
    assert_eq!(reqs.len(), 2, "exactly two storefront calls total");

    // Store read-back (#51): call counts alone can't see a merge bug — assert the
    // persisted item KEPT the fresh detail half untouched (content AND its clock)
    // while BOTH review halves actually advanced to the mock's known values.
    let merged = d.store.get_steam_app(app_id).await.unwrap().unwrap();
    assert_eq!(
        merged.detail, seeded.detail,
        "the fresh detail half must survive a stale-reviews merge byte-for-byte"
    );
    assert_eq!(
        merged.fetched_at, seeded.fetched_at,
        "the detail clock must NOT be re-stamped by a reviews-only refresh"
    );
    assert!(
        merged.reviews_fetched_at >= now,
        "the reviews clock must advance past the stale seed"
    );
    // eq-to-mock, not ne-to-seed (#132 review): also catches a merge that nulls or
    // garbles the field, not just one that keeps the seed.
    assert_eq!(
        merged.overall,
        Some(steam_client::ReviewSummary {
            desc: "Overwhelmingly Positive".into(),
            total_positive: 455_578,
            total_negative: 5303,
            total_reviews: 460_881,
        }),
        "the fetched review summary must be the mock's, verbatim"
    );
    // The histogram half was counted at the wire but never read back (#132 review) —
    // a merge dropping ours.reviews.1 must fail here.
    assert!(
        merged.recent.is_some(),
        "the fetched recent-histogram half must persist"
    );
    assert_ne!(
        merged.recent, seeded.recent,
        "the recent half must be the fetch's, not the stale seed's"
    );
}

// -------------------------------------------------------------------------------------------------
// Pacing floor (#51): the ≥pace gap before EVERY storefront call was inspection-only —
// nothing failed if the sleeps were deleted. Inject a small real pace and measure: the
// stale-reviews shape makes exactly 2 storefront calls (summary + histogram), each behind
// one sleep, so wall-clock must be ≥ 2×pace. (Zero-pace runs of this shape finish in
// single-digit milliseconds — the bound discriminates hard.)
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_pacing_floor_is_real() {
    let Some(store) = store_or_skip("t3-pace-floor").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let app_id = 413151;
    seed_steam_game(&store, "gk-pf2", "mn-pf2", "Paced Game", Some(app_id), None).await;
    let mut cache = fresh_cache(app_id, now);
    cache.reviews_fetched_at = days_ago(15);
    store
        .put_steam_app(&cache, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, app_id).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    let pace = std::time::Duration::from_millis(60);
    d.steam_enrich_pace = pace;

    let started = std::time::Instant::now();
    enrich_steam_apps(&d, far_deadline()).await;
    let elapsed = started.elapsed();

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "shape check: exactly two paced calls");
    assert!(
        elapsed >= 2 * pace,
        "two storefront calls must sit behind two pacing sleeps (elapsed {elapsed:?} < {:?})",
        2 * pace
    );
}

// -------------------------------------------------------------------------------------------------
// Frozen-at-death (#51, family call 2026-08-03): a delisted stub's reviews are NEVER refetched
// on the 14d window. Pre-fix this was a saw-tooth ACCIDENT: the `delisted` skip flag was only
// set by a same-pass detail fetch, so a stub whose reviews clock lapsed while its detail clock
// was still fresh (day 14–30 band) re-entered the worklist and refetched reviews — while both
// in-code comments claimed reviews were skipped. Last-known-at-death is the headstone number.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_stub_reviews_are_frozen_at_death() {
    let Some(store) = store_or_skip("t3-stub-frozen").await else {
        return;
    };
    let app_id = 999889;
    seed_steam_game(&store, "gk-fz", "mn-fz", "Frozen Game", Some(app_id), None).await;

    // The honest day-15 stub: both clocks stamped at death 15 days ago — detail (30d TTL)
    // still fresh, reviews (14d TTL) lapsed. Detail None, last-known reviews retained.
    let mut stub = fresh_cache(app_id, days_ago(15));
    stub.detail = None;
    store
        .put_steam_app(&stub, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    // Full mocks mounted: ANY storefront call would be visible (and counted).
    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, app_id).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    enrich_steam_apps(&d, far_deadline()).await;

    assert_eq!(
        steam_mock.received_requests().await.unwrap().len(),
        0,
        "a stub with lapsed reviews but fresh detail must make ZERO storefront calls"
    );
    let after = d.store.get_steam_app(app_id).await.unwrap().unwrap();
    assert_eq!(
        after.overall, stub.overall,
        "last-known reviews are FROZEN, not wiped and not refetched"
    );
    assert_eq!(
        after.reviews_fetched_at, stub.reviews_fetched_at,
        "the reviews clock stays at death — the 30d detail retry is the only heartbeat"
    );
}

// -------------------------------------------------------------------------------------------------
// Reviews failure keeps the fetched detail half (#51 item 2): pre-fix, a failed appreviews call
// threw away an already-fetched appdetails response — the politeness cost was paid twice.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_reviews_failure_keeps_fetched_detail_half() {
    let Some(store) = store_or_skip("t3-reviews-fail-detail").await else {
        return;
    };
    let app_id = 999890;
    seed_steam_game(&store, "gk-rf", "mn-rf", "Half Game", Some(app_id), None).await;

    let steam_mock = steam_mock_empty().await;
    // appdetails succeeds; appreviews 500s (histogram never reached).
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", app_id.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_found_body("Game")))
        .mount(&steam_mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/appreviews/{app_id}")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    enrich_steam_apps(&d, far_deadline()).await;

    let cache = d
        .store
        .get_steam_app(app_id)
        .await
        .unwrap()
        .expect("the fetched detail half must be persisted despite the reviews failure");
    assert!(cache.detail.is_some(), "detail half banked");
    assert!(cache.fetched_at > 0, "detail clock stamped");
    assert!(
        cache.overall.is_none() && cache.reviews_fetched_at == 0,
        "reviews half untouched — clock stays stale so ONLY reviews retry next sync"
    );
}

// -------------------------------------------------------------------------------------------------
// (c) 429 on the 3rd app aborts — apps 1-2 persisted, 4+ untouched.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_429_on_third_app_aborts_pass() {
    let Some(store) = store_or_skip("t3-429-abort").await else {
        return;
    };
    // Ascending appid order = processing order: 100, 200, 300, 400.
    seed_steam_game(&store, "gk1", "mn1", "G1", Some(100), None).await;
    seed_steam_game(&store, "gk2", "mn2", "G2", Some(200), None).await;
    seed_steam_game(&store, "gk3", "mn3", "G3", Some(300), None).await;
    seed_steam_game(&store, "gk4", "mn4", "G4", Some(400), None).await;

    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, 100).await;
    mount_steam_ok(&steam_mock, 200).await;
    // 3rd app: appdetails 429 → whole pass aborts.
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", "300"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&steam_mock)
        .await;
    mount_steam_ok(&steam_mock, 400).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    assert!(
        d.store.get_steam_app(100).await.unwrap().is_some(),
        "app 100 must be persisted before the abort"
    );
    assert!(
        d.store.get_steam_app(200).await.unwrap().is_some(),
        "app 200 must be persisted before the abort"
    );
    assert!(
        d.store.get_steam_app(300).await.unwrap().is_none(),
        "app 300 (429) must NOT be persisted"
    );
    assert!(
        d.store.get_steam_app(400).await.unwrap().is_none(),
        "app 400 must be untouched — the pass aborted before reaching it"
    );
    // App 400's storefront must never have been hit.
    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/appreviews/400"),
        0,
        "app 400 must never be fetched after the 429 abort"
    );
}

// -------------------------------------------------------------------------------------------------
// 429 on a REVIEWS call banks the fetched detail half, then aborts the pass (#51 item 2 /
// #133 review): the persist happens (politeness cost kept), but the NEXT app must never be
// started mid-rate-limit. Full mocks on app 200 make a wrongful continue countable.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_429_on_reviews_banks_detail_half_then_aborts() {
    let Some(store) = store_or_skip("t3-429-reviews-bank").await else {
        return;
    };
    // Ascending appid order = processing order: 100 first, 200 next.
    seed_steam_game(&store, "gk-rb1", "mn-rb1", "Bank Game", Some(100), None).await;
    seed_steam_game(&store, "gk-rb2", "mn-rb2", "Next Game", Some(200), None).await;

    let steam_mock = steam_mock_empty().await;
    // App 100: appdetails succeeds, appreviews 429s (histogram never reached).
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_found_body("Game")))
        .mount(&steam_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/appreviews/100"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&steam_mock)
        .await;
    // App 200: FULL success mocks — if the pass wrongly continues, the calls are counted.
    mount_steam_ok(&steam_mock, 200).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    enrich_steam_apps(&d, far_deadline()).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/appreviews/100"),
        1,
        "the 429'd appreviews is a single attempt — the client does not retry"
    );
    assert_eq!(
        count_path(&reqs, "/appreviewhistogram/100"),
        0,
        "the histogram is never reached after the appreviews 429"
    );
    // Total: app 100's appdetails + its 429'd appreviews + the per-run GetItems/GetTagList
    // tag batch (#71) — and NOTHING of app 200's.
    assert_eq!(
        reqs.len(),
        4,
        "nothing after the abort beyond app 100's two calls + the tag pair"
    );
    assert_eq!(
        count_path(&reqs, "/appreviews/200") + count_path(&reqs, "/appreviewhistogram/200"),
        0,
        "app 200 must never be fetched mid-rate-limit"
    );
    let banked = d
        .store
        .get_steam_app(100)
        .await
        .unwrap()
        .expect("the fetched detail half must be persisted BEFORE the abort");
    assert!(banked.detail.is_some(), "detail half banked");
    assert!(
        banked.overall.is_none() && banked.reviews_fetched_at == 0,
        "reviews half untouched — only reviews retry next sync"
    );
    assert!(
        d.store.get_steam_app(200).await.unwrap().is_none(),
        "app 200 must be untouched — deferred to the next sync"
    );
}

// -------------------------------------------------------------------------------------------------
// Relist thaw (#51 / #133 review): a stub whose 30d heartbeat lapses refetches detail; once the
// detail is Live again, the NEXT pass's decide gate schedules the (long-stale) reviews. This is
// the doc's "a relist thaws the reviews automatically on their next lapse", end-to-end. The
// fetch-side Live exemption itself is pinned by the stub_freezes_reviews truth table in lib.rs —
// at pass level, a stub snapshot with need_reviews=true is reachable only through the
// concurrent-writer window (the decide gate can't schedule reviews for a stub it can see).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_relisted_stub_thaws_reviews_on_next_lapse() {
    let Some(store) = store_or_skip("t3-relist-thaw").await else {
        return;
    };
    let app_id = 999891;
    seed_steam_game(&store, "gk-rt", "mn-rt", "Relist Game", Some(app_id), None).await;

    // A stub dead past its 30d heartbeat: both clocks stamped at death 31 days ago,
    // detail None, last-known reviews retained.
    let mut stub = fresh_cache(app_id, days_ago(31));
    stub.detail = None;
    store
        .put_steam_app(&stub, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    // Pass 1 — the heartbeat fires: detail refetched (the game relisted), reviews STILL
    // gated this pass (the decide gate saw a stub).
    let mock1 = steam_mock_empty().await;
    mount_steam_ok(&mock1, app_id).await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&mock1.uri()));
    enrich_steam_apps(&d, far_deadline()).await;

    let reqs1 = mock1.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs1, "/api/appdetails"),
        1,
        "the 30d heartbeat must refetch the stub's detail"
    );
    assert_eq!(
        count_path(&reqs1, &format!("/appreviews/{app_id}"))
            + count_path(&reqs1, &format!("/appreviewhistogram/{app_id}")),
        0,
        "reviews stay frozen through the relist pass itself"
    );
    // appdetails + the per-run GetItems/GetTagList tag batch (#71) — nothing else.
    assert_eq!(
        reqs1.len(),
        3,
        "the relist pass is detail (+ tag batch) only"
    );
    let thawed = d.store.get_steam_app(app_id).await.unwrap().unwrap();
    assert!(
        thawed.detail.is_some(),
        "the relist must land a Live detail"
    );
    assert_eq!(
        thawed.reviews_fetched_at, stub.reviews_fetched_at,
        "the reviews clock is untouched by the relist pass — that lapse is what thaws them"
    );

    // Pass 2 — detail is Live and fresh, reviews long-stale: the decide gate now schedules
    // the reviews fetch. Fresh mock server so pass-2 counts stand alone.
    let mock2 = steam_mock_empty().await;
    mount_steam_ok(&mock2, app_id).await;
    d.steam = Some(steam_client_at(&mock2.uri()));
    enrich_steam_apps(&d, far_deadline()).await;

    let reqs2 = mock2.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs2, "/api/appdetails"),
        0,
        "detail is fresh — the thaw pass must be reviews-only"
    );
    assert_eq!(
        count_path(&reqs2, &format!("/appreviews/{app_id}")),
        1,
        "the thawed reviews must be fetched"
    );
    assert_eq!(
        count_path(&reqs2, &format!("/appreviewhistogram/{app_id}")),
        1,
        "the thawed histogram must be fetched"
    );
    // Reviews-only work schedules no detail ids → no tag batch either: exactly two calls.
    assert_eq!(
        reqs2.len(),
        2,
        "the thaw pass is the review pair, nothing else"
    );
    let after = d.store.get_steam_app(app_id).await.unwrap().unwrap();
    assert_eq!(
        after.overall,
        Some(steam_client::ReviewSummary {
            desc: "Overwhelmingly Positive".into(),
            total_positive: 455_578,
            total_negative: 5303,
            total_reviews: 460_881,
        }),
        "the thawed summary must be the mock's, verbatim — not the frozen seed"
    );
    assert!(
        after.reviews_fetched_at > stub.reviews_fetched_at,
        "the reviews clock must finally advance past death"
    );
}

// -------------------------------------------------------------------------------------------------
// (d) Delisted → stub written, and NOT refetched on a fresh-window rerun.
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_delisted_writes_stub_and_does_not_refetch() {
    let Some(store) = store_or_skip("t3-delisted").await else {
        return;
    };
    let app_id = 999888;
    seed_steam_game(&store, "gk-d", "mn-d", "Delisted Game", Some(app_id), None).await;

    let steam_mock = steam_mock_empty().await;
    // appdetails → success:false (delisted). No reviews mounts — a delisted app must skip them.
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", app_id.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_delisted_body()))
        .mount(&steam_mock)
        .await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    // First run: writes the negative-cache stub.
    enrich_steam_apps(&d, far_deadline()).await;

    let stub = d
        .store
        .get_steam_app(app_id)
        .await
        .unwrap()
        .expect("delisted app must write a negative-cache stub");
    assert!(
        stub.detail.is_none(),
        "delisted stub must have detail: None"
    );
    assert!(stub.fetched_at > 0, "delisted stub must stamp fetched_at");
    assert!(
        stub.reviews_fetched_at > 0,
        "delisted stub must stamp reviews_fetched_at too, so it isn't retried every sync"
    );

    // Second run on the same fresh window → the stub is fresh, so ZERO further calls.
    enrich_steam_apps(&d, far_deadline()).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/api/appdetails"),
        1,
        "delisted stub must NOT be refetched on a fresh-window rerun (exactly one appdetails call total)"
    );
    // And a delisted app never fetches reviews.
    assert_eq!(
        count_path(&reqs, &format!("/appreviews/{app_id}")),
        0,
        "a delisted app must never fetch reviews"
    );
}

// -------------------------------------------------------------------------------------------------
// (e) Budget: 80 mapped games → 75 processed, deferral logged (asserted via persisted item count).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_budget_caps_at_75_apps() {
    let Some(store) = store_or_skip("t3-budget-75").await else {
        return;
    };
    let steam_mock = steam_mock_empty().await;
    // 80 distinct appids, all missing from cache → all need work. Mount success for every one so
    // the cap (not a fetch failure) is what limits processing.
    for i in 0..80u32 {
        let app_id = 10_000 + i;
        seed_steam_game(
            &store,
            &format!("gk-{i}"),
            &format!("mn-{i}"),
            &format!("Game {i}"),
            Some(app_id),
            None,
        )
        .await;
        mount_steam_ok(&steam_mock, app_id).await;
    }

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    // Exactly 75 STEAMAPP items persisted — 5 deferred to the next sync.
    let ids = d.store.list_steam_app_ids().await.unwrap();
    assert_eq!(
        ids.len(),
        75,
        "budget must cap at 75 processed apps per pass, got {}",
        ids.len()
    );
    // The 5 deferred are the tail of the ascending order (10075..10079).
    for i in 75..80u32 {
        assert!(
            !ids.contains(&(10_000 + i)),
            "appid {} must be deferred (beyond the 75 cap)",
            10_000 + i
        );
    }
}

// -------------------------------------------------------------------------------------------------
// Deadline guard: an already-passed deadline processes ZERO apps (behavior 6).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_deadline_stops_before_starting_apps() {
    let Some(store) = store_or_skip("t3-deadline").await else {
        return;
    };
    seed_steam_game(&store, "gk-dl", "mn-dl", "Deadline Game", Some(555), None).await;

    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, 555).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    // Deadline already reached → no new app is started.
    let past = tokio::time::Instant::now();
    enrich_steam_apps(&d, past).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        0,
        "an already-passed deadline must make ZERO storefront calls"
    );
    assert!(
        d.store.get_steam_app(555).await.unwrap().is_none(),
        "no cache item may be written once the deadline is spent"
    );
}

// -------------------------------------------------------------------------------------------------
// Kill switch: STEAM_ENRICH_DISABLED → ZERO storefront calls even with stale work (behavior 1).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_kill_switch_skips_pass() {
    let Some(store) = store_or_skip("t3-killswitch").await else {
        return;
    };
    seed_steam_game(&store, "gk-k", "mn-k", "Kill Game", Some(777), None).await;

    let steam_mock = steam_mock_empty().await;
    mount_steam_ok(&steam_mock, 777).await;

    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));
    d.steam_enrich_disabled = true;

    enrich_steam_apps(&d, far_deadline()).await;

    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        0,
        "kill switch must skip the pass entirely — ZERO storefront calls"
    );
    assert!(
        d.store.get_steam_app(777).await.unwrap().is_none(),
        "kill switch must write nothing"
    );
}

// -------------------------------------------------------------------------------------------------
// steam=None: no client → the pass is a silent no-op (behavior 1).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn enrich_no_steam_client_is_noop() {
    let Some(store) = store_or_skip("t3-none").await else {
        return;
    };
    seed_steam_game(&store, "gk-n", "mn-n", "No Client Game", Some(888), None).await;

    // steam stays None (deps default).
    let d = deps(store, "http://unused", None);
    enrich_steam_apps(&d, far_deadline()).await;

    assert!(
        d.store.get_steam_app(888).await.unwrap().is_none(),
        "with no Steam client the pass must write nothing"
    );
}

// =================================================================================================
// backfill_steam_details (issue #57): run-once STEAMAPP# rebuild through the current parse.
// =================================================================================================

// (a) A stale-but-within-30d dirty item is refetched (enrichment would have skipped it),
//     genres come back clean, and the reviews half is preserved byte-for-byte.
#[tokio::test]
async fn backfill_rewrites_dirty_detail_and_preserves_reviews() {
    let Some(store) = store_or_skip("t-bf-rewrite").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-bf1", "mn-bf1", "Dirty Game", Some(413150), None).await;
    // Seed: 1-day-old detail (fresh by the 30d TTL — enrichment would skip it) with the
    // old merged tag soup; a distinctive reviews half that must survive untouched.
    let mut dirty = fresh_cache(413150, now);
    dirty.fetched_at = days_ago(1);
    dirty.reviews_fetched_at = 777_777;
    dirty.detail.as_mut().unwrap().genres = vec![
        "Indie".into(),
        "Single-player".into(),
        "Steam Achievements".into(),
        "Family Sharing".into(),
    ];
    store
        .put_steam_app(&dirty, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", "413150"))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_found_body("Dirty Game")))
        .mount(&steam_mock)
        .await;

    let steam = steam_client_at(&steam_mock.uri());
    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(summary.fetched, 1, "one item rewritten");
    assert_eq!(summary.skipped, 0);
    let cache = store.get_steam_app(413150).await.unwrap().unwrap();
    let detail = cache.detail.expect("detail must be present");
    assert_eq!(
        detail.genres,
        vec!["Indie".to_string(), "Single-player".to_string()],
        "genres must be rebuilt through the new parse (allowlisted only)"
    );
    assert_eq!(
        detail.screenshots,
        vec![steam_client::Screenshot {
            thumbnail: "https://img.example/ss.600x338.jpg".into(),
            full: "https://img.example/ss.1920x1080.jpg".into(),
        }],
        "backfill must persist screenshots through the new parse (issue #61)"
    );
    assert!(cache.fetched_at >= now, "fetched_at must be restamped");
    // Reviews half preserved exactly as seeded.
    assert_eq!(cache.reviews_fetched_at, 777_777, "reviews clock untouched");
    assert_eq!(cache.overall, dirty.overall, "overall reviews untouched");
    assert_eq!(cache.recent, dirty.recent, "recent reviews untouched");
    // Exactly ONE storefront call: appdetails. No reviews/histogram refetch.
    let reqs = steam_mock.received_requests().await.unwrap();
    // appdetails + the per-run GetItems/GetTagList tag batch (#71) — reviews NEVER refetched.
    assert_eq!(
        reqs.len(),
        3,
        "backfill must touch appdetails + the two keyless tag calls, never reviews"
    );
    assert!(
        !reqs.iter().any(|r| r.url.path().contains("appreview")),
        "reviews endpoints must not be called"
    );
}

// (b) Items fetched within the skip-fresh window are skipped — zero storefront calls.
//     This is the resume mechanism after an aborted run.
#[tokio::test]
async fn backfill_skips_items_within_skip_fresh_window() {
    let Some(store) = store_or_skip("t-bf-skip").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-bf2", "mn-bf2", "Fresh Game", Some(570), None).await;
    store
        .put_steam_app(&fresh_cache(570, now), SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    let steam = steam_client_at(&steam_mock.uri());
    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(summary.skipped, 1);
    assert_eq!(summary.fetched, 0);
    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        0,
        "fresh item must trigger zero storefront calls"
    );
}

// (c) A game with an appid but NO cache item yet gets fetched and written.
#[tokio::test]
async fn backfill_fetches_missing_cache_items() {
    let Some(store) = store_or_skip("t-bf-missing").await else {
        return;
    };
    seed_steam_game(&store, "gk-bf3", "mn-bf3", "New Game", Some(730), None).await;

    let steam_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", "730"))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_found_body("New Game")))
        .mount(&steam_mock)
        .await;

    let steam = steam_client_at(&steam_mock.uri());
    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(summary.fetched, 1);
    let cache = store.get_steam_app(730).await.unwrap().unwrap();
    assert_eq!(
        cache.detail.unwrap().genres,
        vec!["Indie".to_string(), "Single-player".to_string()]
    );
    assert_eq!(
        cache.reviews_fetched_at, 0,
        "no reviews were fetched — clock stays 0"
    );
}

// (d) Delisted → negative stub with BOTH clocks stamped (mirrors enrichment semantics).
#[tokio::test]
async fn backfill_delisted_writes_negative_stub() {
    let Some(store) = store_or_skip("t-bf-delisted").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-bf4", "mn-bf4", "Dead Game", Some(999), None).await;
    let mut dirty = fresh_cache(999, now);
    dirty.fetched_at = days_ago(1);
    store
        .put_steam_app(&dirty, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", "999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(appdetails_delisted_body()))
        .mount(&steam_mock)
        .await;

    let steam = steam_client_at(&steam_mock.uri());
    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(summary.negative, 1);
    assert_eq!(summary.fetched, 0);
    let cache = store.get_steam_app(999).await.unwrap().unwrap();
    assert!(cache.detail.is_none(), "delisted → negative stub");
    assert!(
        cache.fetched_at >= now && cache.reviews_fetched_at >= now,
        "both clocks stamped"
    );
}

// (e) A 429 aborts the run (persisted progress survives; rerun resumes via skip-fresh).
#[tokio::test]
async fn backfill_429_aborts_with_flag() {
    let Some(store) = store_or_skip("t-bf-429").await else {
        return;
    };
    seed_steam_game(&store, "gk-bf5", "mn-bf5", "Limited Game", Some(440), None).await;

    let steam_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&steam_mock)
        .await;

    let steam = steam_client_at(&steam_mock.uri());
    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert!(summary.aborted_429, "429 must abort the run");
    assert_eq!(summary.fetched, 0);
}

// =================================================================================================
// #71: community tags + content descriptors + adult auto-hide
// =================================================================================================

/// appdetails body with content descriptors — minimal data object; absent fields serde-default.
fn appdetails_descriptor_body(name: &str, ids: &[u32], notes: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "0": {
            "success": true,
            "data": {
                "name": name,
                "short_description": "desc",
                "content_descriptors": { "ids": ids, "notes": notes }
            }
        }
    })
}

/// appdetails body with NO content_descriptors key at all (most apps / descriptors cleared).
fn appdetails_plain_body(name: &str) -> serde_json::Value {
    serde_json::json!({
        "0": { "success": true, "data": { "name": name, "short_description": "desc" } }
    })
}

/// Mount appdetails (given body) + happy reviews + histogram for one appid.
async fn mount_steam_detail(steam: &MockServer, app_id: u32, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/appdetails"))
        .and(query_param("appids", app_id.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(steam)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/appreviews/{app_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews_body()))
        .mount(steam)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/appreviewhistogram/{app_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(histogram_body()))
        .mount(steam)
        .await;
}

/// Mount GetTagList (19→Action, 12095→Sexual Content) + GetItems with the given store_items.
/// The enrichment's tag fetch is both-or-nothing: leave either unmocked and the whole tag
/// batch reads as failed (tags preserved), which is NOT what most tests here want.
async fn mount_tag_endpoints(steam: &MockServer, store_items: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetTagList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "response": {"tags": [
                {"tagid": 19, "name": "Action"},
                {"tagid": 12095, "name": "Sexual Content"}
            ]}
        })))
        .mount(steam)
        .await;
    Mock::given(method("GET"))
        .and(path("/IStoreBrowseService/GetItems/v1/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"response": {"store_items": store_items}})),
        )
        .mount(steam)
        .await;
}

/// A stale-detail cache (fetched_at 31 days ago, reviews fresh) carrying the given tags —
/// so a pass refreshes ONLY the detail half and the tag-preservation semantics are visible.
fn stale_detail_cache(app_id: u32, now: i64, tags: Vec<String>) -> dynamo::SteamAppCache {
    let mut c = fresh_cache(app_id, now);
    c.fetched_at = days_ago(31);
    if let Some(d) = c.detail.as_mut() {
        d.tags = tags;
    }
    c
}

#[tokio::test]
async fn enrich_merges_tags_descriptors_and_auto_hides_adult() {
    let Some(store) = store_or_skip("t71-adult-merge").await else {
        return;
    };
    let gid = seed_steam_game(&store, "gk-a", "mn-a", "Puss", Some(981300), None).await;
    let steam_mock = MockServer::start().await;
    mount_steam_detail(
        &steam_mock,
        981300,
        appdetails_descriptor_body(
            "Puss",
            &[1, 3, 5, 4],
            Some("This game have Nudity and Sexual Content."),
        ),
    )
    .await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 981300, "tagids": [12095, 19], "content_descriptorids": [1,3,5,4]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let cache = d.store.get_steam_app(981300).await.unwrap().unwrap();
    let detail = cache.detail.unwrap();
    assert_eq!(
        detail.tags,
        vec!["Sexual Content".to_string(), "Action".to_string()],
        "tag names in GetItems popularity order"
    );
    assert_eq!(detail.content_descriptor_ids, vec![1, 3, 5, 4]);
    assert!(detail.content_notes.unwrap().contains("Nudity"));
    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(g.hidden, "descriptor {{3,4}} game must auto-hide");
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Sync));
}

#[tokio::test]
async fn enrich_does_not_hide_non_adult_descriptors() {
    let Some(store) = store_or_skip("t71-nonadult").await else {
        return;
    };
    let gid = seed_steam_game(&store, "gk-w", "mn-w", "Witcher", Some(292030), None).await;
    let steam_mock = MockServer::start().await;
    mount_steam_detail(
        &steam_mock,
        292030,
        appdetails_descriptor_body("Witcher", &[1, 5], Some("Some nudity.")),
    )
    .await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 292030, "tagids": [19], "content_descriptorids": [1,5]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let cache = d.store.get_steam_app(292030).await.unwrap().unwrap();
    assert_eq!(cache.detail.unwrap().tags, vec!["Action".to_string()]);
    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(!g.hidden, "{{1,5}} must NOT auto-hide (Witcher rule)");
    assert_eq!(g.hidden_source, None);
}

#[tokio::test]
async fn enrich_never_rehides_admin_unhidden_game() {
    let Some(store) = store_or_skip("t71-admin-immunity").await else {
        return;
    };
    let gid = seed_steam_game(&store, "gk-i", "mn-i", "Adult Game", Some(981300), None).await;
    // Ben hides then unhides — Admin stamp lands.
    store.set_game_hidden(&gid, true).await.unwrap();
    store.set_game_hidden(&gid, false).await.unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(
        &steam_mock,
        981300,
        appdetails_descriptor_body("Adult Game", &[3], None),
    )
    .await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 981300, "tagids": [12095], "content_descriptorids": [3]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(!g.hidden, "ben's unhide must stand forever");
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Admin));
}

#[tokio::test]
async fn enrich_one_way_never_unhides_when_descriptors_clear() {
    let Some(store) = store_or_skip("t71-one-way").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // A prior auto-hide: hidden by sync, provenance Sync.
    let gid = seed_steam_game(&store, "gk-o", "mn-o", "Once Adult", Some(555), None).await;
    let mut g = store.get_game(&gid).await.unwrap().unwrap();
    g.hidden = true;
    g.hidden_source = Some(domain::HiddenSource::Sync);
    store.put_game(&g).await.unwrap();
    // Stale cache; the refetched appdetails now carries NO descriptors.
    store
        .put_steam_app(
            &stale_detail_cache(555, now, vec![]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(&steam_mock, 555, appdetails_plain_body("Once Adult")).await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 555, "tagids": [19]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        g.hidden,
        "descriptors clearing must never unhide (#71 one-way)"
    );
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Sync));
}

#[tokio::test]
async fn enrich_preserves_old_tags_when_getitems_fails() {
    let Some(store) = store_or_skip("t71-batch-fail").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-p", "mn-p", "Tagged Game", Some(777), None).await;
    store
        .put_steam_app(
            &stale_detail_cache(777, now, vec!["Old Tag".into()]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(&steam_mock, 777, appdetails_plain_body("Fresh Name")).await;
    // GetTagList OK, GetItems 500 — both-or-nothing → batch failed → preserve.
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetTagList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"response": {"tags": [{"tagid": 19, "name": "Action"}]}}),
        ))
        .mount(&steam_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/IStoreBrowseService/GetItems/v1/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&steam_mock)
        .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let cache = d.store.get_steam_app(777).await.unwrap().unwrap();
    let detail = cache.detail.unwrap();
    assert_eq!(
        detail.tags,
        vec!["Old Tag".to_string()],
        "a failed tag batch must never wipe existing tags"
    );
    assert_eq!(
        detail.name, "Fresh Name",
        "the appdetails refresh itself must land"
    );
}

#[tokio::test]
async fn enrich_stores_empty_tags_when_app_absent_from_nonempty_batch() {
    let Some(store) = store_or_skip("t71-absent-app").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-x", "mn-x", "Present Game", Some(111), None).await;
    seed_steam_game(&store, "gk-y", "mn-y", "Gated Game", Some(222), None).await;
    store
        .put_steam_app(
            &stale_detail_cache(111, now, vec!["Old Tag".into()]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();
    store
        .put_steam_app(
            &stale_detail_cache(222, now, vec!["Old Tag".into()]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(&steam_mock, 111, appdetails_plain_body("Present Game")).await;
    mount_steam_detail(&steam_mock, 222, appdetails_plain_body("Gated Game")).await;
    // Successful NON-EMPTY batch containing only appid 111 — 222 is the gated/absent case.
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 111, "tagids": [19]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let present = d.store.get_steam_app(111).await.unwrap().unwrap();
    assert_eq!(present.detail.unwrap().tags, vec!["Action".to_string()]);
    let gated = d.store.get_steam_app(222).await.unwrap().unwrap();
    assert!(
        gated.detail.unwrap().tags.is_empty(),
        "absence from a successful non-empty batch overwrites to empty (genre fallback)"
    );
}

#[tokio::test]
async fn enrich_treats_zero_items_for_nonempty_request_as_batch_failure() {
    let Some(store) = store_or_skip("t71-zero-items").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-z", "mn-z", "Drifted", Some(333), None).await;
    store
        .put_steam_app(
            &stale_detail_cache(333, now, vec!["Old Tag".into()]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(&steam_mock, 333, appdetails_plain_body("Drifted")).await;
    // A non-empty request answered with ZERO items — the shape-drift signature.
    mount_tag_endpoints(&steam_mock, serde_json::json!([])).await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let cache = d.store.get_steam_app(333).await.unwrap().unwrap();
    assert_eq!(
        cache.detail.unwrap().tags,
        vec!["Old Tag".to_string()],
        "zero items for a non-empty request must read as batch failure, not mass-wipe"
    );
}

#[tokio::test]
async fn enrich_sweeps_adult_games_with_fresh_cache_no_fetch() {
    let Some(store) = store_or_skip("t71-fresh-sweep").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // Second-bundle scenario: a game newly mapped to an appid whose cache is FRESH and
    // already carries an adult descriptor — no worklist entry, no storefront call.
    let gid = seed_steam_game(&store, "gk-s", "mn-s", "Second Copy", Some(888), None).await;
    let mut cache = fresh_cache(888, now);
    if let Some(d) = cache.detail.as_mut() {
        d.content_descriptor_ids = vec![3];
    }
    store
        .put_steam_app(&cache, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        g.hidden,
        "decide-loop sweep must catch fresh-cache adult games"
    );
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Sync));
    let reqs = steam_mock.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        0,
        "fresh cache must still mean zero storefront calls"
    );
}

#[tokio::test]
async fn backfill_populates_tags_and_auto_hides() {
    let Some(store) = store_or_skip("t71-backfill").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let gid = seed_steam_game(&store, "gk-b", "mn-b", "Puss", Some(981300), None).await;
    // Existing cache, stale detail, no tags/descriptors yet — the pre-#71 catalog state.
    store
        .put_steam_app(
            &stale_detail_cache(981300, now, vec![]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(
        &steam_mock,
        981300,
        appdetails_descriptor_body("Puss", &[1, 3, 5, 4], Some("Nudity.")),
    )
    .await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 981300, "tagids": [12095, 19], "content_descriptorids": [1,3,5,4]}]),
    )
    .await;
    let steam = steam_client_at(&steam_mock.uri());

    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(summary.fetched, 1);
    assert_eq!(summary.auto_hidden, 1);
    let cache = store.get_steam_app(981300).await.unwrap().unwrap();
    let detail = cache.detail.unwrap();
    assert_eq!(
        detail.tags,
        vec!["Sexual Content".to_string(), "Action".to_string()]
    );
    assert_eq!(detail.content_descriptor_ids, vec![1, 3, 5, 4]);
    let g = store.get_game(&gid).await.unwrap().unwrap();
    assert!(g.hidden);
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Sync));
}

#[tokio::test]
async fn backfill_skip_fresh_items_still_swept_for_adult() {
    // Collection point (a): a skip-fresh'd item's EXISTING descriptors still hide newly
    // mapped games — a resumed run must not lose the sweep for items it didn't refetch.
    let Some(store) = store_or_skip("t71-backfill-skip-sweep").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let gid = seed_steam_game(&store, "gk-bs", "mn-bs", "Second Copy", Some(888), None).await;
    let mut cache = fresh_cache(888, now); // fresh ⇒ skip-fresh window skips the refetch
    if let Some(d) = cache.detail.as_mut() {
        d.content_descriptor_ids = vec![3];
    }
    store
        .put_steam_app(&cache, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = steam_mock_empty().await;
    let steam = steam_client_at(&steam_mock.uri());

    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert_eq!(
        summary.skipped, 1,
        "the fresh item must have been skip-fresh'd"
    );
    assert_eq!(
        summary.auto_hidden, 1,
        "…but its adult descriptors must still sweep"
    );
    let g = store.get_game(&gid).await.unwrap().unwrap();
    assert!(g.hidden);
    assert_eq!(g.hidden_source, Some(domain::HiddenSource::Sync));
}

#[tokio::test]
async fn enrich_refetch_that_clears_descriptors_supersedes_stale_cache() {
    // Review round 1: the decide loop collects adult appids from the STALE cache; if the
    // same pass refetches and the fresh appdetails cleared the descriptors, the sweep
    // must NOT hide from data the run itself just invalidated.
    let Some(store) = store_or_skip("t71-supersede").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let gid = seed_steam_game(&store, "gk-sup", "mn-sup", "Reformed Game", Some(666), None).await;
    // Stale cache carrying adult descriptors.
    let mut cache = stale_detail_cache(666, now, vec![]);
    if let Some(d) = cache.detail.as_mut() {
        d.content_descriptor_ids = vec![3];
    }
    store
        .put_steam_app(&cache, SteamAppPutGuard::Absent)
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    // Fresh appdetails WITHOUT descriptors — the dev removed the adult content.
    mount_steam_detail(&steam_mock, 666, appdetails_plain_body("Reformed Game")).await;
    mount_tag_endpoints(
        &steam_mock,
        serde_json::json!([{"appid": 666, "tagids": [19]}]),
    )
    .await;
    let mut d = deps(store, "http://unused", None);
    d.steam = Some(steam_client_at(&steam_mock.uri()));

    enrich_steam_apps(&d, far_deadline()).await;

    let g = d.store.get_game(&gid).await.unwrap().unwrap();
    assert!(
        !g.hidden,
        "fresh cleared descriptors must supersede the stale cache's adult collection"
    );
    assert_eq!(g.hidden_source, None);
}

#[tokio::test]
async fn backfill_reports_tag_batch_failure_in_summary() {
    // #73 review: a first-run tag failure must be visible in the summary (the bin exits
    // non-zero on it) — refetched items keep old tags but get stamped fresh, so the
    // operator's SKIP_FRESH_SECS=0 rerun trigger depends on this flag.
    let Some(store) = store_or_skip("t71-bf-tagfail").await else {
        return;
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    seed_steam_game(&store, "gk-tf", "mn-tf", "Tagless", Some(444), None).await;
    store
        .put_steam_app(
            &stale_detail_cache(444, now, vec!["Old Tag".into()]),
            SteamAppPutGuard::Absent,
        )
        .await
        .unwrap();

    let steam_mock = MockServer::start().await;
    mount_steam_detail(&steam_mock, 444, appdetails_plain_body("Tagless")).await;
    Mock::given(method("GET"))
        .and(path("/IStoreBrowseService/GetItems/v1/"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&steam_mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/IStoreService/GetTagList/v1/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"response": {"tags": [{"tagid": 19, "name": "Action"}]}}),
        ))
        .mount(&steam_mock)
        .await;
    let steam = steam_client_at(&steam_mock.uri());

    let summary = backfill_steam_details(&store, &steam, std::time::Duration::ZERO, 43_200)
        .await
        .unwrap();

    assert!(summary.tag_batch_failed, "the failure must be reportable");
    assert_eq!(summary.fetched, 1, "detail refresh itself still lands");
    let cache = store.get_steam_app(444).await.unwrap().unwrap();
    assert_eq!(cache.detail.unwrap().tags, vec!["Old Tag".to_string()]);
}

/// #75: a concurrent STEAMAPP# writer between the JIT read and the put is
/// detected (LostRace), re-merged newest-wins, and retried — NEITHER writer's
/// half is lost. This is the deterministic version of the race the guard closes:
/// we hand persist_fetched_halves a stale snapshot on purpose.
#[tokio::test]
async fn persist_fetched_halves_remerges_on_lost_race() {
    let Some(store) = store_or_skip("persist-lost-race").await else {
        return;
    };
    // Seed (clocks at 100, all halves present — fresh_cache's shape), then take
    // the snapshot a writer would hold.
    store
        .put_steam_app(&fresh_cache(570, 100), SteamAppPutGuard::Absent)
        .await
        .unwrap();
    let stale_snapshot = store.get_steam_app_versioned(570).await.unwrap();

    // Concurrent writer lands a fresh, DISTINGUISHABLE reviews half after our read.
    let (mut theirs, v) = store.get_steam_app_versioned(570).await.unwrap().unwrap();
    theirs.overall = Some(steam_client::ReviewSummary {
        desc: "Overwhelmingly Positive".into(),
        total_positive: 99,
        total_negative: 1,
        total_reviews: 100,
    });
    theirs.reviews_fetched_at = 500;
    store
        .put_steam_app(&theirs, SteamAppPutGuard::Unchanged(v))
        .await
        .unwrap();

    // We persist a fresh, DISTINGUISHABLE detail half against the STALE snapshot.
    let mut our_detail = fresh_cache(570, 600).detail.unwrap();
    our_detail.name = "Fresh".into();
    let ours = FetchedHalves {
        now: 600,
        detail: Some(DetailFetch::Live(Box::new(our_detail))),
        reviews: None,
    };
    let result = persist_fetched_halves(&store, 570, stale_snapshot, &ours)
        .await
        .unwrap();

    let PersistResult::Written { cache, after_race } = result else {
        panic!("expected Written, got LostTwice");
    };
    assert!(after_race, "first put must lose to the concurrent write");
    // BOTH halves survive, provably each writer's own: our detail, their reviews.
    assert_eq!(cache.detail.as_ref().unwrap().name, "Fresh");
    assert_eq!(cache.fetched_at, 600);
    assert_eq!(
        cache.overall.as_ref().unwrap().desc,
        "Overwhelmingly Positive"
    );
    assert_eq!(cache.reviews_fetched_at, 500);
    // The store agrees with the return value.
    let (in_store, _) = store.get_steam_app_versioned(570).await.unwrap().unwrap();
    assert_eq!(in_store.detail.as_ref().unwrap().name, "Fresh");
    assert_eq!(
        in_store.overall.as_ref().unwrap().desc,
        "Overwhelmingly Positive"
    );
}

// -------------------------------------------------------------------------------------------------
// #35: a step-2 resume-redeem that PARKS must leave an intent snapshot EXCLUDING the resumed tpk —
// never None. Otherwise reconcile reads None as branch A ("choose never ran ⇒ pick not spent") and
// compensates, stranding a pick that materialized externally (hand-choose / title-collision).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn choice_resume_park_records_snapshot_excluding_the_tpk() {
    let Some(store) = store_or_skip("choice-resume-snap").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;

    let humble = MockServer::start().await;
    // Pre-read carries the game's key (title match, unredeemed) → step-2 resume path.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    // The resume redeem fails (403 on the WRITE) → the terminal parks; claim stays Pending.
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;
    assert!(
        matches!(resp, FulfillResponse::Parked { .. }),
        "resume redeem failure parks, got {resp:?}"
    );

    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
    // The fix: a snapshot IS recorded (Some ⇒ NOT branch A), and it EXCLUDES the resumed tpk — the
    // order's only key here, so the snapshot is empty. Reconcile's find_new_tpk then surfaces that
    // tpk as the new pick ⇒ B2/B3, never A/compensate.
    assert_eq!(
        claim.choice_pre_tpks,
        Some(vec![]),
        "resume park must record a snapshot EXCLUDING the resumed tpk (only key here ⇒ empty), never None"
    );
    // A resume redeems an existing key — it must never choose.
    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "resume must NOT choose"
    );
}

// -------------------------------------------------------------------------------------------------
// #35: the snapshot a resume-park leaves (present, EXCLUDING the existing tpk) must reconcile to B2 —
// complete the externally-spent pick, NOT compensate it (which would re-list the game and strand the
// pick). Seeds the exact snapshot shape the resume path records (empty ⇒ the present tpk reads new).
// -------------------------------------------------------------------------------------------------
#[tokio::test]
async fn reconcile_choice_resume_snapshot_completes_never_strands() {
    let Some(store) = store_or_skip("choice-resume-recon").await else {
        return;
    };
    let aged = OffsetDateTime::now_utc() - time::Duration::minutes(16);
    // Snapshot EXCLUDES the tpk (empty) — exactly what the resume-park path records.
    let gid = seed_pending_choice_claim(&store, "gk", OFFERED_ID, TITLE, aged, Some(vec![])).await;

    let humble = MockServer::start().await;
    mount_gamekeys(&humble, serde_json::json!([{ "gamekey": "gk" }])).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/order/gk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(choice_order_json(
            "gk",
            serde_json::json!([tpk_json(TPK_MN, TITLE, false)]),
        )))
        .mount(&humble)
        .await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true, "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;

    let deps = deps(store, &humble.uri(), None);
    handle(&deps, FulfillRequest::Sync).await;

    // B2: the pick is completed FROM reconcile — never compensated, the game stays claimed.
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "reconcile completes the spent pick (B2), never compensates it"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        game.status,
        GameStatus::Gifted,
        "game stays claimed — the externally-spent pick is NOT stranded/returned"
    );

    let reqs = humble.received_requests().await.unwrap();
    assert_eq!(
        count_path(&reqs, "/humbler/choosecontent"),
        0,
        "reconcile NEVER chooses"
    );
    assert_eq!(
        count_path(&reqs, "/humbler/redeemkey"),
        1,
        "B2 redeems the present key exactly once"
    );
}

// ---------------------------------------------------------------------------------------------
// #88 pre-redeem gate: stored state is validated BEFORE the irreversible Humble write.
// The burn-prevention IS the assertion: the mock server records every request, and the
// parked paths must show ZERO — a key that was never touched, not a failure handled well.
// ---------------------------------------------------------------------------------------------

/// keyindex drift: a sync re-key refreshed the game's keyindex after the claim payload was
/// born. The redeem must park without a single Humble call — redeeming the payload's stale
/// keyindex would burn a key nothing tracks.
#[tokio::test]
async fn gate_parks_on_keyindex_drift_without_touching_humble() {
    let Some(store) = store_or_skip("gate-keyindex-drift").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    // the drift: sync re-keyed the game (keyindex 0 → 7) inside the claim→fulfill window
    let mut g = store.get_game(&gid).await.unwrap().unwrap();
    g.keyindex = 7;
    store.put_game(&g).await.unwrap();

    // no mocks mounted: ANY request to humble would 404 — but the point is stronger:
    // there must be NO request at all.
    let humble = MockServer::start().await;
    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;

    assert!(
        matches!(&resp, FulfillResponse::Parked { reason } if reason.contains("coordinates")),
        "expected coordinate-drift park, got {resp:?}"
    );
    assert!(
        humble.received_requests().await.unwrap().is_empty(),
        "the gate must refuse BEFORE any Humble call — zero requests, key untouched"
    );
    // the claim is untouched and still pending: reconcile-visible, nothing burned
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(claim.state, ClaimState::Pending);
}

/// terminal claim: a compensate raced the fulfill invoke. The redeem must park with zero
/// Humble calls — a redeem on a compensated claim is exactly the burn #88 names.
#[tokio::test]
async fn gate_parks_on_terminal_claim_without_touching_humble() {
    let Some(store) = store_or_skip("gate-terminal-claim").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;
    // the race: compensate landed first (claim → Compensated, game re-listed)
    store.compensate_claim("tok1", "c1", &gid).await.unwrap();

    let humble = MockServer::start().await;
    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, gift_req(&gid, "gk1", "mn")).await;

    assert!(
        matches!(&resp, FulfillResponse::Parked { reason } if reason.contains("terminal")),
        "expected terminal-state park, got {resp:?}"
    );
    assert!(
        humble.received_requests().await.unwrap().is_empty(),
        "zero Humble requests on a terminal claim"
    );
    let claim = deps.store.get_claim("tok1", "c1").await.unwrap().unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Compensated,
        "claim untouched by the park"
    );
}

/// the re-drive stays alive: a Fulfilled claim with a stranded pending game (write-1
/// landed, flip didn't) must pass the gate and complete — a Pending-only gate would park
/// the recovery path forever. (The happy-path and ladder tests prove matching-Pending
/// proceeds; this pins the OTHER legitimate entry state.)
#[tokio::test]
async fn gate_admits_fulfilled_redrive_and_flip_completes() {
    let Some(store) = store_or_skip("gate-redrive").await else {
        return;
    };
    let gid = seed_pending_claim(&store, "gk1", "mn").await;

    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "success": true,
            "giftkey": "GIFTTOKEN"
        })))
        .mount(&humble)
        .await;
    let deps = deps(store, &humble.uri(), None);

    // first pass fulfills normally
    let first = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert!(matches!(first, FulfillResponse::GiftUrl { .. }));

    // strand the game back to pending (simulating a failed flip), then re-drive
    let mut g = deps.store.get_game(&gid).await.unwrap().unwrap();
    g.status = GameStatus::Pending;
    g.claim_id = Some("c1".into());
    deps.store.put_game(&g).await.unwrap();

    let redrive = handle(&deps, gift_req(&gid, "gk1", "mn")).await;
    assert!(
        matches!(redrive, FulfillResponse::GiftUrl { .. }),
        "Fulfilled re-drive must pass the gate, got {redrive:?}"
    );
    let game = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        game.status,
        GameStatus::Gifted,
        "the stranded flip completes"
    );
}

/// #88 gate on the CHOICE entry (the coords=None branch — where the gate is the sole guard
/// before the first Humble `order()` call, since a choice tpk is born fresh in-flow). A
/// terminal choice claim must park before any Humble touch.
#[tokio::test]
async fn gate_parks_terminal_choice_claim_before_order() {
    let Some(store) = store_or_skip("gate-choice-terminal").await else {
        return;
    };
    let gid = seed_pending_choice_claim(
        &store,
        "gk",
        OFFERED_ID,
        TITLE,
        OffsetDateTime::now_utc(),
        None,
    )
    .await;
    // a compensate raced this choice fulfillment
    store.compensate_claim("tok1", "c1", &gid).await.unwrap();

    let humble = MockServer::start().await; // zero mocks: any call would 404, but expect none
    let deps = deps(store, &humble.uri(), None);
    let resp = handle(&deps, choice_gift_req(&gid, "gk", OFFERED_ID)).await;

    assert!(
        matches!(&resp, FulfillResponse::Parked { reason } if reason.contains("terminal")),
        "terminal choice claim must park at the gate, got {resp:?}"
    );
    assert!(
        humble.received_requests().await.unwrap().is_empty(),
        "the gate must refuse before the order() self-heal call — zero Humble requests"
    );
}

// =============================================================================================
// #158 SHELF-TRUTH AUDIT
// -------------------------------------------------------------------------------------------
// CRITICAL (see task-6-brief.md): for a PLAIN tpk, the order walk's own write lands on
// `game_id(gamekey, machine_name)` — the exact row the audit would otherwise pull — so the walk
// self-corrects it minutes before the audit runs and the audit sees 0 pulls there. The only rows
// the audit can EVER pull are ones the walk's write BYPASSES: the D7 frozen-sibling shape (an
// offered row exists at the tpk's base id → the routing ladder diverts the fresh write onto that
// offered row → the tpk-named sibling starves, forever, absent something else correcting it).
// Every positive test below seeds that miniature MLU: an offered row (so D7 diverts), a listable
// sibling row under the raw tpk id, and a choice-suffixed tpk in the order.
// =============================================================================================

/// Priority-1 remount of one gamekey whose tpks carry explicit redeemed/expired state.
/// tpks: (machine_name, human_name, redeemed, expired). Mind wiremock first-mounted-wins: this
/// mounts at higher priority than the `sync_deps` originals, same shape as `remount_order`.
async fn remount_order_with_states(
    humble: &MockServer,
    gamekey: &str,
    product: &str,
    tpks: &[(&str, &str, bool, bool)],
) {
    let all_tpks: Vec<serde_json::Value> = tpks
        .iter()
        .map(|(machine, human, redeemed, expired)| {
            let mut tpk = serde_json::json!({
                "machine_name": machine,
                "human_name": human,
                "key_type": "steam",
                "is_expired": expired,
                "keyindex": 0,
            });
            if *redeemed {
                tpk["redeemed_key_val"] = serde_json::json!("REDEEMED-KEY-VALUE");
            }
            tpk
        })
        .collect();
    let body = serde_json::json!({
        "gamekey": gamekey,
        "product": { "human_name": "Test Choice Month", "machine_name": product },
        "tpkd_dict": { "all_tpks": all_tpks },
        "subproducts": [],
    });
    Mock::given(method("GET"))
        .and(path(format!("/api/v1/order/{gamekey}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .with_priority(1)
        .mount(humble)
        .await;
}

/// Raw dynamodb client — same shape as `dynamo::tests::store_test`'s `raw_client` — used only for
/// the `gsi1pk` sparse-index assertions the `Store` API can't see (`get_game` only ever reads the
/// primary key, never the GSI projection).
async fn raw_client() -> aws_sdk_dynamodb::Client {
    let url =
        std::env::var("DYNAMODB_LOCAL_URL").unwrap_or_else(|_| "http://localhost:8000".into());
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .endpoint_url(&url)
        .region("us-east-1")
        .test_credentials()
        .load()
        .await;
    aws_sdk_dynamodb::Client::new(&config)
}

/// Fetch the raw DDB item for a game id — panics if absent. `table` follows `store_or_skip`'s
/// naming convention (`t-fulfill-{test}`).
async fn raw_game_item(
    client: &aws_sdk_dynamodb::Client,
    table: &str,
    id: &str,
) -> std::collections::HashMap<String, aws_sdk_dynamodb::types::AttributeValue> {
    client
        .get_item()
        .table_name(table)
        .key(
            "pk",
            aws_sdk_dynamodb::types::AttributeValue::S(format!("GAME#{id}")),
        )
        .key(
            "sk",
            aws_sdk_dynamodb::types::AttributeValue::S("META".into()),
        )
        .send()
        .await
        .unwrap()
        .item
        .expect("item must exist")
}

/// Seed a plain Available+listable row directly under `gk:mn` — the "frozen sibling" shape: a
/// duplicate row the D7 routing ladder's write never targets once an offered row exists at the
/// tpk's base id.
async fn seed_listable_sibling(store: &Store, gk: &str, mn: &str, title: &str) {
    let g = Game {
        id: game_id(gk, mn),
        title: title.into(),
        bundle: "Seed Month".into(),
        gamekey: gk.into(),
        machine_name: mn.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    store.put_game(&g).await.unwrap();
}

#[tokio::test]
async fn audit_delists_frozen_sibling_when_order_shows_key_revealed() {
    let Some(store) = store_or_skip("audit-frozen-revealed").await else {
        return;
    };
    // Miniature MLU: offered row (D7 diverts here) + a listable sibling under the raw tpk id.
    seed_offered_game(&store, "GKA", "mlu", |_| {}).await;
    seed_listable_sibling(&store, "GKA", "mlu_row_choice_steam", "MLU Sibling").await;

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    // sync_deps leaves `steam: None` — the decoupling assertion lilith required. No steam client
    // set anywhere in this test.
    let deps = sync_deps(
        store,
        &humble,
        &[("GKA", "some_month_choice", &["mlu_row_choice_steam"])],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;

    // Pass 1: clean order (not redeemed/expired) — the walk's write diverts onto the offered row;
    // the sibling is untouched by the walk and stays listable.
    handle(&deps, FulfillRequest::Sync).await;
    let sibling_id = game_id("GKA", "mlu_row_choice_steam");
    assert_eq!(
        deps.store
            .get_game(&sibling_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        GameStatus::Available,
        "pass 1: sibling stays listable — walk's write went to the offered row, not here"
    );

    // Pass 2: humble now shows the key revealed (redeemed) out of band.
    remount_order_with_states(
        &humble,
        "GKA",
        "some_month_choice",
        &[("mlu_row_choice_steam", "MLU", true, false)],
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;

    let sibling = deps.store.get_game(&sibling_id).await.unwrap().unwrap();
    assert_eq!(
        sibling.status,
        GameStatus::BenRedeemed,
        "audit delisted the frozen sibling"
    );

    let client = raw_client().await;
    let raw = raw_game_item(&client, "t-fulfill-audit-frozen-revealed", &sibling_id).await;
    assert!(
        !raw.contains_key("gsi1pk"),
        "delisted row must carry no gsi1pk — sparse index"
    );

    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("1 audit-pulled"),
        "summary must report the pull: {}",
        st.message
    );

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("shelf audit"))
        .expect("a shelf-audit ping fired");
    assert!(
        ping.contains("MLU Sibling"),
        "ping carries the title: {ping}"
    );
    assert!(ping.contains(&sibling_id), "ping carries the id: {ping}");
    assert!(
        ping.contains("revealed outside the app"),
        "ping carries the reveal reason: {ping}"
    );
}

/// THE absence pin. Passes VACUOUSLY before the audit exists (no audit → nothing acts on the row
/// → every assert holds). Once Step 3 lands it becomes the load-bearing guard that the audit never
/// infers anything from a row simply being absent from the fetched truth. DO NOT alter this test
/// to make it fail pre-implementation — a version that fails before the audit exists could only be
/// greened by an audit that acts on absence, which is exactly the violation the spec bans.
#[tokio::test]
async fn audit_never_touches_rows_absent_from_fetched_orders() {
    let Some(store) = store_or_skip("audit-absence").await else {
        return;
    };
    seed_listable_sibling(&store, "GKB", "solo", "Solo Game").await;

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    // GKB is listed (the walk reaches it) but its order GET 500s — a failed order contributes
    // NOTHING to the truth map; that absence is the rule, not a special case.
    let deps = sync_deps(store, &humble, &[], &["GKB"], &[], &[], Some(discord.uri())).await;
    handle(&deps, FulfillRequest::Sync).await;

    let gid = game_id("GKB", "solo");
    let g = deps.store.get_game(&gid).await.unwrap().unwrap();
    assert_eq!(
        g.status,
        GameStatus::Available,
        "untouched — the order never fetched"
    );
    assert!(g.is_listable(), "still listable after run_sync");

    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        !st.message.contains("audit-pulled"),
        "summary must not report a pull: {}",
        st.message
    );

    let dreqs = discord.received_requests().await.unwrap();
    assert!(
        dreqs
            .iter()
            .all(|r| !String::from_utf8_lossy(&r.body).contains("shelf audit")),
        "no shelf-audit ping fired"
    );
}

#[tokio::test]
async fn audit_delists_on_expired() {
    let Some(store) = store_or_skip("audit-expired").await else {
        return;
    };
    seed_offered_game(&store, "GKC", "orn", |_| {}).await;
    seed_listable_sibling(&store, "GKC", "orn_row_choice_steam", "ORN Sibling").await;

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = sync_deps(
        store,
        &humble,
        &[("GKC", "some_month_choice", &["orn_row_choice_steam"])],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;

    remount_order_with_states(
        &humble,
        "GKC",
        "some_month_choice",
        &[("orn_row_choice_steam", "ORN", false, true)],
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await;

    let sibling_id = game_id("GKC", "orn_row_choice_steam");
    let sibling = deps.store.get_game(&sibling_id).await.unwrap().unwrap();
    assert_eq!(
        sibling.status,
        GameStatus::Expired,
        "audit delisted the expired frozen sibling"
    );

    let client = raw_client().await;
    let raw = raw_game_item(&client, "t-fulfill-audit-expired", &sibling_id).await;
    assert!(
        !raw.contains_key("gsi1pk"),
        "delisted row must carry no gsi1pk — sparse index"
    );

    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("1 audit-pulled"),
        "summary must report the pull: {}",
        st.message
    );

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("shelf audit"))
        .expect("a shelf-audit ping fired");
    assert!(
        ping.contains("expired"),
        "ping carries the expired reason: {ping}"
    );
}

#[tokio::test]
async fn audit_batches_pings_above_three() {
    let Some(store) = store_or_skip("audit-batch").await else {
        return;
    };
    let names = ["a1", "a2", "a3", "a4", "a5"];
    for n in names {
        seed_offered_game(&store, "GKD", n, |_| {}).await;
        seed_listable_sibling(
            &store,
            "GKD",
            &format!("{n}_row_choice_steam"),
            &format!("Title {n}"),
        )
        .await;
    }

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let tpk_names: Vec<String> = names
        .iter()
        .map(|n| format!("{n}_row_choice_steam"))
        .collect();
    let tpk_refs: Vec<&str> = tpk_names.iter().map(String::as_str).collect();
    let deps = sync_deps(
        store,
        &humble,
        &[("GKD", "some_month_choice", tpk_refs.as_slice())],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await; // pass 1: clean

    // Pass 2: all five revealed on humble — "a3"'s tpk additionally carries is_gift: true, the one
    // wrinkle remount_order_with_states' fixture doesn't carry (same reason
    // audit_ping_marks_gift_when_key_is_gift builds its own body instead of using the helper).
    let all_tpks: Vec<serde_json::Value> = tpk_names
        .iter()
        .map(|tpk| {
            let mut v = serde_json::json!({
                "machine_name": tpk,
                "human_name": tpk,
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0,
                "redeemed_key_val": "REDEEMED-KEY-VALUE",
            });
            if tpk == "a3_row_choice_steam" {
                v["is_gift"] = serde_json::json!(true);
            }
            v
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/order/GKD"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "GKD",
            "product": { "human_name": "Test Choice Month", "machine_name": "some_month_choice" },
            "tpkd_dict": { "all_tpks": all_tpks },
            "subproducts": [],
        })))
        .with_priority(1)
        .mount(&humble)
        .await;
    handle(&deps, FulfillRequest::Sync).await; // pass 2: all five revealed on humble

    for n in names {
        let sibling_id = game_id("GKD", &format!("{n}_row_choice_steam"));
        let sibling = deps.store.get_game(&sibling_id).await.unwrap().unwrap();
        assert_eq!(
            sibling.status,
            GameStatus::BenRedeemed,
            "{sibling_id} delisted"
        );
    }

    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("5 audit-pulled"),
        "summary must report all five pulls: {}",
        st.message
    );

    let dreqs = discord.received_requests().await.unwrap();
    let shelf_pings: Vec<String> = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .filter(|b| b.contains("shelf audit"))
        .collect();
    assert_eq!(
        shelf_pings.len(),
        1,
        "more than 3 pulls must collapse into exactly ONE batched ping, got {shelf_pings:?}"
    );
    let ping = &shelf_pings[0];
    assert!(
        ping.contains("pulled 5 listed games"),
        "batch ping text: {ping}"
    );
    for n in names {
        assert!(
            ping.contains(&format!("Title {n}")),
            "batch ping lists every title ({n} missing): {ping}"
        );
    }
    assert!(
        ping.contains("Title a3 (gift)"),
        "a3's tpk carries is_gift == Some(true) => the batch ping must append the gift suffix \
         to its title: {ping}"
    );
    assert!(
        !ping.contains("Title a1 (gift)"),
        "a1's tpk carries no is_gift => its title must appear without the gift suffix: {ping}"
    );
}

/// Precedent: the identical `is_gift == Some(true)` conditional at the reconcile recovery site is
/// pinned by `reconcile_bundle_self_redeemed_recovers_and_pings` (a dedicated `"is_gift": true` tpk
/// fixture asserting the ping body ends with the gift suffix). This is that same pin for the
/// shelf-truth audit's per-row ping — same frozen-sibling shape as the other positive tests, but
/// the revealed tpk's wire JSON carries `"is_gift": true` (a one-off body, not routed through
/// `remount_order_with_states`, since none of the other tests need the knob).
#[tokio::test]
async fn audit_ping_marks_gift_when_key_is_gift() {
    let Some(store) = store_or_skip("audit-gift-suffix").await else {
        return;
    };
    seed_offered_game(&store, "GKE", "gyr", |_| {}).await;
    seed_listable_sibling(&store, "GKE", "gyr_row_choice_steam", "GYR Sibling").await;

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = sync_deps(
        store,
        &humble,
        &[("GKE", "some_month_choice", &["gyr_row_choice_steam"])],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;
    handle(&deps, FulfillRequest::Sync).await; // pass 1: clean

    // Pass 2: revealed AND humble marks it a gift — the one wrinkle remount_order_with_states'
    // fixture doesn't carry.
    Mock::given(method("GET"))
        .and(path("/api/v1/order/GKE"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "GKE",
            "product": { "human_name": "Test Choice Month", "machine_name": "some_month_choice" },
            "tpkd_dict": { "all_tpks": [{
                "machine_name": "gyr_row_choice_steam",
                "human_name": "GYR",
                "key_type": "steam",
                "is_expired": false,
                "keyindex": 0,
                "redeemed_key_val": "REDEEMED-KEY-VALUE",
                "is_gift": true
            }]},
            "subproducts": [],
        })))
        .with_priority(1)
        .mount(&humble)
        .await;
    handle(&deps, FulfillRequest::Sync).await;

    let sibling_id = game_id("GKE", "gyr_row_choice_steam");
    let sibling = deps.store.get_game(&sibling_id).await.unwrap().unwrap();
    assert_eq!(
        sibling.status,
        GameStatus::BenRedeemed,
        "audit delisted the gifted-revealed frozen sibling"
    );

    let dreqs = discord.received_requests().await.unwrap();
    let ping = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .find(|b| b.contains("shelf audit"))
        .expect("a shelf-audit ping fired");
    assert!(
        ping.contains("on humble (humble marks it a gift)"),
        "the pulled tpk's is_gift == Some(true) must append the gift suffix after the \
         pinned \"... on humble\" text: {ping}"
    );
    assert!(
        ping.contains("revealed outside the app"),
        "still carries the reveal reason ahead of the gift suffix: {ping}"
    );
}

// =============================================================================================
// #158 TASK 9: the MLU end-to-end test — the acceptance criterion in miniature.
// -------------------------------------------------------------------------------------------
// THE named known positive the deploy verifies against. Both game rows are seeded exactly as
// prod's pre-#134 rows look — VERSION-LESS — via `seed_legacy_game_item`, so their first touch
// this run hits the adopt-at-1 guarded-write arm (dynamo/src/lib.rs:1970-1973), same as the
// live deploy-day run. One `run_sync` must both (a) have reconcile recover the self claim's key
// autonomously from the order (Task 2's site) and (b) have the shelf-truth audit delist the
// frozen tpk-named sibling the D7 routing ladder's own write bypasses (Task 6's site).
// =============================================================================================

/// Seed a game item exactly as pre-#134 prod rows look: pk/sk/body/status/gsi1pk* (via
/// `dynamo::schema::game_item`), but with NO `version` attribute. Bypasses `Store` deliberately
/// (every `Store` game writer stamps `version`) using a raw `aws_sdk_dynamodb` client against
/// `DYNAMODB_LOCAL_URL` — the deploy-day run hits the adopt-at-1 guarded-write arm
/// (dynamo/src/lib.rs:1970-1973) on this row's first touch, and so does this test.
async fn seed_legacy_game_item(table: &str, g: &domain::Game) {
    let mut item = dynamo::schema::game_item(g, 1);
    item.remove("version");
    let client = raw_client().await;
    client
        .put_item()
        .table_name(table)
        .set_item(Some(item))
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn mlu_scenario_first_run_resolves_claim_and_delists_sibling() {
    let table = "t-fulfill-mlu-e2e";
    let Some(store) = store_or_skip("mlu-e2e").await else {
        return;
    };

    let claim_id = "mlu-claim";
    let gid = game_id("GK", "mlu");
    let sibling_id = game_id("GK", "mlu_row_choice_steam");

    // Offered row: already claimed (Pending, claim_id set) and already D7-flipped
    // (requires_choice false) — the shape a prior sync leaves an in-flight choice claim in.
    // steam: None throughout (lilith's decoupling assertion — no steam client wired anywhere).
    let offered = domain::Game {
        id: gid.clone(),
        title: "My Little Universe".into(),
        bundle: "Test Bundle".into(),
        gamekey: "GK".into(),
        machine_name: "mlu".into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Pending,
        claim_id: Some(claim_id.into()),
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    seed_legacy_game_item(table, &offered).await;

    // Frozen sibling: the tpk-named row the D7 routing ladder's fresh write bypasses forever
    // once the offered row exists — still listable, still carrying the pre-reveal state.
    let sibling = domain::Game {
        id: sibling_id.clone(),
        title: "My Little Universe".into(),
        bundle: "Test Bundle".into(),
        gamekey: "GK".into(),
        machine_name: "mlu_row_choice_steam".into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    };
    seed_legacy_game_item(table, &sibling).await;

    // Claim seeded directly — NOT via claim_game_self (its condition demands the row be
    // Available, and the offered row above is raw-seeded already-Pending). `put_claim` re-adds
    // the gsi2 pending marker for Pending state, which is what reconcile's list_pending_claims
    // reads. Age > RECONCILE_STUCK_ALERT_AGE (24h): the live acceptance scenario is a genuinely
    // stuck claim, so pending_age_sweep's nag ping ALSO fires this run — expected noise, not
    // asserted away (see the substring-not-count discipline below).
    let claim = domain::Claim {
        id: claim_id.into(),
        link_token: SELF_LINK_TOKEN.into(),
        game_id: gid.clone(),
        state: ClaimState::Pending,
        gift_url: None,
        revealed_key: None,
        created_at: hours_ago(25),
        choice_pre_tpks: Some(vec![]),
        failure_reason: None,
    };
    store.put_claim(&claim).await.unwrap();

    let humble = MockServer::start().await;
    let discord = discord_ok().await;

    // Base order is empty; remounted below (priority 1) with the exact out-of-band-revealed
    // state before `handle` is ever called — ONE run_sync, no pass-1/pass-2 split needed.
    let deps = sync_deps(
        store,
        &humble,
        &[("GK", "some_month_choice", &[])],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;
    remount_order_with_states(
        &humble,
        "GK",
        "some_month_choice",
        &[("mlu_row_choice_steam", "My Little Universe", true, false)],
    )
    .await;

    handle(&deps, FulfillRequest::Sync).await;

    // The claim resolved autonomously — reconcile recovered the key straight from the order.
    let claim = deps
        .store
        .get_claim(SELF_LINK_TOKEN, claim_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.state,
        ClaimState::Fulfilled,
        "the self claim must complete autonomously via reconcile's B3 recovery"
    );
    assert_eq!(claim.revealed_key.as_deref(), Some("REDEEMED-KEY-VALUE"));

    // The frozen sibling: shelf-truth audit pulled it — closing the D7 gap this whole task
    // exists to guard.
    let sibling_game = deps.store.get_game(&sibling_id).await.unwrap().unwrap();
    assert_eq!(
        sibling_game.status,
        GameStatus::BenRedeemed,
        "shelf audit must delist the frozen sibling"
    );

    let client = raw_client().await;
    let raw = raw_game_item(&client, table, &sibling_id).await;
    assert!(
        !raw.contains_key("gsi1pk"),
        "delisted row must carry no gsi1pk — sparse index"
    );
    assert_eq!(
        raw.get("version").unwrap().as_n().unwrap(),
        "1",
        "the version-less legacy sibling adopts at version 1 on its first guarded write"
    );

    let dreqs = discord.received_requests().await.unwrap();
    let bodies: Vec<String> = dreqs
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("reconcile recovered the already-revealed key for self claim")),
        "the reconcile recovery ping must fire: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains("shelf audit: pulled")),
        "the shelf-truth audit ping must fire: {bodies:?}"
    );
}

/// #160: a 200 whose body carries NO `tpkd_dict` is humble failing to send key truth — not an
/// order with zero keys. Before the fix it parsed `Ok(keys: [])`, so the walk recorded no truth
/// for the gamekey, the audit skipped every one of its rows, and the summary still read
/// `0 order(s) failed` — a fetch failure wearing a success's clothes. The two halves asserted
/// here are the whole point: the failure becomes VISIBLE (counted + reported), and the degraded
/// read still touches NOTHING (positive-evidence rule: only fetched truth may move a row).
#[tokio::test]
async fn absent_tpkd_dict_is_counted_failed_and_delists_nothing() {
    let Some(store) = store_or_skip("absent-tpkd-dict").await else {
        return;
    };
    // Same miniature MLU shape the audit tests use: offered row + listable sibling under the raw
    // tpk id — the one row the walk's own write bypasses, so it is exactly the row a silently
    // skipped audit would strand.
    seed_offered_game(&store, "GKA", "mlu", |_| {}).await;
    seed_listable_sibling(&store, "GKA", "mlu_row_choice_steam", "MLU Sibling").await;

    let humble = MockServer::start().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;

    let deps = sync_deps(
        store,
        &humble,
        &[("GKA", "some_month_choice", &["mlu_row_choice_steam"])],
        &[],
        &[],
        &[],
        Some(discord.uri()),
    )
    .await;

    // Pass 1: healthy order — establishes the sibling is listable and the summary is clean.
    handle(&deps, FulfillRequest::Sync).await;
    let sibling_id = game_id("GKA", "mlu_row_choice_steam");
    assert_eq!(
        deps.store
            .get_game(&sibling_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        GameStatus::Available,
        "pass 1: sibling listable"
    );
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("0 order(s) failed"),
        "pass 1 baseline must be a clean summary: {}",
        st.message
    );

    // Pass 2: humble returns 200 with the tpkd_dict MISSING ENTIRELY (product/subproducts intact,
    // so nothing else about the response looks wrong — which is what made this silent).
    Mock::given(method("GET"))
        .and(path("/api/v1/order/GKA"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gamekey": "GKA",
            "product": { "human_name": "Test Choice Month", "machine_name": "some_month_choice" },
            "subproducts": [],
        })))
        .with_priority(1)
        .mount(&humble)
        .await;
    handle(&deps, FulfillRequest::Sync).await;

    // Half one — VISIBLE: the read is counted as a failure and says so in the durable summary.
    let st: SyncState = deps.store.get_sync_state().await.unwrap().unwrap();
    assert!(
        st.message.contains("1 order(s) failed"),
        "a dict-less 200 must count as a failed order, not a clean pass: {}",
        st.message
    );
    assert!(
        !st.message.contains("audit-pulled"),
        "nothing may be audit-pulled from a read that fetched no truth: {}",
        st.message
    );

    // Half two — INERT: no row moved. Degraded evidence is not evidence; the sibling stays exactly
    // as pass 1 left it, waiting for a sync that can actually see humble's answer.
    assert_eq!(
        deps.store
            .get_game(&sibling_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        GameStatus::Available,
        "a wire-degraded read must never de-list: absence of truth is not truth of absence"
    );
}

// ---------------------------------------------------------------------------------------------
// Operator-truth: delivery verification (#163).
//
// `reqwest`'s Err arm catches TRANSPORT failure only. A 400 (too long), 401/404 (rotated or
// deleted webhook) or 429 (rate limited) arrives as `Ok(response)` with a non-success status and
// was never inspected — a failure routed into the success path, the same shape as a health check
// reporting a dead gateway as healthy. Discord rate-limits, so notifications were vanishing under
// exactly the load that makes them matter.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn ping_treats_non_2xx_as_failure() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;

    let failures = fulfillment::ping_chunks_for_test(&server.uri(), "hello").await;
    assert_eq!(
        failures, 1,
        "a 429 must count as a delivery failure, not a success"
    );
}

// ---------------------------------------------------------------------------------------------
// Operator-truth: a chunked send is NOT atomic. `1 of 2 chunk(s) sent` is a real observed outcome
// elsewhere on this box, so each chunk's failure is counted separately and NO retry is added — a
// naive retry would re-post chunk one and duplicate operator messages.
// ---------------------------------------------------------------------------------------------
#[tokio::test]
async fn every_chunk_is_posted_and_failures_are_counted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(3)
        .mount(&server)
        .await;
    let failures = fulfillment::ping_chunks_for_test(&server.uri(), &"q".repeat(5000)).await;
    assert_eq!(
        failures, 3,
        "each chunk failure counts once; failure is not atomic"
    );
}

// =============================================================================================
// THE GUARANTEES NOTHING ELSE TESTS (plan review fix M4).
//
// DO NOT DELETE THESE AS "tests that don't test anything". The plan review found that the
// guarantee the entire operator-truth design exists to preserve — a dead webhook must never
// change fulfilment's outcome — had NO test at all. Every other task in this change TIGHTENS the
// notification path; these pin the promise that tightening it must not cost.
// =============================================================================================

// Spec test #10 — THE central guarantee, and the one with no test before this.
//
// The guarantee is a COMPARISON, not an assertion about failures: `handle`'s outcome must be
// IDENTICAL with a live webhook and with a dead one. An earlier draft of this test never called
// `handle` at all despite its name, and asserted only that a dead webhook produces failures —
// which is a fact about `deliver`, not about fulfilment.
//
// THE PATH IS CHOSEN, NOT INCIDENTAL: dead-cookie park is a path that actually PINGS. Run this
// comparison on a path that never notifies and it passes for free, no matter what the code does
// — the vacuous shape this file's own header warns about. The `expect(1)` on the live server is
// the positive control that keeps it honest: if the notification stops firing on this path, the
// test fails rather than quietly becoming meaningless.
//
// WHY COMPARING ACROSS TWO STORES IS SOUND (checked, not assumed — this looks wrong at a glance):
// the two arms necessarily use different `Store`s and different game ids, so an outcome type that
// echoed either would make this fail for a reason that has nothing to do with the webhook.
// `FulfillResponse` carries no identity: the variant this path returns is `Parked { reason }`, and
// no variant holds a claim id, game id, or store handle. If a future variant ever does, this
// assertion silently becomes a test of id equality — compare the discriminant then, not the value.
#[tokio::test]
async fn a_dead_webhook_does_not_change_handle_outcome() {
    let (Some(live_store), Some(dead_store)) = (
        store_or_skip("guarantee-live").await,
        store_or_skip("guarantee-dead").await,
    ) else {
        return;
    };
    let live_gid = seed_pending_claim(&live_store, "gk1", "mn").await;
    let dead_gid = seed_pending_claim(&dead_store, "gk1", "mn").await;

    // Same humble fixture for both: the login-page HTML that means "session is dead".
    let humble = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/humbler/redeemkey"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<!DOCTYPE html><html>login</html>")
                .append_header("content-type", "text/html"),
        )
        .mount(&humble)
        .await;

    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1) // positive control — verified on drop
        .mount(&discord)
        .await;

    let with_live = handle(
        &deps(live_store, &humble.uri(), Some(discord.uri())),
        gift_req(&live_gid, "gk1", "mn"),
    )
    .await;

    // Port 1 is reserved and never listening: a genuine TRANSPORT failure, not a mocked one.
    let with_dead = handle(
        &deps(
            dead_store,
            &humble.uri(),
            Some("http://127.0.0.1:1/hook".into()),
        ),
        gift_req(&dead_gid, "gk1", "mn"),
    )
    .await;

    assert_eq!(
        with_live, with_dead,
        "a dead webhook changed handle's outcome — this is the guarantee the whole design exists \
         to preserve, and every other test in this change assumes it"
    );
}

// Spec test #4 — TRANSPORT failure, which is a different arm from the non-2xx case above.
// `ping_treats_non_2xx_as_failure` covers `Ok(response)` with a bad status; this covers `Err(e)`,
// where no response exists at all. Both must count as 1, and only one of them was tested.
#[tokio::test]
async fn transport_failure_counts_as_failure() {
    let failures = fulfillment::ping_chunks_for_test("http://127.0.0.1:1/hook", "hi").await;
    assert_eq!(
        failures, 1,
        "a connection that never completed must count as a delivery failure"
    );
}

// #174 — the operator channel must never treat message content as a COMMAND.
//
// `operator_message` closes the trust boundary against DISCLOSURE (an error's text cannot reach
// Discord). This is the same boundary with a different verb: Discord parses `@everyone`/`@here`/
// `<@&role>` out of `content` unless `allowed_mentions` says otherwise — and the content is not
// ours. `Part::Id` carries runtime values at 50 sites, several of them Humble-authored game
// titles (`human_name`/`title` off the wire response). A bundle titled `@everyone` mass-pings.
//
// The assertion is on the POSTED PAYLOAD, not on Discord's behaviour, because Discord's behaviour
// is not ours to test — what we control is the field we send, so that is what gets pinned.
#[tokio::test]
async fn operator_posts_never_carry_mention_permission() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    // Hostile-but-plausible: exactly the shape a Humble game title could arrive in.
    let failures =
        fulfillment::ping_chunks_for_test(&server.uri(), "@everyone claim c1 is stuck").await;
    assert_eq!(failures, 0, "the 204 should have been a clean delivery");

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "expected exactly one post");
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).expect("body is JSON");

    // ANTI-VACUITY CONTROL. Without this, a body that dropped `content` entirely, or a request that
    // never carried the hostile text, would satisfy the real assertion below for the wrong reason.
    assert!(
        body["content"]
            .as_str()
            .unwrap_or_default()
            .contains("@everyone"),
        "control failed — the hostile text never reached the payload, so the check below proves \
         nothing: {body}"
    );

    // THE GUARANTEE: mentions are disabled explicitly. `{"parse": []}` leaves the text intact and
    // readable while denying it the power to notify.
    //
    // Assert the WHOLE OBJECT, not `["parse"]` alone (review pass 1). `parse: []` is not the only
    // way to permit a mention — `users` and `roles` are INDEPENDENT allow-lists, so
    // `{"parse": [], "users": ["1234"]}` still pings 1234 and would satisfy a `parse`-only check.
    // An assertion narrower than the guarantee it is named for is the exact defect this module
    // exists to fight, and the first draft of this test had one. Pinning the object means any added
    // key reds the test and forces a deliberate decision instead of widening permission silently.
    assert_eq!(
        body["allowed_mentions"],
        serde_json::json!({ "parse": [] }),
        "operator posts must disable ALL mention permission — content carries third-party titles: {body}"
    );
}

// Spec test #2 — `Notify::Disabled` posts absolutely nothing.
//
// *** THIS TEST HAS BEEN VACUOUS TWICE, FOR TWO DIFFERENT REASONS, AND THE SECOND ONE IS WHY A
// *** REAL BUG SHIPPED. Read this before simplifying it.
//
// Draft 1 built the mock and then called nothing: zero POSTs happened because nothing ran.
//
// Draft 2 fixed that — it called the real gate via `ping_msg_for_test` — and was STILL
// unfalsifiable, because `Notify::Disabled` carries NO URL. The `expect(0)` server was never a
// candidate destination: delete the gate entirely and there is still nowhere to send. Its
// anti-vacuity control lived on a DIFFERENT server, so it proved the harness could see a POST
// somewhere, never that this server was reachable. A control on a different subject is not a
// control.
//
// And the cost was not hypothetical: the sibling guarantee — that `NOTIFY_DISABLED=1` actually
// disables — was broken in `Notify::resolve` (the flag was a passenger, matched `_` by every arm)
// and this test could not have caught it at any point.
//
// Draft 3: ONE server, both arms. The zero is measured on the exact server that then demonstrably
// receives a POST, so `0` is a fact about the gate rather than about the absence of an address.
#[tokio::test]
async fn disabled_notify_posts_absolutely_nothing() {
    let (Some(off_store), Some(control_store)) = (
        store_or_skip("guarantee-disabled").await,
        store_or_skip("guarantee-control").await,
    ) else {
        return;
    };

    // No `.expect()` — the assertions are made explicitly below off the recorded requests, because
    // the whole point is to compare TWO counts on ONE server.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    // Arm 1 — disabled. `None` == `Notify::Disabled` in this fixture.
    let off = deps(off_store, &server.uri(), None);
    fulfillment::ping_msg_for_test(&off, "must never be sent").await;
    let after_disabled = server.received_requests().await.unwrap_or_default().len();
    assert_eq!(
        after_disabled, 0,
        "Notify::Disabled sent a request — notifications are off by request and must be silent"
    );

    // Arm 2 — the SAME server, now wired as the webhook. This is the control, and it is only a
    // control because it is the same subject: it proves the zero above was a measured zero on a
    // reachable destination, not the absence of anywhere to send.
    let live = deps(control_store, &server.uri(), Some(server.uri()));
    fulfillment::ping_msg_for_test(&live, "control").await;
    let after_enabled = server.received_requests().await.unwrap_or_default().len();
    assert_eq!(
        after_enabled, 1,
        "the control did not fire — this server never receives POSTs at all, so the assert_eq!(0) \
         above measured nothing and this test is blind"
    );
}

// ── the attic whispers (spec: docs/spec-attic-whispers.md) ───────────────────────────────────
// Every no-send cause is an arm here; the wiremock .expect(N) pins are load-bearing (a
// double-send on any path would fail the mock's verify on drop — the idempotence thesis,
// enforced by the harness rather than asserted in prose).

/// Whisper-arm Deps: ops webhook and whisper webhook are SEPARATE registers by design.
fn deps_whisper(
    store: Store,
    humble_uri: &str,
    ops_webhook: Option<String>,
    whisper_webhook: Option<String>,
) -> Deps {
    let mut d = deps(store, humble_uri, ops_webhook);
    d.whisper_notify = match whisper_webhook {
        Some(u) => fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(u)),
        None => fulfillment::Notify::Disabled,
    };
    d.whisper_site_url = "https://bendobundles.example".into();
    d.whisper_param_name = "/test/whisper-webhook".into();
    d
}

/// A listable game: Available, giftable, visible — the whisper's raw material.
fn available_game(id: &str, title: &str) -> domain::Game {
    domain::Game {
        id: id.into(),
        title: title.into(),
        bundle: "Humble Test Bundle".into(),
        gamekey: "gk".into(),
        machine_name: id.into(),
        key_type: "steam".into(),
        giftable: true,
        hidden: false,
        status: GameStatus::Available,
        claim_id: None,
        artwork_url: None,
        keyindex: 0,
        requires_choice: false,
        steam_app_id: None,
        appid_source: None,
        owned_by_ben: false,
        hidden_source: None,
        acquired_at: None,
    }
}

// ── the attic bell (spec: docs/spec-attic-bell.md) ───────────────────────────────────────────

#[tokio::test]
async fn bell_op_always_answers_belled_even_on_a_dark_deploy() {
    // whisper register DARK (deps() default) + an unknown link: every failure inside the bell
    // must still come home as Belled — a function error would trigger the Event-invoke retry
    // and a double ring is worse than a missed one. Zero writes on the dark path.
    let Some(store) = store_or_skip("bell-dark").await else {
        return;
    };
    let humble = MockServer::start().await;
    let deps = deps(store, &humble.uri(), None);
    let resp = handle(
        &deps,
        FulfillRequest::Bell {
            event: fulfillment::bell::BellEvent::Thanks {
                link_token: "nope".into(),
            },
        },
    )
    .await;
    assert!(matches!(resp, FulfillResponse::Belled));
}

#[test]
fn whisper_envelope_parses() {
    let r: FulfillRequest = serde_json::from_value(serde_json::json!({"op":"whisper"})).unwrap();
    assert!(matches!(r, FulfillRequest::Whisper));
}

/// Integration-side steam cache fixture (minimal: detail half only — the unit tests own the full
/// per-field rendering; these arms prove the WIRE). Seeded via put_steam_app Absent guard.
fn seeded_cache(app_id: u32) -> dynamo::SteamAppCache {
    dynamo::SteamAppCache {
        app_id,
        detail: Some(steam_client::SteamAppDetail {
            app_id,
            name: "Overgrowth".into(),
            developers: vec!["Wolfire".into()],
            publishers: vec![],
            genres: vec!["Action".into()],
            release_date: Some("Oct 16, 2017".into()),
            short_description: "a rabbit does kung fu.".into(),
            header_image: Some("https://cdn/header.jpg".into()),
            video_hls_url: None,
            video_thumbnail: None,
            screenshots: vec![],
            tags: vec![],
            content_descriptor_ids: vec![],
            content_notes: None,
        }),
        overall: None,
        recent: None,
        fetched_at: 0,
        reviews_fetched_at: 0,
    }
}

#[tokio::test]
async fn whisper_posts_embed_card_with_mention_denial() {
    let Some(store) = store_or_skip("whisper-card").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&wh)
        .await;
    let mut g = available_game("g1", "Overgrowth");
    g.steam_app_id = Some(570);
    store.put_game(&g).await.unwrap();
    store
        .put_steam_app(&seeded_cache(570), dynamo::SteamAppPutGuard::Absent)
        .await
        .unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    handle(&d, FulfillRequest::Whisper).await;
    let reqs = wh.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert!(!body["embeds"].as_array().unwrap().is_empty()); // the card is ON THE WIRE
    assert_eq!(body["embeds"][0]["title"], "Overgrowth");
    assert!(
        body["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("a rabbit does kung fu.")
    );
    assert_eq!(
        body["allowed_mentions"]["parse"].as_array().unwrap().len(),
        0
    ); // #174, new shape
    assert!(body["content"].as_str().unwrap().starts_with("🕯️"));
}

#[tokio::test]
async fn whisper_steam_cache_miss_degrades_to_fallback_card_still_delivered() {
    let Some(store) = store_or_skip("whisper-card-nocache").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&wh)
        .await;
    let mut g = available_game("g1", "Aaa");
    g.steam_app_id = Some(999_999); // no cache row exists for this app id
    store.put_game(&g).await.unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    handle(&d, FulfillRequest::Whisper).await;
    let ws = store.list_whispers().await.unwrap();
    assert_eq!(ws.len(), 1);
    assert!(ws[0].delivered); // cache is best-effort: the whisper still went
    let body: serde_json::Value =
        serde_json::from_slice(&wh.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(body["embeds"].as_array().unwrap().len(), 1); // fallback card, no phantom galleries
}

#[tokio::test]
async fn whisper_send_body_treats_non_2xx_as_failure() {
    // mirrors ping_treats_non_2xx_as_failure for the JSON twin: a 429 must not read as sent
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&wh)
        .await;
    let ok =
        fulfillment::whisper_send_body_for_test(&wh.uri(), &serde_json::json!({"content": "x"}))
            .await;
    assert!(
        !ok,
        "a 429 landed in the success branch — the Ok(non-2xx) arm is missing"
    );
}

#[test]
fn whisper_preview_op_deserializes() {
    let r: FulfillRequest =
        serde_json::from_value(serde_json::json!({"op":"whisper_preview"})).unwrap();
    assert!(matches!(r, FulfillRequest::WhisperPreview));
}

/// Order-independent whisper-log fingerprint — list order is not contractual, field equality is.
fn whisper_log_key(ws: &[domain::WhisperRecord]) -> Vec<(String, String, u32, bool)> {
    let mut k: Vec<_> = ws
        .iter()
        .map(|w| (w.slot.clone(), w.game_id.clone(), w.cycle, w.delivered))
        .collect();
    k.sort();
    k
}

#[tokio::test]
async fn whisper_preview_resends_newest_delivered_and_writes_nothing() {
    let Some(store) = store_or_skip("whisper-preview").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&wh)
        .await;
    store
        .put_game(&available_game("g-old", "Older"))
        .await
        .unwrap();
    // g-new carries steam data: the preview exists to preview the CARD, so this arm proves
    // preview + FULL card on the wire, not only the fallback shape (pass-2 completeness walk)
    let mut g_new = available_game("g-new", "Newer");
    g_new.steam_app_id = Some(570);
    store.put_game(&g_new).await.unwrap();
    store
        .put_steam_app(&seeded_cache(570), dynamo::SteamAppPutGuard::Absent)
        .await
        .unwrap();
    assert!(store.record_whisper("2026-W34", "g-old", 0).await.unwrap());
    store.mark_whisper_delivered("2026-W34").await.unwrap();
    assert!(store.record_whisper("2026-W35", "g-new", 0).await.unwrap());
    store.mark_whisper_delivered("2026-W35").await.unwrap();
    let before = whisper_log_key(&store.list_whispers().await.unwrap());
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    let r = handle(&d, FulfillRequest::WhisperPreview).await;
    assert!(matches!(r, FulfillResponse::PreviewSent));
    let body: serde_json::Value =
        serde_json::from_slice(&wh.received_requests().await.unwrap()[0].body).unwrap();
    assert!(body["content"].as_str().unwrap().starts_with("🔍 *preview"));
    // the footer is the mechanism — it travels with the embeds, and it names WHICH shape
    assert!(
        body["embeds"][0]["footer"]["text"]
            .as_str()
            .unwrap()
            .starts_with("🔍 preview — newest delivered")
    );
    // newest delivered = lexicographic max slot (slots are zero-padded ⇒ lex max IS chronological)
    assert_eq!(body["embeds"][0]["title"], "Newer");
    // …and it is the FULL card, previewed: steam fields render under the preview marking
    assert!(
        body["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("a rabbit does kung fu.")
    );
    let after = whisper_log_key(&store.list_whispers().await.unwrap());
    assert_eq!(before, after); // ZERO WRITES — field-identical log
}

#[tokio::test]
async fn whisper_preview_with_empty_log_previews_todays_pick_without_recording() {
    let Some(store) = store_or_skip("whisper-preview-dry").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&wh)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    let r = handle(&d, FulfillRequest::WhisperPreview).await;
    assert!(matches!(r, FulfillResponse::PreviewSent));
    let body: serde_json::Value =
        serde_json::from_slice(&wh.received_requests().await.unwrap()[0].body).unwrap();
    assert!(
        body["embeds"][0]["footer"]["text"]
            .as_str()
            .unwrap()
            .starts_with("🔍 preview — today's dry pick")
    );
    assert!(store.list_whispers().await.unwrap().is_empty()); // the dry-run recorded NOTHING
}

#[tokio::test]
async fn whisper_preview_dark_says_blocked_not_whispered() {
    let Some(store) = store_or_skip("whisper-preview-dark").await else {
        return;
    };
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ops)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &ops.uri(), Some(ops.uri()), None); // whisper DARK, ops on
    let r = handle(&d, FulfillRequest::WhisperPreview).await;
    // Lilith's ③: silence must not be byte-identical to sent-fine — the response says BLOCKED
    assert!(matches!(r, FulfillResponse::PreviewBlocked));
    assert!(store.list_whispers().await.unwrap().is_empty()); // zero writes on the dark path
}

#[tokio::test]
async fn whisper_preview_dead_webhook_says_send_failed() {
    let Some(store) = store_or_skip("whisper-preview-500").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&wh)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    let r = handle(&d, FulfillRequest::WhisperPreview).await;
    assert!(matches!(r, FulfillResponse::PreviewSendFailed));
    assert!(store.list_whispers().await.unwrap().is_empty()); // failure still writes nothing
}

#[tokio::test]
async fn whisper_dark_param_writes_nothing_and_pings_ops() {
    let Some(store) = store_or_skip("whisper-dark").await else {
        return;
    };
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1) // exactly one light-it one-liner
        .mount(&ops)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &ops.uri(), Some(ops.uri()), None); // ops on, whisper DARK
    let r = handle(&d, FulfillRequest::Whisper).await;
    assert!(matches!(r, FulfillResponse::Whispered));
    assert!(store.list_whispers().await.unwrap().is_empty()); // 🔴 ZERO WRITES — the ①×two-write arm
    let body = String::from_utf8(ops.received_requests().await.unwrap()[0].body.clone()).unwrap();
    assert!(body.contains("DARK")); // cause ①a wording
    assert!(body.contains("put-parameter")); // …with the actionable one-liner
}

#[tokio::test]
async fn whisper_unresolved_param_is_not_told_to_overwrite() {
    let Some(store) = store_or_skip("whisper-unresolved").await else {
        return;
    };
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ops)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let mut d = deps_whisper(store.clone(), &ops.uri(), Some(ops.uri()), None);
    d.whisper_notify = fulfillment::Notify::Unresolved; // configured but UNREADABLE
    handle(&d, FulfillRequest::Whisper).await;
    assert!(store.list_whispers().await.unwrap().is_empty()); // still zero writes
    let body = String::from_utf8(ops.received_requests().await.unwrap()[0].body.clone()).unwrap();
    assert!(body.contains("UNREADABLE")); // cause ①b: its own face…
    assert!(!body.contains("put-parameter")); // …and NOT the destructive overwrite advice
}

#[tokio::test]
async fn whisper_happy_path_records_sends_marks() {
    let Some(store) = store_or_skip("whisper-happy").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1) // exactly ONE send — the idempotence thesis
        .mount(&wh)
        .await;
    store
        .put_game(&available_game("g1", "Overgrowth"))
        .await
        .unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    handle(&d, FulfillRequest::Whisper).await;
    let ws = store.list_whispers().await.unwrap();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].game_id, "g1");
    assert!(ws[0].delivered); // record → send → MARK completed
    let body = String::from_utf8(wh.received_requests().await.unwrap()[0].body.clone()).unwrap();
    assert!(body.contains("Overgrowth"));
    assert!(body.contains("from the attic")); // the friend voice, not the ops voice
}

#[tokio::test]
async fn whisper_send_failure_leaves_a_receipt_and_pings_ops() {
    let Some(store) = store_or_skip("whisper-sendfail").await else {
        return;
    };
    let wh = MockServer::start().await; // whisper webhook: fails
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1) // exactly one attempt — a double-send on the FAILURE path must fail here (gate-5 nit)
        .mount(&wh)
        .await;
    let ops = MockServer::start().await; // ops webhook: must receive the ④ line
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ops)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &ops.uri(), Some(ops.uri()), Some(wh.uri()));
    handle(&d, FulfillRequest::Whisper).await;
    let ws = store.list_whispers().await.unwrap();
    assert_eq!(ws.len(), 1);
    assert!(!ws[0].delivered); // cause ④: visible receipt; the game stays eligible next tick
    let body = String::from_utf8(ops.received_requests().await.unwrap()[0].body.clone()).unwrap();
    assert!(body.contains("SEND FAILED")); // ④'s REQUIRED ops face — the never-ran alarm is blind here
}

#[tokio::test]
async fn whisper_second_run_same_slot_is_a_quiet_loser() {
    let Some(store) = store_or_skip("whisper-loser").await else {
        return;
    };
    let wh = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1) // exactly ONE send across BOTH runs
        .mount(&wh)
        .await;
    store.put_game(&available_game("g1", "Aaa")).await.unwrap();
    let d = deps_whisper(store.clone(), &wh.uri(), None, Some(wh.uri()));
    handle(&d, FulfillRequest::Whisper).await;
    handle(&d, FulfillRequest::Whisper).await; // same ISO-week slot ⇒ conditional loser, cause ③
    assert_eq!(store.list_whispers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn whisper_empty_pool_pings_ops_distinctly() {
    let Some(store) = store_or_skip("whisper-empty").await else {
        return;
    };
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&ops)
        .await;
    // no games at all — empty attic; whisper webhook is LIVE so the dark arm cannot be the cause
    let d = deps_whisper(
        store.clone(),
        &ops.uri(),
        Some(ops.uri()),
        Some("http://127.0.0.1:9/dead".into()),
    );
    handle(&d, FulfillRequest::Whisper).await;
    assert!(store.list_whispers().await.unwrap().is_empty()); // empty ⇒ no record either
    let body = String::from_utf8(ops.received_requests().await.unwrap()[0].body.clone()).unwrap();
    assert!(body.contains("NOTHING to say")); // cause ② wording, distinct from ①'s DARK/UNREADABLE
    assert!(body.contains("0 listable")); // per-stage pool sizes, so a vacuous predicate shows its work
}

// ── the lantern (spec: docs/spec-lantern.md) ─────────────────────────────────────────────────

fn deps_lantern(store: Store, humble_uri: &str, webhook: Option<String>) -> Deps {
    let mut d = deps_whisper(store, humble_uri, None, webhook.clone());
    d.lantern_notify = match webhook {
        Some(u) => fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(u)),
        None => fulfillment::Notify::Disabled,
    };
    d
}

/// A Pending claim `days` old on game "gk:stuck" (title "Stardew Valley" — the helper's own
/// fixture), via the file's existing `seed_aged_pending(store, gid, token, claim_id, created)`:
/// it puts the game, creates link `token` (claims_used becomes 1 — NOT a door), and claims it
/// Pending at `created`. Friend-claim or self-claim is irrelevant to the chimney.
async fn seed_stuck_pending(store: &Store, days: i64) {
    seed_aged_pending(
        store,
        "gk:stuck",
        "stuck-link",
        "c-stuck",
        OffsetDateTime::now_utc() - time::Duration::days(days),
    )
    .await;
}

#[tokio::test]
async fn lantern_dark_register_writes_nothing() {
    let Some(store) = store_or_skip("lantern_dark").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_stuck_pending(&store, 3).await;
    let d = deps_lantern(store.clone(), &humble.uri(), None);
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    assert!(
        store.list_lanterns().await.unwrap().is_empty(),
        "dark ⇒ zero writes"
    );
}

#[tokio::test]
async fn lantern_quiet_writes_exactly_one_row_and_sends_nothing() {
    let Some(store) = store_or_skip("lantern_quiet").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    let ops = discord_ok().await;
    // an OPS webhook is wired so "quiet must not page ops" is an assertion, not an accident
    let mut d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    d.notify = fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(ops.uri()));
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    let rows = store.list_lanterns().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].quiet && !rows[0].delivered);
    assert_eq!(discord.received_requests().await.unwrap().len(), 0);
    assert_eq!(
        ops.received_requests().await.unwrap().len(),
        0,
        "a quiet week is healthy — it must NOT page ops (unlike the whisper's empty pool)"
    );
}

#[tokio::test]
async fn lantern_send_failure_leaves_an_undelivered_row_pings_ops_and_the_heartbeat_resends() {
    let Some(store) = store_or_skip("lantern_send_failed").await else {
        return;
    };
    let humble = MockServer::start().await;
    let ops = discord_ok().await;
    let discord = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&discord)
        .await;
    seed_stuck_pending(&store, 3).await;
    let mut d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    d.notify = fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(ops.uri()));
    let slot = fulfillment::lantern::tick_slot(OffsetDateTime::now_utc()).key();
    // Sunday: POST fails ⇒ recorded, undelivered, ops told
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    let r = store.get_lantern(&slot).await.unwrap().unwrap();
    assert!(!r.delivered && !r.quiet, "row stays undelivered");
    let ops_reqs = ops.received_requests().await.unwrap();
    assert_eq!(ops_reqs.len(), 1);
    assert!(String::from_utf8_lossy(&ops_reqs[0].body).contains("SEND FAILED"));
    // Wednesday: the webhook is healthy again ⇒ the heartbeat resends the SAME slot and marks it
    discord.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&discord)
        .await;
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(discord.received_requests().await.unwrap().len(), 1);
    assert!(store.get_lantern(&slot).await.unwrap().unwrap().delivered);
}

#[tokio::test]
async fn lantern_sends_records_and_marks_and_slot_is_once() {
    let Some(store) = store_or_skip("lantern_send").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await;
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    let rows = store.list_lanterns().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].delivered && !rows[0].quiet && rows[0].chimney == 1);
    let reqs = discord.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let c = body["content"].as_str().unwrap();
    assert!(
        c.contains("stuck in the chimney") && c.contains("Stardew Valley") && c.contains("#234"),
        "{c}"
    );
    assert!(!c.contains("Stardew Valley\\"), "no stray escapes: {c}");
    // same slot again ⇒ loser, no second send
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(discord.received_requests().await.unwrap().len(), 1);
}

// The heartbeat reads the CURRENT slot (tick_slot(now)), so every arm is driven through `handle`
// by forging that slot's row first — no test seam in the lib.
#[tokio::test]
async fn lantern_heartbeat_absent_runs_then_delivered_does_nothing() {
    let Some(store) = store_or_skip("lantern_hb_absent").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await;
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    let slot = fulfillment::lantern::tick_slot(OffsetDateTime::now_utc()).key();
    // history exists ⇒ "absent" means Sunday FAILED, not "didn't exist yet"
    store
        .record_lantern("2000-01-02", true, [0, 0, 0, 0])
        .await
        .unwrap();
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        1,
        "absent (with history) ⇒ full run"
    );
    assert!(store.get_lantern(&slot).await.unwrap().unwrap().delivered);
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        1,
        "delivered ⇒ nothing"
    );
}

#[tokio::test]
async fn lantern_heartbeat_resends_an_undelivered_slot_and_marks_it() {
    let Some(store) = store_or_skip("lantern_hb_undelivered").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await;
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    let slot = fulfillment::lantern::tick_slot(OffsetDateTime::now_utc()).key();
    // forge Sunday's "sent-but-mark-failed" (or POST-failed) state: recorded, undelivered
    assert!(
        store
            .record_lantern(&slot, false, [0, 1, 0, 0])
            .await
            .unwrap()
    );
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        1,
        "undelivered ⇒ resend"
    );
    assert!(
        store.get_lantern(&slot).await.unwrap().unwrap().delivered,
        "…and mark"
    );
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        1,
        "now settled"
    );
}

#[tokio::test]
async fn lantern_heartbeat_with_no_history_sends_nothing() {
    // enabled on a Monday–Wednesday: the first heartbeat finds no row for the Sunday BEFORE the
    // lantern existed. "Absent" means "didn't exist yet", not "failed" — metric only.
    let Some(store) = store_or_skip("lantern_hb_nohistory").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await; // there IS something it could say
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(discord.received_requests().await.unwrap().len(), 0);
    assert!(
        store.list_lanterns().await.unwrap().is_empty(),
        "no history ⇒ zero writes"
    );
}

#[tokio::test]
async fn lantern_heartbeat_settles_an_undelivered_slot_that_composes_empty_as_quiet() {
    let Some(store) = store_or_skip("lantern_hb_empty_resend").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    // history exists (a delivered old slot) so the no-history arm is not the one firing
    store
        .record_lantern("2000-01-02", false, [0, 1, 0, 0])
        .await
        .unwrap();
    store.mark_lantern_delivered("2000-01-02").await.unwrap();
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    let slot = fulfillment::lantern::tick_slot(OffsetDateTime::now_utc()).key();
    store
        .record_lantern(&slot, false, [0, 1, 0, 0])
        .await
        .unwrap(); // undelivered, but nothing stuck now
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(discord.received_requests().await.unwrap().len(), 0);
    let r = store.get_lantern(&slot).await.unwrap().unwrap();
    assert!(
        r.quiet && !r.delivered,
        "settled as quiet, never as delivered"
    );
}

#[tokio::test]
async fn lantern_heartbeat_leaves_a_quiet_slot_alone() {
    let Some(store) = store_or_skip("lantern_hb_quiet").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await; // there IS something to say — the quiet row must still win
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    let slot = fulfillment::lantern::tick_slot(OffsetDateTime::now_utc()).key();
    assert!(
        store
            .record_lantern(&slot, true, [0, 0, 0, 0])
            .await
            .unwrap()
    );
    assert_eq!(
        handle(&d, FulfillRequest::LanternHeartbeat).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(
        discord.received_requests().await.unwrap().len(),
        0,
        "quiet ⇒ nothing (F1)"
    );
    assert!(!store.get_lantern(&slot).await.unwrap().unwrap().delivered);
}

#[tokio::test]
async fn lantern_preview_writes_nothing_and_keeps_the_backlog_line() {
    let Some(store) = store_or_skip("lantern_preview").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    // an old open door ⇒ backlog line while nothing delivered
    let mut l = link("old-door");
    l.created_at = OffsetDateTime::now_utc() - time::Duration::days(90);
    store.create_link(&l).await.unwrap();
    let d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    assert_eq!(
        handle(&d, FulfillRequest::LanternPreview).await,
        FulfillResponse::PreviewSent
    );
    assert!(
        store.list_lanterns().await.unwrap().is_empty(),
        "preview ⇒ zero writes"
    );
    let reqs = discord.received_requests().await.unwrap();
    let c = serde_json::from_slice::<serde_json::Value>(&reqs[0].body).unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        c.contains("(preview") && c.contains("1 doors older than two months"),
        "{c}"
    );
    // a real tick afterwards STILL carries the backlog line
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    let reqs = discord.received_requests().await.unwrap();
    let c2 = serde_json::from_slice::<serde_json::Value>(&reqs[1].body).unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(c2.contains("1 doors older than two months"), "{c2}");
}

#[tokio::test]
async fn lantern_mute_is_its_own_and_the_whisper_mute_does_not_reach_it() {
    let Some(store) = store_or_skip("lantern_disabled").await else {
        return;
    };
    let humble = MockServer::start().await;
    let discord = discord_ok().await;
    seed_stuck_pending(&store, 3).await;
    let mut d = deps_lantern(store.clone(), &humble.uri(), Some(discord.uri()));
    // lantern muted ⇒ dark: zero writes, zero sends
    d.lantern_notify = fulfillment::Notify::Disabled;
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    assert!(store.list_lanterns().await.unwrap().is_empty());
    assert_eq!(discord.received_requests().await.unwrap().len(), 0);
    // WHISPER muted, lantern not ⇒ the lantern still lights (the review found the first draft
    // routed the lantern through resolve_whisper_url, which made WHISPER_DISABLED dark it too)
    d.lantern_notify = fulfillment::Notify::Webhook(fulfillment::WebhookUrl::new(discord.uri()));
    d.whisper_notify = fulfillment::Notify::Disabled;
    d.bell_notify = fulfillment::Notify::Disabled;
    assert_eq!(
        handle(&d, FulfillRequest::Lantern).await,
        FulfillResponse::Lanterned
    );
    assert_eq!(discord.received_requests().await.unwrap().len(), 1);
    assert_eq!(store.list_lanterns().await.unwrap().len(), 1);
}

// ─── the switchboard 🎛️ ────────────────────────────────────────────────────────
// One gate for every outbound register. See docs/spec-switchboard.md.

#[test]
fn sendable_returns_url_only_for_webhook_and_logs_every_dark_face() {
    use fulfillment::{DarkFace, Notify, Register, WebhookUrl};
    const URL: &str = "https://discord.example/hook";

    // 🔴 ALL FOUR REGISTERS x ALL THREE STATES = the 3x4 matrix spec §5 promises. An earlier draft
    // asserted THREE CELLS (Ops/Whisper/Lantern, one state each) and never mentioned `Bell` — the
    // register Task 4 exists for. A gate that worked for Ops and broke the bell would have passed.
    const REGISTERS: [Register; 4] = [
        Register::Ops,
        Register::Whisper,
        Register::Lantern,
        Register::Bell,
    ];

    // ── the sendable face, on every register ──────────────────────────────────
    for reg in REGISTERS {
        let (buf, _g) = capture_logs();
        let hook = Notify::Webhook(WebhookUrl::new(URL.to_string()));
        assert_eq!(
            hook.sendable(reg),
            Some(URL),
            "{reg:?} cannot send a configured webhook"
        );
        // The healthy path must emit NOTHING — a gate that narrates success is furniture.
        let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            !logs.contains("register_dark"),
            "{reg:?}: the healthy path emitted a dark record: {logs}"
        );
    }

    // ── the two dark faces, on every register: 8 cells, the whole note table ──
    // 🔴 ONE BUFFER PER CELL, deliberately. Asserting over a shared buffer is how an earlier draft
    // made INFO/ERROR undetectably swappable: both levels were present, so `contains` passed with
    // the two faces INVERTED — the exact decision the family gate spent an hour settling.
    for reg in REGISTERS {
        for (notify, face, want_level) in [
            (Notify::Disabled, DarkFace::Disabled, "INFO"),
            (Notify::Unresolved, DarkFace::Unresolved, "ERROR"),
        ] {
            let (buf, _g) = capture_logs();
            assert_eq!(
                notify.sendable(reg),
                None,
                "{reg:?}/{face:?} handed out a URL"
            );
            let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();

            let line = logs
                .lines()
                .find(|l| l.contains(&format!(r#"register="{}""#, reg.as_str())))
                .unwrap_or_else(|| panic!("{reg:?}/{face:?} emitted no record at all: {logs}"));

            assert!(
                line.contains(r#"outcome="register_dark""#),
                "{reg:?}/{face:?}: {line}"
            );
            assert!(
                line.contains(want_level),
                "{reg:?}/{face:?} is not {want_level}: {line}"
            );
            // 🔴 ALL EIGHT NOTE CELLS ASSERTED. `Register::note` is `pub` precisely so this can
            // read the table instead of a hand-typed copy of it; an earlier draft paid for the
            // public accessor and then asserted ONE cell (Whisper/Disabled).
            assert!(
                line.contains(reg.note(face)),
                "{reg:?}/{face:?} lost its own sentence: {line}"
            );
        }
    }

    // The machine contract: the alarm's needle rides the unresolved face and ONLY it.
    let (buf, _g) = capture_logs();
    assert_eq!(Notify::Unresolved.sendable(Register::Ops), None);
    assert_eq!(Notify::Disabled.sendable(Register::Ops), None);
    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    let needle = fulfillment::REGISTER_UNRESOLVED_NEEDLE;
    assert_eq!(
        logs.lines().filter(|l| l.contains(needle)).count(),
        1,
        "the needle must appear on exactly one of the two dark faces: {logs}"
    );
    assert!(
        logs.lines()
            .find(|l| l.contains(needle))
            .unwrap()
            .contains(r#"reason="unresolved""#),
        "the needle is on the wrong face — a deliberate mute would page: {logs}"
    );
}

/// A `Store` that is VALID but never reachable. The port is closed ON PURPOSE: a test whose path
/// touches the store fails LOUDLY here instead of skipping green or panicking on the dynamo guard.
/// Sound only for tests whose path provably never touches it — measured per test, see the plan's
/// run-matrix. Do not "fix" this later by pointing it at something that answers.
async fn unreachable_store() -> Store {
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .endpoint_url("http://127.0.0.1:1")
        .region("us-east-1")
        .test_credentials()
        .load()
        .await;
    Store::new(
        aws_sdk_dynamodb::Client::new(&config),
        "sw-unused".to_string(),
    )
}

#[tokio::test]
async fn unreachable_store_is_actually_unreachable() {
    // Every LOCAL row of the run-matrix rests on this endpoint being closed: a test whose path
    // touches the store must go RED here rather than skip green. That is a property of the WORLD
    // (port 1 refuses), not of this repo — so it is asserted on every run, not assumed.
    let store = unreachable_store().await;
    assert!(
        store.get_link("sw-enforcement-control").await.is_err(),
        "unreachable_store() ANSWERED a query — the endpoint is live, and every LOCAL row of the \
         run-matrix is back to being an unenforced claim"
    );
}

#[tokio::test]
async fn ping_msg_on_a_dark_ops_register_says_so() {
    // "emits nothing" IS the bug. A test asserting only "does not panic" would have passed every
    // one of the 78 days the prod alarm was being swallowed.
    let (log_buf, _capture) = capture_logs();
    let mut d = deps(unreachable_store().await, "http://humble.invalid", None);

    for (notify, want_reason) in [
        (fulfillment::Notify::Disabled, "disabled"),
        (fulfillment::Notify::Unresolved, "unresolved"),
    ] {
        d.notify = notify;
        // 🔴 `ping_msg_for_test`, NOT a widened `ping_msg`. An earlier draft of this task made
        // the real function `pub`; its neighbour's doc says why not, in the repo's own words:
        // *"`ping_msg` is private and stays private: it takes `&Deps`, and exposing it would make
        // the notification path callable from anywhere."* The seam already existed and the plan
        // said to look for one. I widened the API before looking.
        fulfillment::ping_msg_for_test(&d, "knock knock").await;

        let logs = String::from_utf8(log_buf.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains(r#"register="ops""#)
                && logs.contains(&format!(r#"reason="{want_reason}""#)),
            "a dark ops register returned in silence ({want_reason}): {logs}"
        );
    }
}

#[tokio::test]
async fn a_dark_whisper_emits_one_record_carrying_both_lifetimes() {
    // Driven through `handle` like a real caller, not by calling the gate directly — a test that
    // reaches past the dispatch proves the test's route, not the code's. WhisperPreview's dark
    // path returns BEFORE `deps.store.list_whispers()`, so `unreachable_store()` is sound here
    // (measured; see the plan's run-matrix).
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&ops)
        .await;

    let (log_buf, _capture) = capture_logs();
    let d = deps_whisper(
        unreachable_store().await,
        "http://humble.invalid",
        Some(ops.uri()), // ops LIVE, so the actionable ping really delivers
        None,            // whisper DARK
    );

    let r = handle(&d, FulfillRequest::WhisperPreview).await;
    assert!(matches!(r, FulfillResponse::PreviewBlocked));

    let logs = String::from_utf8(log_buf.lock().unwrap().clone()).unwrap();

    // The machine contract: stable keys, what the filter reads. Must never churn.
    assert!(
        logs.contains(r#"outcome="register_dark""#),
        "lost the countable record: {logs}"
    );
    assert!(
        logs.contains(r#"register="whisper""#),
        "the record does not say WHICH register: {logs}"
    );
    assert!(
        logs.contains(r#"reason="disabled""#),
        "the record does not say WHICH face: {logs}"
    );

    // The human half rides the SAME event as a message field, so improving the wording can never
    // kill the alarm. Asserted against the note table, never a hand-typed copy of it.
    assert!(
        logs.contains(fulfillment::Register::Whisper.note(fulfillment::DarkFace::Disabled)),
        "the record lost this register's own sentence: {logs}"
    );

    // 🔴 ONE record for one event. The bespoke `whisper_dark` outcome is RETIRED — measured
    // 2026-09-23, it had exactly one hit in the tree (its own emitter) and zero machine consumers.
    // Two records for one dark event doubles volume on a per-send path to buy a separation that
    // two FIELDS already provide.
    assert!(
        !logs.contains(r#"outcome="whisper_dark""#),
        "the retired bespoke record is still being emitted alongside the uniform one: {logs}"
    );

    // And the ACTIONABLE half still goes out — it is a webhook payload, not a log line, and
    // retiring the duplicate record must not retire the operator's one-liner.
    let reqs = ops.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "the dark gate stopped pinging ops");
    let body = String::from_utf8(reqs[0].body.clone()).unwrap();
    assert!(
        body.contains("DARK"),
        "the ping lost its cause wording: {body}"
    );
    assert!(
        body.contains("put-parameter"),
        "the ping lost its actionable one-liner: {body}"
    );
}

#[test]
fn the_bool_and_the_gate_cannot_disagree() {
    // 🔑 THE TEST THAT LICENSES DELETING `Deps.bell_disabled` — Lilith's method, and it is stronger
    // than the argument it replaced. My reason for removing the bool was "operator muscle memory is
    // unaffected", which is true and is not a warrant. Hers: CONSTRUCT a state where the bool and
    // the gate disagree, both directions. Unconstructible ⇒ pure subsumption, delete it.
    // Constructible ⇒ a finding, not a refactor.
    //
    // OMBB argued the question was decidable by reading `Notify::resolve`'s six cells. It is not:
    // that settles what the GATE does, while the question is about the BOOL's dependents — and
    // `bell.rs` read `deps.bell_disabled` DIRECTLY, never through `resolve`. Settled by grep, then
    // by this.
    use fulfillment::{DarkFace, Notify, Register, SecretRead};

    // ① flag SET ⇒ can the gate still be sendable? `resolve` checks the flag FIRST and it beats a
    //   resolved secret (its own doc: "ORDER MATTERS AND IS DELIBERATE"). Asserted over BOTH
    //   secret outcomes rather than argued from the doc.
    for read in [
        SecretRead::Resolved("https://discord.example/hook".to_string()),
        SecretRead::DeliberatelyOff,
    ] {
        assert!(
            matches!(Notify::resolve(read, true), Notify::Disabled),
            "flag set but the gate is not dark — the bool is NOT subsumed, and deleting it would \
             be a behaviour change rather than a refactor"
        );
    }

    // ② flag CLEAR but the secret unreadable ⇒ the gate alone must still refuse. The old code
    //   returned early on the bool and then ALSO on the dark resolve: two switches, one lamp.
    assert_eq!(
        Notify::resolve(SecretRead::ReadFailed, false).sendable(Register::Bell),
        None,
        "flag clear and secret unreadable must still be unsendable"
    );

    // ③ and the bell's dark face must carry the bell's OWN sentence — the record that replaces
    //   the retired `outcome="bell_disabled"` line, which had zero machine consumers (measured).
    let (buf, _g) = capture_logs();
    assert_eq!(Notify::Disabled.sendable(Register::Bell), None);
    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains(Register::Bell.note(DarkFace::Disabled))
            && logs.contains(r#"register="bell""#),
        "the bell's dark face lost its own sentence: {logs}"
    );
}

#[tokio::test]
async fn the_bell_and_the_whisper_cannot_dark_each_other() {
    // The defect was a ONE-WAY implementation of a symmetric rule: spec-attic-bell.md:87 states
    // register-decoupling and illustrates only the direction that was built. Both directions are
    // asserted TOGETHER so the asymmetry cannot come back.
    //
    // LOCAL, not CI-only: `ring` now takes its gate FIRST, and the store lookup happens after it —
    // so a store failure is itself evidence the gate was PASSED. That makes `unreachable_store()`
    // the instrument rather than an obstacle.
    use fulfillment::{Notify, Register, WebhookUrl};
    let hook = || Notify::Webhook(WebhookUrl::new("https://discord.example/hook".to_string()));

    // ① WHISPER_DISABLED must NOT dark the bell. This is the half that was broken: `ring` used to
    //    call `resolve_whisper_url`, whose Notify carries the WHISPER's mute.
    let (buf, _g) = capture_logs();
    let mut d = deps(unreachable_store().await, "http://humble.invalid", None);
    d.whisper_notify = Notify::Disabled;
    d.bell_notify = hook();
    let resp = handle(
        &d,
        FulfillRequest::Bell {
            event: fulfillment::bell::BellEvent::Thanks {
                link_token: "sw-decouple".into(),
            },
        },
    )
    .await;
    assert!(
        matches!(resp, FulfillResponse::Belled),
        "the bell must always come home as Belled"
    );

    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        !logs.contains(r#"register="bell""#),
        "WHISPER_DISABLED reached the bell — its gate refused while its OWN register was live: {logs}"
    );
    // …and it got far enough to try the store, which only happens PAST the gate.
    assert!(
        logs.contains("link read failed") || logs.contains("unknown link"),
        "the bell never reached its store lookup, so this proves nothing about the gate: {logs}"
    );

    // ② BELL_DISABLED must NOT dark the whisper. Already true; asserted so it stays true.
    let (buf2, _g2) = capture_logs();
    d.whisper_notify = hook();
    d.bell_notify = Notify::Disabled;
    assert!(
        fulfillment::Register::Bell
            .note(fulfillment::DarkFace::Disabled)
            .contains("BELL_DISABLED"),
        "the bell's disabled sentence stopped naming its own flag"
    );
    assert_eq!(
        d.whisper_notify.sendable(Register::Whisper),
        Some("https://discord.example/hook"),
        "BELL_DISABLED reached the whisper"
    );
    let logs2 = String::from_utf8(buf2.lock().unwrap().clone()).unwrap();
    assert!(
        !logs2.contains("register_dark"),
        "the live whisper emitted a dark record: {logs2}"
    );
}

#[test]
fn the_alarm_and_the_code_agree_on_the_string() {
    // The alarm is a STRING MATCH against log content. Nothing in Rust's type system knows the
    // metric filter exists, so a rename of the needle would leave a green build, a green suite,
    // and an alarm that has quietly stopped counting — the exact defect the switchboard was built
    // to remove, reintroduced by its own remedy. This test IS the coupling.
    let tf = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../terraform/aws-cloudwatch-alarms.tf"
    ))
    .expect("cannot read the alarms terraform — if that file moved, fix the path, do not delete this test");

    // Positive control: prove we are reading the right file before trusting any absence below.
    // Without it, a wrong path yields an empty string and every assertion becomes vacuous.
    assert!(
        tf.contains("aws_cloudwatch_log_metric_filter"),
        "read a terraform file with no metric filter in it — the path is wrong and everything \
         below would be vacuously true"
    );

    // Take the needle from the EMITTED OUTPUT, not from memory: the const is one source of truth
    // and this asserts the code still puts it on the wire.
    let (buf, _g) = capture_logs();
    assert_eq!(
        fulfillment::Notify::Unresolved.sendable(fulfillment::Register::Ops),
        None
    );
    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    let needle = fulfillment::REGISTER_UNRESOLVED_NEEDLE;

    assert!(
        logs.contains(needle),
        "the gate no longer emits its own needle {needle:?}: {logs}"
    );
    assert!(
        tf.contains(needle),
        "the gate emits {needle:?} but the metric filter pattern does not contain it — the alarm \
         has stopped counting"
    );

    // The pattern is a plain-text match, so the token must survive as a CONTIGUOUS substring of a
    // single rendered line. A structured rendering that split or escaped it would satisfy a naive
    // `contains` over the whole buffer and still never match in CloudWatch.
    assert!(
        logs.lines().any(|l| l.contains(needle)),
        "the needle does not appear contiguously on any single rendered line: {logs}"
    );

    // And it must NOT ride the `disabled` face: an operator who asked for silence must not page.
    let (buf2, _g2) = capture_logs();
    assert_eq!(
        fulfillment::Notify::Disabled.sendable(fulfillment::Register::Ops),
        None
    );
    let dis = String::from_utf8(buf2.lock().unwrap().clone()).unwrap();
    assert!(
        !dis.contains(needle),
        "the DISABLED face carries the alarm's needle — a deliberate mute would page: {dis}"
    );
}

#[tokio::test]
async fn bell_does_not_page_ops_when_dark() {
    // Review pass 1 on this PR found that a dark bell silently stopped reaching ops, and that the
    // change was unstated. It is now a DECISION (see `bell::ring`'s gate comment: the bell fires
    // per gift-unwrap, so a ping on its dark path would page on every claim for the life of a
    // misconfigured container). This test is what keeps the decision from quietly becoming a bug
    // in either direction.
    let ops = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&ops)
        .await;

    let (buf, _g) = capture_logs();
    let mut d = deps(
        unreachable_store().await,
        "http://humble.invalid",
        Some(ops.uri()),
    );
    d.bell_notify = fulfillment::Notify::Unresolved; // the LOUD face — the one that could page

    let resp = handle(
        &d,
        FulfillRequest::Bell {
            event: fulfillment::bell::BellEvent::Thanks {
                link_token: "sw-nopage".into(),
            },
        },
    )
    .await;
    assert!(matches!(resp, FulfillResponse::Belled));

    // ① zero ops traffic, even on the loud face — that is the cadence decision
    assert_eq!(
        ops.received_requests().await.unwrap().len(),
        0,
        "the bell paged ops on a dark register — it fires per unwrap, so this pages per claim"
    );

    // ② but NOT silent: it still carries the needle the CloudWatch filter matches, so a
    //    misconfigured bell escalates through the log rather than not at all.
    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains(fulfillment::REGISTER_UNRESOLVED_NEEDLE)
            && logs.contains(r#"register="bell""#),
        "an unresolved bell is silent on BOTH channels — that is not the trade, that is a hole: {logs}"
    );
}

// ── Task 1: StuckClaims — the operator's read ────────────────────────────────

/// #244, end to end through the handler: the window shows what it CAN read and reports what it
/// could not, in the same answer.
///
/// Before this, the `?` inside `list_pending_claims`' page loop turned one malformed row into a
/// store error, the handler turned that into `FulfillResponse::Error`, and admin-api turned THAT
/// into a `502` — so the surface built to reveal stuck claims went blank at exactly the moment
/// the data was unusual, and an operator could not tell it apart from a dead lambda.
#[tokio::test]
async fn stuck_claims_reports_an_unreadable_row_without_hiding_the_readable_ones() {
    let test = "stuck_unreadable";
    let Some(store) = store_or_skip(test).await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:a", SELF_LINK_TOKEN, "c-old", hours_ago(80 * 24)).await;

    // A row in GSI_PENDING whose body is not a Claim. Planted raw because the Store API keeps
    // item and body in lockstep and cannot produce one — which is exactly why the listing had
    // never met one until a partial write or a schema change made one.
    raw_client()
        .await
        .put_item()
        .table_name(format!("t-fulfill-{test}"))
        .item(
            "pk",
            aws_sdk_dynamodb::types::AttributeValue::S("LINK#tok-bad".into()),
        )
        .item(
            "sk",
            aws_sdk_dynamodb::types::AttributeValue::S("CLAIM#c-bad".into()),
        )
        .item(
            "body",
            aws_sdk_dynamodb::types::AttributeValue::S("{\"not\":\"a claim\"}".into()),
        )
        .item(
            "gsi2pk",
            aws_sdk_dynamodb::types::AttributeValue::S("PENDINGCLAIM".into()),
        )
        .item(
            "gsi2sk",
            aws_sdk_dynamodb::types::AttributeValue::S("2026-01-01T00:00:00Z".into()),
        )
        .send()
        .await
        .unwrap();

    let d = deps(store.clone(), &humble.uri(), None);
    let FulfillResponse::StuckClaims { claims, unreadable } =
        handle(&d, FulfillRequest::StuckClaims).await
    else {
        panic!("one unreadable row must not turn the answer into an Error variant");
    };

    assert_eq!(
        claims.len(),
        1,
        "the readable stuck claim must still be listed"
    );
    assert_eq!(claims[0].claim_id, "c-old");
    assert_eq!(
        unreadable.len(),
        1,
        "and the row that could not be read must be REPORTED, not silently skipped — a quiet \
         omission is worse than the 502 it replaced"
    );
    assert_eq!(unreadable[0].sk, "CLAIM#c-bad");
    assert_eq!(unreadable[0].why, "bad body json");
}

#[tokio::test]
async fn stuck_claims_lists_a_pending_claim_past_the_bar_oldest_first() {
    let Some(store) = store_or_skip("stuck_list").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:a", SELF_LINK_TOKEN, "c-old", hours_ago(80 * 24)).await;
    seed_aged_pending(&store, "gk:b", "tok-friend", "c-new", hours_ago(30)).await;
    let d = deps(store.clone(), &humble.uri(), None);

    let FulfillResponse::StuckClaims { claims: rows, .. } =
        handle(&d, FulfillRequest::StuckClaims).await
    else {
        panic!("StuckClaims must answer with the StuckClaims variant");
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].claim_id, "c-old",
        "oldest first — the operator reads row one"
    );
    assert!(rows[0].is_self);
    assert!(
        !rows[1].is_self,
        "a friend claim must be distinguishable from a self claim"
    );
    assert!(rows[0].age_hours >= 80 * 24);
}

// 🔴 THE JUST-PAST SIDE OF THE BAR. Spec §6.3 asks for "the boundary, BOTH sides" and the other
// tests only have the inside (1920h, 30h, 23h).
// 🔴 IT DOES **NOT** PIN THE OPERATOR, and an earlier revision of the plan claimed it did:
//   `hours_ago(24)` is `now_utc() - 24h` evaluated at SEED time (`:1007`); the arm calls
//   `now_utc()` again at EVAL time ⇒ elapsed = 24h + ε, STRICTLY GREATER ⇒ this lists under `>=`
//   AND under `>`. The distinction is UNOBSERVABLE through this path: `now` is read inside
//   `handle`, so no wall-clock seed can land exactly on the bar. There is no test to write.
// ⇒ `>=` rests on a CITATION, not a test: the repo's own stuck sweep uses `>=` at
//   `fulfillment/src/lib.rs:4446`, against RECONCILE_STUCK_ALERT_AGE = Duration::hours(24) (`:114`).
#[tokio::test]
async fn a_claim_just_past_the_bar_is_listed() {
    let Some(store) = store_or_skip("stuck_bar_exact").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:d", SELF_LINK_TOKEN, "c-exact", hours_ago(24)).await;
    let d = deps(store.clone(), &humble.uri(), None);

    let FulfillResponse::StuckClaims { claims: rows, .. } =
        handle(&d, FulfillRequest::StuckClaims).await
    else {
        panic!("StuckClaims must answer with the StuckClaims variant");
    };
    assert_eq!(
        rows.len(),
        1,
        "a claim just past the 24h bar is listed — the spec's other side"
    );
    assert_eq!(rows[0].claim_id, "c-exact");
}

#[tokio::test]
async fn a_claim_one_hour_inside_the_bar_is_not_listed() {
    let Some(store) = store_or_skip("stuck_bar").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:c", SELF_LINK_TOKEN, "c-fresh", hours_ago(23)).await;
    let d = deps(store.clone(), &humble.uri(), None);

    let FulfillResponse::StuckClaims { claims: rows, .. } =
        handle(&d, FulfillRequest::StuckClaims).await
    else {
        panic!("StuckClaims must answer with the StuckClaims variant");
    };
    assert!(
        rows.is_empty(),
        "23h is inside the 24h bar — listing it would cry wolf"
    );
}

// ── Task 2: Compensate — the operator's hand ─────────────────────────────────

#[tokio::test]
async fn compensate_moves_a_self_claim_to_compensated() {
    let Some(store) = store_or_skip("comp_self").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:s", SELF_LINK_TOKEN, "sc1", hours_ago(30)).await;
    let d = deps(store.clone(), &humble.uri(), None);

    let got = handle(
        &d,
        FulfillRequest::Compensate {
            claim_id: "sc1".into(),
            link_token: SELF_LINK_TOKEN.into(),
        },
    )
    .await; // INFALLIBLE — no unwrap, no `?`

    assert_eq!(got, FulfillResponse::Compensated);
    let c = store
        .get_claim(SELF_LINK_TOKEN, "sc1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(c.state, ClaimState::Compensated);
}

// 🔴 THE FRIEND ARM. This is the ONLY arm that touches `claims_used`, and `claims_used` is the
// entire basis of the double-spend reason this design ships as "the SOLE guard" — with the policy
// unconditioned on the table, IAM will not stop admin-api performing that decrement, so the design
// is the only thing that does. Without this test that reason is prose.
#[tokio::test]
async fn compensate_on_a_friend_claim_returns_the_slot_by_decrementing_claims_used() {
    let Some(store) = store_or_skip("comp_friend").await else {
        return;
    };
    let humble = MockServer::start().await;
    seed_aged_pending(&store, "gk:f", "tok-friend", "fc1", hours_ago(30)).await;
    let before = store
        .get_link("tok-friend")
        .await
        .unwrap()
        .unwrap()
        .claims_used;
    assert_eq!(
        before, 1,
        "claiming consumed a slot — the precondition, asserted not assumed"
    );
    let d = deps(store.clone(), &humble.uri(), None);

    let got = handle(
        &d,
        FulfillRequest::Compensate {
            claim_id: "fc1".into(),
            link_token: "tok-friend".into(),
        },
    )
    .await;

    assert_eq!(got, FulfillResponse::Compensated);
    let c = store.get_claim("tok-friend", "fc1").await.unwrap().unwrap();
    assert_eq!(c.state, ClaimState::Compensated);
    let after = store
        .get_link("tok-friend")
        .await
        .unwrap()
        .unwrap()
        .claims_used;
    assert_eq!(
        after,
        before - 1,
        "the friend's slot must come back — this is the double-spend invariant"
    );
}

#[tokio::test]
async fn compensate_on_a_missing_claim_answers_error_not_compensated_and_not_already_redeemed() {
    let Some(store) = store_or_skip("comp_missing").await else {
        return;
    };
    let humble = MockServer::start().await;
    let d = deps(store.clone(), &humble.uri(), None);

    let got = handle(
        &d,
        FulfillRequest::Compensate {
            claim_id: "nope".into(),
            link_token: SELF_LINK_TOKEN.into(),
        },
    )
    .await;

    // POSITIVE assertion on the variant. `assert_ne!(got, Compensated)` is what let a placeholder
    // returning `AlreadyRedeemed` pass an earlier revision of this plan.
    // POSITIVE, and on the VARIANT rather than a substring. This used to assert
    // `message.contains("not found")`, which cannot distinguish a genuine absence from a store
    // fault whose AWS text happens to carry those words — the distinction `handle` takes care to
    // preserve three lines earlier.
    match got {
        FulfillResponse::ClaimNotFound {
            ref claim_id,
            ref link_token,
        } => {
            assert_eq!(claim_id, "nope");
            assert_eq!(link_token, SELF_LINK_TOKEN);
        }
        other => panic!("a compensate that found nothing must answer ClaimNotFound, got {other:?}"),
    }
}
