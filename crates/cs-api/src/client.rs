use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::RwLock;
use url::Url;

use crate::endpoint::EndpointKey;
use crate::envelope::{Cursor, Data, ErrorEnvelope, Page};
use crate::error::{AccountStatus, ApiError, ErrorCode, Result};
use crate::rate_limit::EndpointLimiter;
use crate::tokens::Tokens;
use crate::DEFAULT_BASE_URL;

const DEFAULT_USER_AGENT: &str = concat!("cs-tui/", env!("CARGO_PKG_VERSION"));
const MAX_429_RETRIES: u32 = 3;
/// The longest `Retry-After` the request layer waits out itself before
/// retrying. Past this the 429 goes to the caller with its hint.
const MAX_INLINE_429_WAIT: Duration = Duration::from_secs(5);
/// How long a `429` with no `Retry-After` holds the endpoint: the shortest
/// rolling window the spec documents (§ Rate Limits).
const NO_HINT_429_WAIT: Duration = Duration::from_secs(60);
/// Cap on image downloads (guards against absurd payloads).
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Async HTTP client for the cyberspace.online REST API.
///
/// `Client` is cheap to clone: internal state (tokens, rate limits, the underlying
/// reqwest client) lives behind `Arc`. Clone freely to share across async tasks.
#[derive(Debug, Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    http: reqwest::Client,
    base: Url,
    login: RwLock<Login>,
    limiter: EndpointLimiter,
}

/// The stored tokens and which sign-in they came from.
///
/// One lock holds both, so a request that waited (on the rate limiter, on a
/// refresh, on a slow answer) can tell that the account changed meanwhile.
/// Without that, a post queued by one account went out under the next one's
/// token, and a late refresh wrote its token into the other's bundle.
#[derive(Debug, Default)]
struct Login {
    tokens: Tokens,
    /// Counts up whenever the bundle is replaced or cleared, not on a refresh.
    number: u64,
}

#[derive(Debug, Clone)]
pub struct ClientBuilder {
    base: Url,
    user_agent: String,
    request_timeout: Duration,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self {
            base: Url::parse(DEFAULT_BASE_URL).expect("compile-time constant URL"),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            request_timeout: Duration::from_secs(30),
        }
    }
}

impl ClientBuilder {
    #[must_use]
    pub fn base_url(mut self, url: Url) -> Self {
        self.base = url;
        self
    }

    /// Parse a string into a base URL. Returns `ApiError::Config` on invalid input.
    pub fn base_url_str(mut self, s: &str) -> Result<Self> {
        self.base =
            Url::parse(s).map_err(|e| ApiError::Config(format!("invalid base URL: {e}")))?;
        Ok(self)
    }

    #[must_use]
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    #[must_use]
    pub fn request_timeout(mut self, d: Duration) -> Self {
        self.request_timeout = d;
        self
    }

    pub fn build(self) -> Result<Client> {
        let http = reqwest::Client::builder()
            .user_agent(self.user_agent)
            .timeout(self.request_timeout)
            .build()
            .map_err(ApiError::from)?;
        Ok(Client {
            inner: Arc::new(Inner {
                http,
                base: self.base,
                login: RwLock::new(Login::default()),
                limiter: EndpointLimiter::new(),
            }),
        })
    }
}

impl Client {
    #[must_use]
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// Build a client with all defaults (production API base, 30s timeout).
    pub fn new() -> Result<Self> {
        Self::builder().build()
    }

    /// Returns the configured API base URL.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.inner.base
    }

    /// How long until a request to `key` would be allowed by the client-side
    /// rate limiter, without spending anything. Lets the UI show a countdown or
    /// disable a submit instead of letting `acquire` hang silently. Zero when
    /// writable now (or the endpoint is unlimited / untouched).
    ///
    /// The wait is the rolling one § Rate Limits describes, so a spent 2/min
    /// budget reads as a full minute until its oldest request ages out, not as
    /// a half minute until an allowance has trickled back.
    #[must_use]
    pub fn time_until_writable(&self, key: EndpointKey) -> Duration {
        self.time_until_writable_scoped(key, None)
    }

    /// [`time_until_writable`](Client::time_until_writable) for an endpoint with
    /// a per-room or per-conversation budget: pass the `roomId` or
    /// `conversationId` as `scope`. The answer is the longer of the scoped and
    /// the overall wait, because a call has to satisfy both. Endpoints with no
    /// second dimension ignore `scope`.
    #[must_use]
    pub fn time_until_writable_scoped(&self, key: EndpointKey, scope: Option<&str>) -> Duration {
        self.inner.limiter.peek_wait(key, scope)
    }

    /// Forget every spent rate-limit budget and penalty. Call it when a
    /// different account signs in: the limits are per account, so the last
    /// account's budgets would otherwise hold the new one back. Not for the
    /// same account signing in again, whose requests the server still counts.
    pub fn reset_rate_limits(&self) {
        self.inner.limiter.reset();
    }

    /// Take back the rate-limiter grant a request drew, for a call the server
    /// rejected without charging it (§ Poke a User: "A rejected poke
    /// (`400`/`403`/`404`) doesn't count against it"). Pass the same `key` and
    /// `scope` the request was made with. A refund with no grant to take back
    /// does nothing, so it can never mint allowance the server never gave.
    pub(crate) fn refund_rate_limit(&self, key: EndpointKey, scope: Option<&str>) {
        self.inner.limiter.refund(key, scope);
    }

    /// Returns a clone of the current tokens. Returns the default (empty) tokens
    /// before login.
    pub async fn tokens(&self) -> Tokens {
        self.inner.login.read().await.tokens.clone()
    }

    /// Replace the entire token bundle. Used at login or when restoring a session.
    pub async fn set_tokens(&self, t: Tokens) {
        let mut login = self.inner.login.write().await;
        login.tokens = t;
        login.number += 1;
    }

    /// The number of the current sign-in, for [`Self::tokens_of`].
    pub(crate) async fn login_number(&self) -> u64 {
        self.inner.login.read().await.number
    }

    /// The tokens of sign-in `number`, or [`ApiError::SignedOut`] once that
    /// sign-in is over.
    pub(crate) async fn tokens_of(&self, number: u64) -> Result<Tokens> {
        let login = self.inner.login.read().await;
        if login.number != number {
            return Err(ApiError::SignedOut);
        }
        Ok(login.tokens.clone())
    }

    /// Update just the short-lived auth fields returned by `/v1/auth/refresh`.
    /// The `refresh_token` itself is preserved. Refused with
    /// [`ApiError::SignedOut`] when sign-in `number` is over: the answer belongs
    /// to an account that is no longer the one stored here.
    pub(crate) async fn update_id_token(
        &self,
        number: u64,
        id_token: String,
        rtdb_token: Option<String>,
        rtdb_url: Option<String>,
    ) -> Result<()> {
        let mut login = self.inner.login.write().await;
        if login.number != number {
            return Err(ApiError::SignedOut);
        }
        let t = &mut login.tokens;
        t.id_token = id_token;
        if let Some(rt) = rtdb_token {
            t.rtdb_token = rt;
        }
        if let Some(url) = rtdb_url {
            t.rtdb_url = url;
        }
        Ok(())
    }

    /// Discard cached tokens. Does not call the server.
    pub async fn clear_tokens(&self) {
        self.set_tokens(Tokens::default()).await;
    }

    fn url(&self, path: &str) -> Result<Url> {
        self.inner
            .base
            .join(path)
            .map_err(|e| ApiError::Config(format!("invalid path {path}: {e}")))
    }

    /// Make an authenticated request and decode a `{ "data": T }` envelope.
    pub(crate) async fn request<T, B>(
        &self,
        key: EndpointKey,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        self.request_scoped(key, None, method, path, query, body)
            .await
    }

    /// [`request`](Client::request) for an endpoint whose rate limit has a
    /// per-room or per-conversation dimension: pass the `roomId` or
    /// `conversationId` as `scope` and both budgets are charged together. Pass
    /// `None` for every other endpoint (which is what [`request`](Client::request)
    /// does).
    pub(crate) async fn request_scoped<T, B>(
        &self,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        let raw = self
            .send_with_refresh(key, scope, method, path, query, body)
            .await?;
        let env: Data<T> = decode_body(key, &raw)?;
        Ok(env.data)
    }

    /// Make an authenticated request and decode a `{ "data": [T], "cursor": ? }`
    /// envelope. Returns the items and the next-page cursor (`None` if exhausted).
    pub(crate) async fn request_page<T>(
        &self,
        key: EndpointKey,
        method: Method,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<(Vec<T>, Option<String>)>
    where
        T: DeserializeOwned,
    {
        self.request_page_scoped(key, None, method, path, query)
            .await
    }

    /// [`request_page`](Client::request_page) with a rate-limit scope; see
    /// [`request_scoped`](Client::request_scoped).
    pub(crate) async fn request_page_scoped<T>(
        &self,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<(Vec<T>, Option<String>)>
    where
        T: DeserializeOwned,
    {
        let raw = self
            .send_with_refresh::<()>(key, scope, method, path, query, None)
            .await?;
        let env: Page<T> = decode_body(key, &raw)?;
        Ok((env.data, env.cursor.next()))
    }

    /// [`request_page`](Client::request_page), returning the raw [`Cursor`] so
    /// a caller can tell an explicit `null` from a missing cursor.
    pub(crate) async fn request_page_cursor<T>(
        &self,
        key: EndpointKey,
        method: Method,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<(Vec<T>, Cursor)>
    where
        T: DeserializeOwned,
    {
        let raw = self
            .send_with_refresh::<()>(key, None, method, path, query, None)
            .await?;
        let env: Page<T> = decode_body(key, &raw)?;
        Ok((env.data, env.cursor))
    }

    /// Make a request whose response body is ignored (e.g. C-Mail mark-as-read).
    pub(crate) async fn request_unit(
        &self,
        key: EndpointKey,
        method: Method,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<()> {
        self.request_unit_scoped(key, None, method, path, query)
            .await
    }

    /// [`request_unit`](Client::request_unit) with a rate-limit scope; see
    /// [`request_scoped`](Client::request_scoped).
    pub(crate) async fn request_unit_scoped(
        &self,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<()> {
        let _ = self
            .send_with_refresh::<()>(key, scope, method, path, query, None)
            .await?;
        Ok(())
    }

    /// Send an authenticated request, transparently refreshing the id_token and
    /// retrying once on 401. The `auth::refresh` method (same crate) is called
    /// when a refresh_token is available.
    ///
    /// Each attempt refunds its own rate-limit grant on a 401, the first before
    /// the refresh and the retry before its error is returned. A request
    /// rejected for an expired token never reached the endpoint's handler, so
    /// charging the caller for one action twice would be wrong, and on a budget
    /// with no per-minute window (`UsersPoke` is 1/hour) an unrefunded attempt
    /// strands the whole hour on a request the server never counted.
    ///
    /// A failure of the refresh sub-request is recast by [`refresh_failure`] so
    /// it can never be mistaken for the caller's request being rejected.
    ///
    /// All of it runs as the sign-in current when the call was made: once that
    /// is over the request ends with [`ApiError::SignedOut`] instead of going
    /// out, or going out again, as whoever signed in next.
    async fn send_with_refresh<B>(
        &self,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
    ) -> Result<Vec<u8>>
    where
        B: Serialize + ?Sized,
    {
        let login = self.login_number().await;
        match self
            .send_raw(key, scope, method.clone(), path, query, body, Some(login))
            .await
        {
            Ok(bytes) => Ok(bytes),
            // `send_raw` has already handed back the refused attempt's grant.
            Err(ApiError::Unauthorized) => {
                // No refresh_token? Bubble the original 401, the caller must
                // re-login.
                if self.tokens_of(login).await?.refresh_token.is_empty() {
                    return Err(ApiError::Unauthorized);
                }
                tracing::debug!(endpoint = ?key, "id_token expired, refreshing");
                if let Err(e) = self.refresh_login(login).await {
                    return Err(refresh_failure(e));
                }
                // The retry draws its own grant, and `send_raw` hands that back
                // too if it is refused just as early.
                self.send_raw(key, scope, method, path, query, body, Some(login))
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// Make an UN-authenticated request (e.g. login) and decode a
    /// `{ "data": T }` envelope.
    pub(crate) async fn request_public<T, B>(
        &self,
        key: EndpointKey,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        let raw = self
            .send_raw(key, None, method, path, &[], body, None)
            .await?;
        let env: Data<T> = decode_body(key, &raw)?;
        Ok(env.data)
    }

    /// Low-level request: rate-limit → bearer → send → 429 backoff → response bytes.
    ///
    /// `scope` is the per-room / per-conversation id for the endpoints whose
    /// limit has a second dimension, and `None` everywhere else. `login` is the
    /// sign-in to send as, `None` for a request that carries no token.
    ///
    /// 401 handling is deliberately left to the caller (the auth module wraps this
    /// to retry once after `/v1/auth/refresh`). This keeps the dependency direction
    /// clean: rate-limit lives below auth, not the other way around.
    // The parameter list is one over clippy's threshold; splitting it into a
    // request struct would churn every helper above for no gain in clarity.
    #[allow(clippy::too_many_arguments)]
    async fn send_raw<B>(
        &self,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
        login: Option<u64>,
    ) -> Result<Vec<u8>>
    where
        B: Serialize + ?Sized,
    {
        let mut granted = self.inner.limiter.acquire(key, scope).await;
        let result = self
            .send_granted(&mut granted, key, scope, method, path, query, body, login)
            .await;
        // A 401 is refused before the endpoint's handler runs, so the server
        // charged nothing and neither should the local mirror. The grant
        // handed back is this request's own (`granted` follows it through any
        // 429 retry), not whichever happens to be newest. A request dropped
        // because its account signed out was not sent at all.
        if matches!(result, Err(ApiError::Unauthorized | ApiError::SignedOut)) {
            self.inner.limiter.refund_grant(key, scope, granted);
        }
        result
    }

    /// [`send_raw`](Self::send_raw) after the grant: bearer, send, 429
    /// handling, response bytes. `granted` is updated when a retry draws a
    /// grant of its own.
    #[allow(clippy::too_many_arguments)]
    async fn send_granted<B>(
        &self,
        granted: &mut Instant,
        key: EndpointKey,
        scope: Option<&str>,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&B>,
        login: Option<u64>,
    ) -> Result<Vec<u8>>
    where
        B: Serialize + ?Sized,
    {
        let url = self.url(path)?;
        let id_token = if let Some(login) = login {
            let t = self.tokens_of(login).await?;
            if !t.is_authenticated() {
                return Err(ApiError::Unauthorized);
            }
            Some(t.id_token)
        } else {
            None
        };

        let mut attempt: u32 = 0;
        loop {
            let mut req = self
                .inner
                .http
                .request(method.clone(), url.clone())
                .query(query);
            if let Some(tok) = &id_token {
                req = req.bearer_auth(tok);
            }
            if let Some(b) = body {
                req = req.json(b);
            }

            let resp = req.send().await?;
            let status = resp.status();

            // Every 429 is fed back into the limiter, retried or not. The server
            // has just said its own window is full, which is the one thing the
            // local model cannot derive: nothing else would drain a budget the
            // spec documents as unlimited, and without this the next `peek_wait`
            // would answer "writable now" straight into another 429. Parse the
            // hint before `bytes()` consumes the response.
            let retry_after = if status == StatusCode::TOO_MANY_REQUESTS {
                // Whatever else the server sends on a 429 is the only evidence
                // available for the questions the spec leaves open — chiefly
                // whether the grouped rows in § Read Actions are one shared
                // budget or one each. Logged rather than probed for: finding out
                // by hammering an endpoint is exactly the automated traffic
                // § Terms forbids, so the answer has to come from a limit hit in
                // ordinary use. Values only, no request body and no token.
                log_rate_limit_headers(key, &resp);
                // No hint means no telling which window is full. Every limit
                // the spec documents has at least a rolling minute, so a
                // minute is the shortest wait that is certain to find room;
                // anything shorter just earns the next 429.
                let wait = parse_retry_after(&resp).unwrap_or(NO_HINT_429_WAIT);
                self.inner.limiter.penalise(key, wait);
                Some(wait)
            } else {
                None
            };

            // Only a short wait is taken inline. Anything longer is surfaced
            // at once with its hint, so the UI can say when to try again: a
            // request that hangs silently for half a minute and then goes out
            // is not one a person is driving (§ Terms).
            if let Some(wait) = retry_after.filter(|w| *w <= MAX_INLINE_429_WAIT) {
                if attempt < MAX_429_RETRIES {
                    tracing::warn!(
                        endpoint = ?key,
                        attempt = attempt + 1,
                        wait_ms = wait.as_millis() as u64,
                        "429, backing off"
                    );
                    attempt += 1;
                    tokio::time::sleep(wait).await;
                    if let Some(login) = login {
                        self.tokens_of(login).await?;
                    }
                    // A retry is another request as far as the server's window
                    // is concerned, so it draws its own grant: one `acquire`
                    // must not put four requests on the wire. Taking it without
                    // waiting also decides when to stop. If the modelled budget
                    // has nothing left, retrying would mean blocking the caller
                    // until it does, which on a 1/hour endpoint (`UsersPoke`) is
                    // the best part of an hour spent hanging. Fall through
                    // instead and surface the 429 with the server's own hint.
                    if let Some(at) = self.inner.limiter.try_acquire_at(key, scope) {
                        *granted = at;
                        continue;
                    }
                }
            }

            let bytes = resp.bytes().await?.to_vec();

            if status.is_success() {
                return Ok(bytes);
            }

            // A 429 that survives our retries is surfaced as the dedicated
            // `RateLimited` variant carrying the server's wait hint, so the UI
            // can show a retry countdown.
            if let Some(wait) = retry_after {
                return Err(ApiError::RateLimited {
                    retry_after_secs: wait.as_secs(),
                });
            }

            return Err(parse_error_body(status, &bytes));
        }
    }

    /// Download raw bytes from an arbitrary image URL. Deliberately
    /// **unauthenticated**: image URLs in posts may point at third-party hosts,
    /// so the bearer token must never be attached. The response size is capped.
    pub async fn fetch_image(&self, url: &str) -> Result<Vec<u8>> {
        let mut req = self.inner.http.get(url);
        // Attach auth only for the site's own image host, where uploads may be
        // gated. Never send the token to third-party hosts. See
        // `wants_session_token` for why that is one host, over https only.
        if wants_session_token(url) {
            let token = self.tokens().await.id_token;
            if !token.is_empty() {
                req = req.bearer_auth(token);
            }
        }
        let resp = req.send().await?.error_for_status()?;
        if let Some(len) = resp.content_length() {
            if len > MAX_IMAGE_BYTES {
                return Err(ApiError::Config(format!("image too large ({len} bytes)")));
            }
        }
        let bytes = resp.bytes().await?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(ApiError::Config("image too large".into()));
        }
        Ok(bytes.to_vec())
    }
}

/// One path segment, percent-encoded, for a value that came from data: a
/// username, a slug, a topic, an id.
///
/// Every byte outside RFC 3986's unreserved set is encoded, so a topic such
/// as `c#` or `a?b` stays one segment instead of cutting the path short or
/// starting a query. Dot segments cannot be encoded away (a URL parser reads
/// `%2e%2e` as `..` too), so an empty, `.` or `..` segment is refused: none
/// names anything the API serves, and each would address a different route.
pub(crate) fn seg(value: &str) -> Result<String> {
    if matches!(value, "" | "." | "..") {
        return Err(ApiError::Config(format!(
            "{value:?} cannot be a path segment"
        )));
    }
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(out)
}

/// Recast a failure of the `/v1/auth/refresh` sub-request into one that cannot
/// be mistaken for the caller's own request being rejected.
///
/// [`Client::send_with_refresh`] runs two different requests and only one of
/// them is the caller's, but the error it returns carries no hint of which.
/// Callers act on the status they are handed: `poke_user` refunds its limiter
/// grant on `400`/`403`/`404` because § Poke a User says a rejected poke isn't
/// charged, and an expired `refreshToken` commonly answers `400`. Letting the
/// refresh endpoint's own status through would earn a second refund for one
/// request, on top of the one the 401 already took, and an unearned refund is
/// allowance the server never granted.
///
/// Every server-side *refusal* of a refresh, a 4xx, means the same thing: the
/// session is over and the user has to sign in again, so they all become
/// `Unauthorized`.
///
/// A 5xx is not a refusal. The server (or a proxy in front of it) failed to
/// answer, which says nothing about whether the refresh token is still good, so
/// it passes through as the error it is. Recasting it used to log the user out
/// and delete the saved session over a passing outage.
///
/// Transport and decode failures pass through untouched for the same reason:
/// telling "offline" from "signed out" is exactly what the UI uses them for.
/// `RateLimited` passes through too, it carries a retry hint worth showing and
/// no caller treats it as an uncharged rejection.
///
/// So does an [`ApiError::Account`] refusal (v0.9.8 § Refresh Token returns the
/// login `403`s for a banned, deleted or deletion-pending account). It ends the
/// session just as `Unauthorized` would, but it says why, and that is the only
/// thing the user can act on. It is not an `Api` status either, so no caller
/// can read it as its own request being rejected.
pub(crate) fn refresh_failure(e: ApiError) -> ApiError {
    match e {
        ApiError::Account { .. } => e,
        ApiError::Api { status, .. } if (400..500).contains(&status) => ApiError::Unauthorized,
        ApiError::Unauthorized => ApiError::Unauthorized,
        other => other,
    }
}

/// The one host the site serves images from (§ Create Entry: images travel as
/// `![alt](https://bunker.cyberspace.online/...)`).
const IMAGE_HOST: &str = "bunker.cyberspace.online";

/// Whether an image fetch of `url` may carry the session's bearer token.
///
/// Only `https://bunker.cyberspace.online` on its default port. Image URLs come
/// from other people's posts and messages, so this is the whole defence of the
/// token, and it used to accept any `*.cyberspace.online` URL on any scheme:
/// - `http://` sent the token in cleartext to anyone on the reader's network;
/// - the API host itself meant a picture in a post could make every reader
///   send authenticated requests to API endpoints of the poster's choosing,
///   outside the client's rate limiter and against the reader's budgets.
fn wants_session_token(url: &str) -> bool {
    Url::parse(url).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.port().is_none()
            && u.host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(IMAGE_HOST))
    })
}

/// Record any rate-limit metadata a `429` carried, at debug level.
///
/// Skips `authorization` and `cookie` outright; those cannot appear on a
/// response, and naming them here is what keeps that true if this is ever
/// pointed at a request.
fn log_rate_limit_headers(key: EndpointKey, resp: &reqwest::Response) {
    let interesting: Vec<String> = resp
        .headers()
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str().to_ascii_lowercase();
            n != "authorization"
                && n != "cookie"
                && (n.contains("ratelimit") || n.contains("retry"))
        })
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap_or("<non-ascii>")))
        .collect();
    if !interesting.is_empty() {
        tracing::debug!(endpoint = ?key, headers = ?interesting, "429 rate-limit headers");
    }
}

fn parse_retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let raw = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    raw.parse::<u64>().ok().map(Duration::from_secs)
}

/// Decode a response body, logging the raw JSON on failure. Several response
/// shapes are undocumented in the spec, so when a `serde` field/shape mismatch
/// surfaces during live testing this puts the actual body in the log
/// (`RUST_LOG=cs_api=debug`, or the on-disk log) so the wire types can be fixed.
///
/// Never for login or refresh: those bodies are the session's tokens, and the
/// log is a plain file that gets attached to bug reports.
fn decode_body<T: DeserializeOwned>(key: EndpointKey, raw: &[u8]) -> Result<T> {
    serde_json::from_slice(raw).map_err(|e| {
        let snippet = loggable_body(key, raw);
        tracing::warn!(endpoint = ?key, error = %e, body = %snippet, "response decode failed");
        ApiError::Decode(e)
    })
}

/// The start of a response body, as far as it may be logged.
fn loggable_body(key: EndpointKey, raw: &[u8]) -> String {
    if matches!(key, EndpointKey::AuthLogin | EndpointKey::AuthRefresh) {
        return format!("<{} bytes, withheld: may hold tokens>", raw.len());
    }
    String::from_utf8_lossy(raw).chars().take(500).collect()
}

fn parse_error_body(status: StatusCode, body: &[u8]) -> ApiError {
    if let Ok(env) = serde_json::from_slice::<ErrorEnvelope>(body) {
        if env.error.code == ErrorCode::Unauthorized {
            return ApiError::Unauthorized;
        }
        // v0.9.8: login, refresh and every authenticated endpoint refuse a
        // banned, deleted or deletion-pending account with a 403. Those are not
        // about the request, so they leave the per-action error type.
        if status == StatusCode::FORBIDDEN {
            if let Some(account) = AccountStatus::classify(env.error.code, &env.error.message) {
                return ApiError::Account {
                    status: account,
                    message: env.error.message,
                };
            }
        }
        return ApiError::Api {
            code: env.error.code,
            message: env.error.message,
            status: status.as_u16(),
        };
    }
    // A 401 with no API envelope comes from something in front of the API (a
    // gateway, a CDN, another auth layer). The status alone says the token was
    // not accepted, so it is treated the way the API's own 401 is: refreshed,
    // and reported as a sign-in problem. As `Api{Unknown, 401}` it was neither,
    // and every request failed until a restart. A 401 that does carry an
    // envelope keeps its own code above, so a login refusal still says why.
    if status == StatusCode::UNAUTHORIZED {
        return ApiError::Unauthorized;
    }
    let message = std::str::from_utf8(body)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|_| format!("<{} bytes of non-UTF-8>", body.len()));
    ApiError::Api {
        code: ErrorCode::Unknown,
        message,
        status: status.as_u16(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_that_holds_tokens_is_never_logged() {
        let raw = br#"{"data":{"idToken":"SECRET","refreshToken":7}}"#;
        for key in [EndpointKey::AuthLogin, EndpointKey::AuthRefresh] {
            assert!(!loggable_body(key, raw).contains("SECRET"), "{key:?}");
        }
        assert!(loggable_body(EndpointKey::EntriesList, b"{\"a\":1}").contains("\"a\""));
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Build a canned HTTP/1.1 response. `Connection: close` keeps the test
    /// server one-request-per-connection, which is all it needs to be.
    fn response(status: &str, extra_headers: &[(&str, &str)], body: &str) -> String {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in extra_headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        out.push_str(body);
        out
    }

    fn unauthorized() -> String {
        response(
            "401 Unauthorized",
            &[],
            r#"{"error":{"code":"UNAUTHORIZED","message":"token expired"}}"#,
        )
    }

    /// A `429` carrying the given `Retry-After`, in seconds.
    fn throttled(retry_after_secs: &str) -> String {
        response(
            "429 Too Many Requests",
            &[("Retry-After", retry_after_secs)],
            r#"{"error":{"code":"RATE_LIMITED","message":"slow down"}}"#,
        )
    }

    fn throttled_without_hint() -> String {
        response(
            "429 Too Many Requests",
            &[],
            r#"{"error":{"code":"RATE_LIMITED","message":"slow down"}}"#,
        )
    }

    /// End of the request head, one past the blank line.
    fn header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
    }

    /// The declared body length, or zero when the request has no body.
    fn content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    /// Read one whole request, head and body. Draining the body matters: a
    /// socket closed with unread data in it is reset rather than shut down, and
    /// the reset can lose the response that was just written to it.
    async fn read_request(sock: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(end) = header_end(&buf) {
                if buf.len() >= end + content_length(&buf[..end]) {
                    return buf;
                }
            }
            match sock.read(&mut chunk).await {
                Ok(0) | Err(_) => return buf,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    }

    /// One request as the server saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        method: String,
        /// Path and query, exactly as sent.
        target: String,
        /// Header names lower-cased.
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Seen {
        fn parse(raw: &[u8]) -> Self {
            let end = header_end(raw).unwrap_or(raw.len());
            let head = String::from_utf8_lossy(&raw[..end]);
            let mut lines = head.split("\r\n");
            let mut start = lines.next().unwrap_or_default().split(' ');
            let method = start.next().unwrap_or_default().to_string();
            let target = start.next().unwrap_or_default().to_string();
            let headers = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let body = String::from_utf8_lossy(&raw[end.min(raw.len())..]).to_string();
            Self {
                method,
                target,
                headers,
                body,
            }
        }

        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }

        fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).unwrap_or(serde_json::Value::Null)
        }

        fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or_default()
        }

        fn query(&self) -> Vec<(String, String)> {
            url::Url::parse(&format!("http://x{}", self.target))
                .map(|u| u.query_pairs().into_owned().collect())
                .unwrap_or_default()
        }
    }

    /// [`client_served_by`] that also keeps every request it answered.
    async fn client_recording(
        responses: Vec<String>,
    ) -> (Client, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            for body in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let raw = read_request(&mut sock).await;
                log.lock().unwrap().push(Seen::parse(&raw));
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });
        let c = Client::builder()
            .base_url_str(&format!("http://{addr}"))
            .unwrap()
            .build()
            .unwrap();
        c.set_tokens(Tokens {
            id_token: "id1".into(),
            refresh_token: "r1".into(),
            ..Tokens::default()
        })
        .await;
        (c, seen)
    }

    fn ok(data: &str) -> String {
        response("200 OK", &[], &format!(r#"{{"data":{data}}}"#))
    }

    fn page(data: &str, cursor: &str) -> String {
        response(
            "200 OK",
            &[],
            &format!(r#"{{"data":{data},"cursor":{cursor}}}"#),
        )
    }

    fn refreshed(id_token: &str) -> String {
        ok(&format!(
            r#"{{"idToken":"{id_token}","rtdbToken":"rt2","rtdbUrl":"https://db.example"}}"#
        ))
    }

    /// A `Client` pointed at a throwaway server that answers each request with
    /// the next canned response, in order.
    ///
    /// The crate carries no mock-HTTP dependency, and these tests need real
    /// round trips: the rate-limit accounting they check happens inside the
    /// request layer, between `acquire` and the decoded body.
    async fn client_served_by(responses: Vec<String>) -> Client {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                read_request(&mut sock).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            }
        });
        let c = Client::builder()
            .base_url_str(&format!("http://{addr}"))
            .unwrap()
            .build()
            .unwrap();
        c.set_tokens(Tokens {
            id_token: "id1".into(),
            refresh_token: "r1".into(),
            ..Tokens::default()
        })
        .await;
        c
    }

    #[test]
    fn builder_defaults_to_production_base() {
        let c = Client::new().unwrap();
        assert_eq!(c.base_url().as_str(), "https://api.cyberspace.online/");
    }

    #[test]
    fn builder_accepts_custom_base() {
        let c = Client::builder()
            .base_url_str("https://staging.example.com")
            .unwrap()
            .build()
            .unwrap();
        assert!(c.base_url().as_str().contains("staging.example.com"));
    }

    #[test]
    fn builder_rejects_invalid_base() {
        let err = Client::builder().base_url_str("not a url").unwrap_err();
        assert!(matches!(err, ApiError::Config(_)));
    }

    #[tokio::test]
    async fn tokens_round_trip() {
        let c = Client::new().unwrap();
        assert!(!c.tokens().await.is_authenticated());

        c.set_tokens(Tokens {
            id_token: "id".into(),
            refresh_token: "r".into(),
            rtdb_token: "rt".into(),
            rtdb_url: "https://db1.example".into(),
        })
        .await;
        assert!(c.tokens().await.is_authenticated());

        let login = c.login_number().await;
        c.update_id_token(
            login,
            "id2".into(),
            Some("rt2".into()),
            Some("https://db2.example".into()),
        )
        .await
        .unwrap();
        let t = c.tokens().await;
        assert_eq!(t.id_token, "id2");
        assert_eq!(t.refresh_token, "r");
        assert_eq!(t.rtdb_token, "rt2");
        assert_eq!(t.rtdb_url, "https://db2.example");

        c.clear_tokens().await;
        assert!(!c.tokens().await.is_authenticated());
    }

    #[test]
    fn scoped_writability_is_reported_per_scope() {
        let c = Client::new().unwrap();
        // Untouched buckets start full, scoped or not.
        assert_eq!(
            c.time_until_writable_scoped(EndpointKey::CircPresence, Some("general")),
            Duration::ZERO
        );
        assert_eq!(
            c.time_until_writable(EndpointKey::CircPresence),
            Duration::ZERO
        );
        // A refund on an untouched endpoint is a no-op, not a way to mint tokens.
        c.refund_rate_limit(EndpointKey::UsersPoke, None);
        assert_eq!(
            c.time_until_writable(EndpointKey::UsersPoke),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn a_429_with_no_hint_holds_the_endpoint_for_a_minute_and_is_not_retried() {
        // § Rate Limits windows are rolling minutes (or longer). Retrying
        // after a second or two, and then telling the reader "retry after 8s",
        // only earned another 429; and the request must not hang either.
        let c = client_served_by(vec![throttled_without_hint()]).await;
        let err = c
            .send_with_refresh::<()>(
                EndpointKey::EntriesGet,
                None,
                Method::GET,
                "/v1/posts/p1",
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ApiError::RateLimited {
                    retry_after_secs: 60
                }
            ),
            "got {err:?}"
        );
        let wait = c.time_until_writable(EndpointKey::EntriesGet);
        assert!(wait > Duration::from_secs(55), "{wait:?}");
    }

    #[tokio::test]
    async fn a_long_retry_after_is_surfaced_not_slept_on() {
        // Only the served 429 is queued: if the client slept on it and retried,
        // the retry would find no response and fail some other way.
        let c = client_served_by(vec![throttled("30")]).await;
        let started = std::time::Instant::now();
        let err = c
            .send_with_refresh::<()>(
                EndpointKey::EntriesGet,
                None,
                Method::GET,
                "/v1/posts/p1",
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ApiError::RateLimited {
                    retry_after_secs: 30
                }
            ),
            "got {err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_refused_request_hands_back_its_own_grant_not_the_newest() {
        // Two posts on EntriesCreate (2/min): A is refused with a 401 after B
        // has drawn its grant. Refunding the newest grant would drop B's and
        // keep A's older one, which ages out first, so the client would think a
        // slot frees up before the server's window (which holds B) does.
        let c = client_served_by(vec![]).await;
        let limiter = &c.inner.limiter;
        let a = limiter.acquire(EndpointKey::EntriesCreate, None).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let b = limiter.acquire(EndpointKey::EntriesCreate, None).await;
        limiter.refund_grant(EndpointKey::EntriesCreate, None, a);
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::EntriesCreate, None),
            Some(1)
        );
        // What is left is B's grant: refunding B now empties the window, and
        // refunding A again does nothing.
        limiter.refund_grant(EndpointKey::EntriesCreate, None, a);
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::EntriesCreate, None),
            Some(1)
        );
        limiter.refund_grant(EndpointKey::EntriesCreate, None, b);
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::EntriesCreate, None),
            Some(0)
        );
    }

    #[test]
    fn parse_error_body_recognizes_envelope() {
        let body = br#"{"error":{"code":"VALIDATION_ERROR","message":"bad"}}"#;
        let err = parse_error_body(StatusCode::BAD_REQUEST, body);
        match err {
            ApiError::Api {
                code,
                message,
                status,
            } => {
                assert_eq!(code, ErrorCode::ValidationError);
                assert_eq!(message, "bad");
                assert_eq!(status, 400);
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    #[test]
    fn parse_error_body_maps_401_to_unauthorized() {
        let body = br#"{"error":{"code":"UNAUTHORIZED","message":"x"}}"#;
        let err = parse_error_body(StatusCode::UNAUTHORIZED, body);
        assert!(matches!(err, ApiError::Unauthorized));
    }

    #[test]
    fn only_the_image_host_over_https_gets_the_token() {
        assert!(wants_session_token(
            "https://bunker.cyberspace.online/a.png"
        ));
        assert!(wants_session_token(
            "https://BUNKER.cyberspace.online/a.png"
        ));
        for url in [
            // Cleartext: the token would cross the network readable.
            "http://bunker.cyberspace.online/a.png",
            // The API: a picture must not be able to drive authenticated calls.
            "https://api.cyberspace.online/v1/search?q=x",
            "https://cyberspace.online/a.png",
            "https://other.cyberspace.online/a.png",
            "https://bunker.cyberspace.online:8443/a.png",
            "https://bunker.cyberspace.online.evil.test/a.png",
            "https://evil.test/?u=https://bunker.cyberspace.online/a.png",
            "not a url",
        ] {
            assert!(!wants_session_token(url), "{url}");
        }
    }

    #[test]
    fn a_401_without_an_envelope_is_still_unauthorized() {
        for body in [&b"<html>401 Authorization Required</html>"[..], b"", b"{}"] {
            let err = parse_error_body(StatusCode::UNAUTHORIZED, body);
            assert!(matches!(err, ApiError::Unauthorized), "{body:?}: {err:?}");
        }
        // An envelope with its own code keeps it, so a reason is not lost.
        let err = parse_error_body(
            StatusCode::UNAUTHORIZED,
            br#"{"error":{"code":"VALIDATION_ERROR","message":"bad password"}}"#,
        );
        assert!(
            matches!(&err, ApiError::Api { message, .. } if message == "bad password"),
            "{err:?}"
        );
    }

    #[test]
    fn parse_error_body_falls_back_to_raw_text() {
        let err = parse_error_body(StatusCode::BAD_GATEWAY, b"<html>nginx</html>");
        match err {
            ApiError::Api { code, status, .. } => {
                assert_eq!(code, ErrorCode::Unknown);
                assert_eq!(status, 502);
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_second_401_hands_its_rate_limit_grant_back() {
        // 401, refresh, 401 again. Neither attempt reached the endpoint's
        // handler, so the server counted neither and the local mirror must not
        // strand the whole hourly poke allowance on them.
        let refreshed = response(
            "200 OK",
            &[],
            r#"{"data":{"idToken":"id2","rtdbToken":"rt2","rtdbUrl":"https://db.example"}}"#,
        );
        let c = client_served_by(vec![unauthorized(), refreshed, unauthorized()]).await;

        let err = c
            .send_with_refresh::<()>(
                EndpointKey::UsersPoke,
                None,
                Method::POST,
                "/v1/users/bob/poke",
                &[],
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ApiError::Unauthorized), "got {err:?}");
        assert_eq!(
            c.time_until_writable(EndpointKey::UsersPoke),
            Duration::ZERO,
            "poke is 1/hour, so an unrefunded retry costs an hour of budget the server never charged"
        );
        assert_eq!(
            c.inner
                .limiter
                .live_minute_grants(EndpointKey::EntriesCreate, None),
            None,
            "and nothing else was touched"
        );
    }

    #[tokio::test]
    async fn a_failed_refresh_is_not_reported_as_the_callers_own_rejection() {
        // The refresh sub-request answers 400, which is exactly what an expired
        // refreshToken does. Surfacing that status would look to `poke_user`
        // (users.rs) like the poke itself being refused, and it refunds on
        // 400/403/404, on top of the refund the 401 already took.
        let refresh_refused = response(
            "400 Bad Request",
            &[],
            r#"{"error":{"code":"VALIDATION_ERROR","message":"invalid refresh token"}}"#,
        );
        let c = client_served_by(vec![unauthorized(), refresh_refused]).await;

        let err = c
            .send_with_refresh::<()>(
                EndpointKey::UsersPoke,
                None,
                Method::POST,
                "/v1/users/bob/poke",
                &[],
                None,
            )
            .await
            .unwrap_err();

        assert!(
            !matches!(&err, ApiError::Api { status, .. } if matches!(*status, 400 | 403 | 404)),
            "a refresh failure must not wear the poke's uncharged-rejection statuses: {err:?}"
        );
        assert!(
            matches!(err, ApiError::Unauthorized),
            "a refused refresh is the session ending: {err:?}"
        );
        assert_eq!(
            c.time_until_writable(EndpointKey::UsersPoke),
            Duration::ZERO,
            "the one attempt that went out was refunded exactly once"
        );
    }

    #[tokio::test]
    async fn a_refresh_refused_for_the_account_says_why() {
        // v0.9.8 § Refresh Token: a banned, deleted or deletion-pending account
        // gets the login 403s from refresh too. Recasting those to a bare
        // `Unauthorized` would log the user out as "session expired" and leave
        // them signing in again only to be told the real reason.
        for (code, message, want) in [
            ("BANNED", "Account banned", AccountStatus::Banned),
            ("FORBIDDEN", "Account is deleted", AccountStatus::Deleted),
            (
                "FORBIDDEN",
                "Account is scheduled for deletion. Sign in again to keep it.",
                AccountStatus::DeletionPending,
            ),
        ] {
            let refused = response(
                "403 Forbidden",
                &[],
                &format!(r#"{{"error":{{"code":"{code}","message":"{message}"}}}}"#),
            );
            let c = client_served_by(vec![unauthorized(), refused]).await;
            let err = c
                .send_with_refresh::<()>(
                    EndpointKey::UsersPoke,
                    None,
                    Method::POST,
                    "/v1/users/bob/poke",
                    &[],
                    None,
                )
                .await
                .unwrap_err();
            assert_eq!(err.account_status(), Some(want), "{message}: {err:?}");
            assert!(
                !matches!(&err, ApiError::Api { .. }),
                "never a per-request status the caller could read as its own: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_poke_refused_for_the_account_is_not_charged() {
        // § Poke a User: "A rejected poke (400/403/404) doesn't count against
        // it". An account refusal is a 403 too, only typed apart, and the
        // reader who signs in again to keep the account must not find poking
        // locked for an hour the server never charged.
        let refused = response(
            "403 Forbidden",
            &[],
            r#"{"error":{"code":"FORBIDDEN","message":"Account is scheduled for deletion. Sign in again to keep it."}}"#,
        );
        let c = client_served_by(vec![refused]).await;
        let err = c.poke_user("bob").await.unwrap_err();
        assert_eq!(err.account_status(), Some(AccountStatus::DeletionPending));
        assert_eq!(
            c.time_until_writable(EndpointKey::UsersPoke),
            Duration::ZERO
        );
    }

    // ---- requests as the spec documents them ---------------------------------

    #[tokio::test]
    async fn a_reset_forgets_spent_budgets() {
        let c = client_served_by(vec![]).await;
        let _ = c
            .inner
            .limiter
            .acquire(EndpointKey::EntriesCreate, None)
            .await;
        let _ = c
            .inner
            .limiter
            .acquire(EndpointKey::EntriesCreate, None)
            .await;
        assert!(!c.time_until_writable(EndpointKey::EntriesCreate).is_zero());
        c.reset_rate_limits();
        assert_eq!(
            c.time_until_writable(EndpointKey::EntriesCreate),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn the_auth_routes_carry_no_bearer_and_the_documented_bodies() {
        let (c, seen) = client_recording(vec![
            ok(r#"{"idToken":"id9","refreshToken":"r9","rtdbUrl":"https://db.example"}"#),
            refreshed("id10"),
            ok(r#"{"sent":true}"#),
            ok(r#"{"available":true,"username":"neo"}"#),
        ])
        .await;
        c.login("me@example.com", "pw").await.unwrap();
        c.refresh().await.unwrap();
        assert!(c.resend_verification().await.unwrap());
        c.check_username("neo").await.unwrap();

        let seen = seen.lock().unwrap().clone();
        let routes: Vec<_> = seen.iter().map(|s| (s.method.as_str(), s.path())).collect();
        assert_eq!(
            routes,
            vec![
                ("POST", "/v1/auth/login"),
                ("POST", "/v1/auth/refresh"),
                ("POST", "/v1/auth/resend-verification"),
                ("POST", "/v1/auth/check-username"),
            ]
        );
        for s in &seen {
            assert_eq!(
                s.header("authorization"),
                None,
                "{} sends no bearer",
                s.path()
            );
        }
        assert_eq!(
            seen[0].json(),
            serde_json::json!({"email":"me@example.com","password":"pw"})
        );
        assert_eq!(seen[1].json(), serde_json::json!({"refreshToken":"r9"}));
        // § Resend Verification Email: the idToken goes in the body.
        assert_eq!(seen[2].json(), serde_json::json!({"idToken":"id10"}));
        assert_eq!(seen[3].json()["username"], "neo");
        // § Refresh Token keeps the refreshToken and replaces the rest.
        let t = c.tokens().await;
        assert_eq!(t.refresh_token, "r9");
        assert_eq!(t.id_token, "id10");
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_and_the_retry_carries_the_new_one() {
        let (c, seen) = client_recording(vec![
            unauthorized(),
            refreshed("id2"),
            ok(r#"{"postId":"p1","authorId":"u","authorUsername":"a","content":"c"}"#),
        ])
        .await;
        c.get_entry("p1").await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0].header("authorization"), Some("Bearer id1"));
        assert_eq!(seen[1].path(), "/v1/auth/refresh");
        assert_eq!(seen[2].header("authorization"), Some("Bearer id2"));
    }

    #[tokio::test]
    async fn a_resend_with_an_expired_token_refreshes_instead_of_signing_out() {
        let (c, seen) = client_recording(vec![
            unauthorized(),
            refreshed("id2"),
            ok(r#"{"sent":true}"#),
        ])
        .await;
        assert!(c.resend_verification().await.unwrap());
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0].json()["idToken"], "id1");
        assert_eq!(
            seen[2].json()["idToken"],
            "id2",
            "the retry sends the fresh token"
        );
        // 1/min: had the refused attempt kept its grant, the retry would have
        // waited a minute for its own. One grant is left: the one that went
        // through.
        assert_eq!(
            c.inner
                .limiter
                .live_minute_grants(EndpointKey::AuthResendVerification, None),
            Some(1)
        );
    }

    fn entry_json(id: &str) -> String {
        format!(r#"{{"postId":"{id}","authorId":"u","authorUsername":"a","content":"c"}}"#)
    }

    #[tokio::test]
    async fn entry_and_event_requests_match_the_spec() {
        let attendance = r#"{"postId":"p1","attending":true,"attendeesCount":1,"open":true}"#;
        let (c, seen) = client_recording(vec![
            ok(r#"{"postId":"p1","slug":"s"}"#),
            ok(r#"{"postId":"p1"}"#),
            ok(r#"{"flagged":true,"flagId":"f1","postId":"p1"}"#),
            page(&format!("[{}]", entry_json("p2")), "null"),
            ok(&entry_json("p3")),
            ok(attendance),
            ok(attendance),
            ok(attendance),
            page(r#"[{"userId":"u1","username":"neo"}]"#, r#""u1""#),
            ok(r#"{"replyId":"r1"}"#),
            ok(r#"{"watching":true}"#),
            ok(r#"{"watching":true}"#),
            ok(r#"{"watching":false}"#),
            page("[]", "null"),
            page("[]", "null"),
        ])
        .await;
        let event = crate::Event {
            title: " Party ".into(),
            location: None,
            link: None,
            start_at: time::OffsetDateTime::now_utc() + Duration::from_secs(86_400),
            end_at: None,
            utc_offset_minutes: 60,
        };
        c.create_entry(&crate::NewEntry {
            content: "hi".into(),
            topics: vec!["music".into(), "events".into()],
            replies_disabled: true,
            event: Some(event.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
        c.edit_entry(
            "p1",
            &crate::EntryEdit {
                event: crate::Patch::Clear,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        c.flag_entry("p1", Some("spam")).await.unwrap();
        c.list_jukebox(Some("p0"), Some(50), Some("Hip Hop"))
            .await
            .unwrap();
        c.get_entry_by_slug("someone", "my-post").await.unwrap();
        c.attendance("p1").await.unwrap();
        c.attend("p1").await.unwrap();
        c.unattend("p1").await.unwrap();
        c.list_attendees("p1", Some("u0"), None).await.unwrap();
        c.create_reply("p1", "hello", Some("r0"), &[])
            .await
            .unwrap();
        c.watch_status("p1").await.unwrap();
        c.watch_thread("p1").await.unwrap();
        c.unwatch_thread("p1").await.unwrap();
        c.list_watches(None, None).await.unwrap();
        c.list_topic_posts("c#", None, None).await.unwrap();

        let seen = seen.lock().unwrap().clone();
        let routes: Vec<_> = seen.iter().map(|s| (s.method.as_str(), s.path())).collect();
        assert_eq!(
            routes,
            vec![
                ("POST", "/v1/posts"),
                ("PATCH", "/v1/posts/p1"),
                ("POST", "/v1/posts/p1/flag"),
                ("GET", "/v1/posts"),
                ("GET", "/v1/users/someone/posts/my-post"),
                ("GET", "/v1/posts/p1/attend"),
                ("POST", "/v1/posts/p1/attend"),
                ("DELETE", "/v1/posts/p1/attend"),
                ("GET", "/v1/posts/p1/attendees"),
                ("POST", "/v1/replies"),
                ("GET", "/v1/posts/p1/watch"),
                ("POST", "/v1/posts/p1/watch"),
                ("DELETE", "/v1/posts/p1/watch"),
                ("GET", "/v1/watches"),
                ("GET", "/v1/topics/c%23/posts"),
            ]
        );
        let create = seen[0].json();
        assert_eq!(create["repliesDisabled"], true);
        assert_eq!(
            create["topics"],
            serde_json::json!(["music"]),
            "events is the server's"
        );
        assert_eq!(create["event"]["title"], "Party", "trimmed");
        assert_eq!(seen[1].json(), serde_json::json!({"event": null}));
        assert_eq!(seen[2].json(), serde_json::json!({"reason": "spam"}));
        let feed = seen[3].query();
        for pair in [
            ("audio", "1"),
            ("genre", "hip-hop"),
            ("cursor", "p0"),
            ("limit", "50"),
        ] {
            assert!(
                feed.contains(&(pair.0.to_string(), pair.1.to_string())),
                "{pair:?} in {feed:?}"
            );
        }
        assert!(
            seen[6].body.is_empty() || seen[6].json().is_null(),
            "attend has no body"
        );
        let attendees = seen[8].query();
        assert!(
            attendees.contains(&("cursor".into(), "u0".into())),
            "{attendees:?}"
        );
        assert_eq!(
            seen[9].json(),
            serde_json::json!({"postId":"p1","content":"hello","parentReplyId":"r0"})
        );
    }

    #[tokio::test]
    async fn search_requests_match_the_spec() {
        let (c, seen) = client_recording(vec![
            ok(r#"{"users":[],"posts":[],"replies":[]}"#),
            page(r#"[{"type":"post","postId":"p1"}]"#, r#""1""#),
        ])
        .await;
        c.search_all("neon").await.unwrap();
        let (_, next) = c
            .search_typed("neon", crate::SearchType::Posts, 0)
            .await
            .unwrap();
        assert_eq!(
            next.as_deref(),
            Some("1"),
            "§ Search: cursor is the next page"
        );
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen[0].path(), "/v1/search");
        let all = seen[0].query();
        assert!(all.contains(&("q".into(), "neon".into())));
        assert!(all.contains(&("type".into(), "all".into())));
        let typed = seen[1].query();
        assert!(typed.contains(&("type".into(), "posts".into())));
        assert!(typed.contains(&("page".into(), "0".into())));
    }

    #[tokio::test]
    async fn the_cmail_delete_request_matches_the_spec() {
        let (c, seen) = client_recording(vec![ok(
            r#"{"conversationId":"c1","messageId":"m1","deleted":true}"#,
        )])
        .await;
        assert!(c.delete_cmail_message("c1", "m1").await.unwrap().deleted);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            (seen[0].method.as_str(), seen[0].path()),
            ("DELETE", "/v1/cmail/c1/messages/m1")
        );
    }

    // ---- error codes ---------------------------------------------------------

    #[test]
    fn every_documented_error_code_has_its_documented_status() {
        // § Error Codes, row by row.
        for (code, status) in [
            ("UNAUTHORIZED", 401),
            ("FORBIDDEN", 403),
            ("BANNED", 403),
            ("EMAIL_NOT_VERIFIED", 403),
            ("NOT_FOUND", 404),
            ("VALIDATION_ERROR", 400),
            ("CONFLICT", 409),
            ("RATE_LIMITED", 429),
            ("INTERNAL_ERROR", 500),
            ("BAD_GATEWAY", 502),
        ] {
            let parsed: ErrorCode = serde_json::from_str(&format!("\"{code}\"")).unwrap();
            assert_eq!(parsed.http_status(), status, "{code}");
        }
    }

    #[test]
    fn an_unverified_email_is_not_an_account_refusal() {
        // Also a 403 any call can answer with, but the session is fine
        // (§ Access): it must stay a plain error, never end the session.
        let err = parse_error_body(
            StatusCode::FORBIDDEN,
            br#"{"error":{"code":"EMAIL_NOT_VERIFIED","message":"Email not verified"}}"#,
        );
        assert!(
            matches!(
                err,
                ApiError::Api {
                    code: ErrorCode::EmailNotVerified,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    // ---- § Poke a User: a rejected poke is not charged -----------------------

    #[tokio::test]
    async fn a_rejected_poke_is_refunded_and_a_delivered_one_is_not() {
        for status in ["400 Bad Request", "403 Forbidden", "404 Not Found"] {
            let code = match status {
                "400 Bad Request" => "VALIDATION_ERROR",
                "403 Forbidden" => "FORBIDDEN",
                _ => "NOT_FOUND",
            };
            let c = client_served_by(vec![response(
                status,
                &[],
                &format!(r#"{{"error":{{"code":"{code}","message":"no"}}}}"#),
            )])
            .await;
            assert!(c.poke_user("bob").await.is_err());
            assert_eq!(
                c.time_until_writable(EndpointKey::UsersPoke),
                Duration::ZERO,
                "{status} is not charged"
            );
        }
        let c = client_served_by(vec![response(
            "201 Created",
            &[],
            r#"{"data":{"poked":true,"username":"bob"}}"#,
        )])
        .await;
        c.poke_user("bob").await.unwrap();
        assert!(
            !c.time_until_writable(EndpointKey::UsersPoke).is_zero(),
            "a delivered poke spends the hour"
        );
        let c = client_served_by(vec![throttled("30")]).await;
        assert!(c.poke_user("bob").await.is_err());
        assert!(
            !c.time_until_writable(EndpointKey::UsersPoke).is_zero(),
            "a 429 is not refunded"
        );
    }

    #[test]
    fn a_path_segment_from_data_stays_one_segment() {
        assert_eq!(seg("music").unwrap(), "music");
        assert_eq!(seg("hip-hop_2.0~").unwrap(), "hip-hop_2.0~");
        assert_eq!(seg("c#").unwrap(), "c%23");
        assert_eq!(seg("a?b/c").unwrap(), "a%3Fb%2Fc");
        assert_eq!(seg("café").unwrap(), "caf%C3%A9");
        for dots in ["", ".", ".."] {
            assert!(seg(dots).is_err(), "{dots:?}");
        }
        // And through the URL join the client uses, it is still one segment.
        let base = Url::parse("https://api.example/").unwrap();
        let url = base
            .join(&format!("/v1/topics/{}/posts", seg("a?b").unwrap()))
            .unwrap();
        assert_eq!(url.path(), "/v1/topics/a%3Fb/posts");
        assert_eq!(url.query(), None);
    }

    #[test]
    fn an_account_403_leaves_the_per_action_error_type() {
        let err = parse_error_body(
            StatusCode::FORBIDDEN,
            br#"{"error":{"code":"FORBIDDEN","message":"Account is deleted"}}"#,
        );
        assert_eq!(err.account_status(), Some(AccountStatus::Deleted));

        // An ordinary refusal stays one.
        let err = parse_error_body(
            StatusCode::FORBIDDEN,
            br#"{"error":{"code":"FORBIDDEN","message":"Not your message"}}"#,
        );
        assert!(
            matches!(
                err,
                ApiError::Api {
                    code: ErrorCode::Forbidden,
                    status: 403,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_server_error_on_refresh_does_not_end_the_session() {
        // The refresh hits a 503 from a proxy, or a 500 from the server. That
        // is an outage, not a verdict on the refresh token, so it must not
        // become `Unauthorized`, which the TUI answers by logging out and
        // deleting the saved session.
        for (status, body) in [
            (
                "500 Internal Server Error",
                r#"{"error":{"code":"INTERNAL_ERROR","message":"boom"}}"#,
            ),
            ("503 Service Unavailable", "upstream unavailable"),
        ] {
            let c = client_served_by(vec![unauthorized(), response(status, &[], body)]).await;
            let err = c
                .send_with_refresh::<()>(
                    EndpointKey::EntriesGet,
                    None,
                    Method::GET,
                    "/v1/posts/p1",
                    &[],
                    None,
                )
                .await
                .unwrap_err();
            assert!(!err.is_unauthorized(), "{status}: {err:?}");
            assert!(
                matches!(err, ApiError::Api { status: s, .. } if s >= 500),
                "{status}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_refresh_that_never_reached_the_server_stays_a_transport_error() {
        // The 401 arrives, then the server is gone: the refresh fails with no
        // response at all. That says nothing about the session, so it must not
        // be laundered into "signed out" and cost the user their offline
        // indication.
        let c = client_served_by(vec![unauthorized()]).await;
        let err = c
            .send_with_refresh::<()>(
                EndpointKey::UsersPoke,
                None,
                Method::POST,
                "/v1/users/bob/poke",
                &[],
                None,
            )
            .await
            .unwrap_err();
        assert!(err.is_transport(), "got {err:?}");
    }

    #[tokio::test]
    async fn every_429_reaches_the_limiter_including_the_last() {
        // Four 429s: the three retried ones carry no wait, the final one asks
        // for 30s. Nothing else can teach the limiter about this endpoint,
        // which the spec documents with no limit at all, so if the 429 isn't
        // fed back the next call fires straight into another one.
        let c = client_served_by(vec![
            throttled("0"),
            throttled("0"),
            throttled("0"),
            throttled("30"),
        ])
        .await;
        assert_eq!(
            c.time_until_writable(EndpointKey::EntriesGet),
            Duration::ZERO,
            "the endpoint declares no client-side limit"
        );

        let err = c
            .send_with_refresh::<()>(
                EndpointKey::EntriesGet,
                None,
                Method::GET,
                "/v1/posts/p1",
                &[],
                None,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(
                err,
                ApiError::RateLimited {
                    retry_after_secs: 30
                }
            ),
            "got {err:?}"
        );
        let wait = c.time_until_writable(EndpointKey::EntriesGet);
        assert!(
            wait > Duration::from_secs(25) && wait <= Duration::from_secs(30),
            "the server's Retry-After must gate the next call, got {wait:?}"
        );
    }

    #[tokio::test]
    async fn each_429_retry_draws_its_own_grant() {
        // One acquire must not put two requests on the wire: the retry is
        // another request as far as the server's window is concerned.
        let created = response("201 Created", &[], r#"{"data":{"postId":"p1"}}"#);
        let c = client_served_by(vec![throttled("0"), created]).await;

        c.send_with_refresh::<()>(
            EndpointKey::EntriesCreate,
            None,
            Method::POST,
            "/v1/posts",
            &[],
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            c.inner
                .limiter
                .live_minute_grants(EndpointKey::EntriesCreate, None),
            Some(2),
            "two requests went out, so the 2/min budget owes two grants"
        );
        assert!(
            !c.time_until_writable(EndpointKey::EntriesCreate).is_zero(),
            "and the budget is spent until the window rolls"
        );
    }

    #[tokio::test]
    async fn a_429_retry_stops_at_the_modelled_budget_instead_of_blocking_on_it() {
        // EntriesCreate is 2/min, so the first attempt and one retry spend the
        // window and the next retry has nothing to draw on. Waiting for the
        // window to roll would hang the caller, which on the 1/hour poke budget
        // means the best part of an hour, so the 429 is surfaced instead even
        // though two retries were still allowed.
        let c = client_served_by(vec![throttled("0"); 4]).await;

        let err = c
            .send_with_refresh::<()>(
                EndpointKey::EntriesCreate,
                None,
                Method::POST,
                "/v1/posts",
                &[],
                None,
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ApiError::RateLimited { .. }), "got {err:?}");
        assert_eq!(
            c.inner
                .limiter
                .live_minute_grants(EndpointKey::EntriesCreate, None),
            Some(2),
            "only the two requests the budget could pay for went out, not four"
        );
    }

    #[tokio::test]
    async fn the_flag_call_sites_share_one_budget() {
        // § Flag an Entry: the flag endpoints share a single 5/min, 20/hour,
        // 50/day budget. Drive the entry and reply call sites alternately and
        // prove they draw on one budget rather than one each. Split into a key
        // per endpoint, the client would spend a multiple of what the server
        // allows and sail past its own limiter into a 429.
        // § Flag an Entry: a new report is a 201 naming what was reported.
        let flagged = response(
            "201 Created",
            &[],
            r#"{"data":{"postId":"p1","flagged":true,"flagId":"f1"}}"#,
        );
        let c = client_served_by(vec![flagged; 5]).await;

        c.flag_entry("p1", None).await.unwrap();
        c.flag_reply("r1", None).await.unwrap();
        c.flag_circ_message("general", "m1", None).await.unwrap();
        c.flag_reply("r2", None).await.unwrap();
        c.flag_circ_message("lounge", "m2", None).await.unwrap();

        assert_eq!(
            c.inner.limiter.live_minute_grants(EndpointKey::Flag, None),
            Some(5),
            "five flags across all three endpoints, one budget"
        );
        assert_eq!(
            c.inner
                .limiter
                .live_minute_grants(EndpointKey::Flag, Some("general")),
            None,
            "flagging is unscoped, so a room never gets a budget of its own"
        );
        assert!(
            !c.time_until_writable(EndpointKey::Flag).is_zero(),
            "the shared 5/min budget is spent, so a sixth flag of any kind waits"
        );
    }

    #[tokio::test]
    async fn marking_all_read_keeps_calling_until_the_server_says_it_is_done() {
        // § Mark All as Read marks at most 5,000 per call and reports `hasMore`
        // while unread notifications remain. One call would leave a big inbox
        // partly unread under a name that promises otherwise, so the client
        // calls again until the server clears the flag and returns the total.
        let pass = |body: &str| response("200 OK", &[], body);
        let c = client_served_by(vec![
            pass(r#"{"data":{"updated":5000,"hasMore":true}}"#),
            pass(r#"{"data":{"updated":5000,"hasMore":true}}"#),
            pass(r#"{"data":{"updated":12,"hasMore":false}}"#),
        ])
        .await;

        let updated = c.mark_all_notifications_read().await.unwrap();
        assert_eq!(updated, 10_012, "every pass counts towards the total");
    }

    #[tokio::test]
    async fn marking_all_read_stops_when_a_pass_makes_no_progress() {
        // `hasMore` with nothing marked cannot be made to advance by asking
        // again, so the loop stops instead of hammering the endpoint. The test
        // server has exactly one response to give: a second request would find
        // the listener gone and fail as a transport error, which is what proves
        // the loop stopped rather than merely finished.
        let c = client_served_by(vec![response(
            "200 OK",
            &[],
            r#"{"data":{"updated":0,"hasMore":true}}"#,
        )])
        .await;

        let updated = c.mark_all_notifications_read().await.unwrap();
        assert_eq!(updated, 0);
    }

    #[tokio::test]
    async fn presence_and_typing_call_sites_charge_both_of_their_budgets() {
        // § Rate Limits caps presence at 15 per room and 90 overall, and C-Mail
        // typing at 40 per conversation and 120 overall. The call sites have to
        // pass the roomId / conversationId as the limiter scope, or one room
        // could spend the whole overall allowance without its own budget ever
        // noticing.
        // Both halves of each pair are driven: the announce/set call site and
        // the leave/clear one share a budget, so a scope missing from either
        // leaks the same way.
        let ok = response("200 OK", &[], r#"{"data":{"ok":true}}"#);
        let c = client_served_by(vec![ok.clone(), ok.clone(), ok.clone(), ok]).await;

        c.announce_circ_presence("general", None).await.unwrap();
        c.leave_circ_room("general").await.unwrap();
        c.set_cmail_typing("c1").await.unwrap();
        c.clear_cmail_typing("c1").await.unwrap();

        let limiter = &c.inner.limiter;
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CircPresence, Some("general")),
            Some(2),
            "the room's own 15/min budget was charged by both call sites"
        );
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CircPresence, None),
            Some(2),
            "and so was the 90/min overall budget"
        );
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CircPresence, Some("lounge")),
            None,
            "but no other room's"
        );

        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CmailTyping, Some("c1")),
            Some(2),
            "the conversation's own 40/min budget was charged by both call sites"
        );
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CmailTyping, None),
            Some(2),
            "and so was the 120/min overall budget"
        );
        assert_eq!(
            limiter.live_minute_grants(EndpointKey::CmailTyping, Some("c2")),
            None,
            "but no other conversation's"
        );
    }

    fn account(who: &str) -> Tokens {
        Tokens {
            id_token: format!("id-{who}"),
            refresh_token: format!("refresh-{who}"),
            ..Tokens::default()
        }
    }

    /// Answers each connection in turn after its own delay.
    async fn slow_client(
        script: Vec<(u64, String)>,
    ) -> (Client, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (ms, body) in script {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let raw = read_request(&mut sock).await;
                log.lock().unwrap().push(Seen::parse(&raw));
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let _ = sock.write_all(body.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let c = Client::builder()
            .base_url_str(&format!("http://{addr}"))
            .unwrap()
            .build()
            .unwrap();
        c.set_tokens(account("A")).await;
        (c, seen)
    }

    #[tokio::test]
    async fn a_held_write_never_goes_out_as_the_next_account() {
        let (c, seen) = slow_client(vec![(0, ok(r#"{"postId":"p"}"#))]).await;
        // The window is full: the third post in a minute, or a 429.
        c.inner
            .limiter
            .penalise(EndpointKey::EntriesCreate, Duration::from_millis(400));
        let held = tokio::spawn({
            let c = c.clone();
            async move {
                c.create_entry(&crate::NewEntry {
                    content: "A's private thoughts".into(),
                    ..Default::default()
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        c.clear_tokens().await;
        c.set_tokens(account("B")).await;
        let _ = held.await;
        let seen = seen.lock().unwrap();
        assert!(
            seen.is_empty(),
            "A's post was published with {:?}: {}",
            seen[0].header("authorization"),
            seen[0].body
        );
    }

    #[tokio::test]
    async fn a_401_after_a_switch_is_not_retried_as_the_next_account() {
        let (c, seen) = slow_client(vec![
            (300, unauthorized()),
            (0, refreshed("id-B2")),
            (0, ok(r#"{"postId":"p"}"#)),
        ])
        .await;
        let sent = tokio::spawn({
            let c = c.clone();
            async move {
                c.create_entry(&crate::NewEntry {
                    content: "from A".into(),
                    ..Default::default()
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.set_tokens(account("B")).await;
        let _ = sent.await;
        let auths: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST" && r.path() == "/v1/posts")
            .map(|r| r.header("authorization").unwrap_or_default().to_string())
            .collect();
        assert_eq!(auths, ["Bearer id-A"]);
    }

    #[tokio::test]
    async fn a_refresh_does_not_outlive_its_login() {
        let (c, _) = slow_client(vec![(300, refreshed("id-A2"))]).await;
        let r = tokio::spawn({
            let c = c.clone();
            async move { c.refresh().await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.clear_tokens().await;
        c.set_tokens(account("B")).await;
        let _ = r.await;
        let t = c.tokens().await;
        assert_eq!(
            (t.id_token.as_str(), t.refresh_token.as_str()),
            ("id-B", "refresh-B")
        );
    }
}
