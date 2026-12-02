use crate::auth::now_epoch;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use rand::Rng;
use sha2::{Digest, Sha256};

use crate::auth::loopback;
use crate::auth::{TokenProvider, TokenResponse};
use crate::error::CliError;
use crate::secrets::{AccountSecrets, CachedToken, SecretStore};

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

#[must_use]
pub fn generate_pkce() -> Pkce {
    let verifier = random_token(64);
    Pkce {
        challenge: challenge_for_verifier(&verifier),
        verifier,
    }
}

#[must_use]
pub fn generate_state() -> String {
    random_token(32)
}

fn random_token(length: usize) -> String {
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::rng();
    (0..length)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

fn challenge_for_verifier(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Builds NetSuite's OAuth 2.0 authorize URL under `app_base`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `app_base` does not form a valid URL (for example, an account id
/// containing a space).
pub fn authorize_url(
    app_base: &str,
    client_id: &str,
    redirect_uri: &str,
    scopes: &[&str],
    state: &str,
    challenge: &str,
) -> Result<String, CliError> {
    let mut url = url::Url::parse(&format!("{app_base}/app/login/oauth2/authorize.nl"))
        .map_err(|parse_error| {
            CliError::Usage(format!("invalid NetSuite URL {app_base}: {parse_error}"))
        })?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scopes.join(" "))
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url.to_string())
}

/// What NetSuite's authorization callback carries besides the code: the internal IDs of the
/// user (`entity`) and role that just logged in, plus the account (`company`) the login landed
/// in. They're recorded so the certificate rotation API (`account cert upload`) can default its
/// required entity/role mapping fields later.
#[derive(Debug, PartialEq)]
pub struct AuthCodeGrant {
    pub code: String,
    pub entity: Option<String>,
    pub role: Option<String>,
    /// The account id the login landed in (e.g. `1234567_SB1`), reported by NetSuite as the
    /// callback's `company` parameter. This is what makes account discovery possible when the
    /// authorize URL went to system.netsuite.com instead of a specific account's host.
    pub company: Option<String>,
}

/// Parses the query string of NetSuite's OAuth redirect into an [`AuthCodeGrant`].
///
/// # Errors
///
/// Returns [`CliError::Auth`] if the callback carries an `error` parameter, if its `state` does
/// not match `expected_state`, or if it has no authorization `code`.
pub fn parse_callback_query(query: &str, expected_state: &str) -> Result<AuthCodeGrant, CliError> {
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let lookup = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    if let Some(oauth_error) = lookup("error") {
        return Err(CliError::Auth(format!(
            "authorization denied: {oauth_error}"
        )));
    }
    if lookup("state").as_deref() != Some(expected_state) {
        return Err(CliError::Auth(
            "state mismatch in OAuth callback — possible CSRF, aborting".into(),
        ));
    }
    let code =
        lookup("code").ok_or_else(|| CliError::Auth("no authorization code in callback".into()))?;
    Ok(AuthCodeGrant {
        code,
        entity: lookup("entity"),
        role: lookup("role"),
        company: lookup("company"),
    })
}

/// Exchanges an authorization code (plus its PKCE verifier) for tokens at `token_url`.
///
/// # Errors
///
/// Returns [`CliError::Network`] if the request cannot be sent or the response body cannot be
/// read, and [`CliError::Auth`] if the token endpoint returns a non-success status or a body that
/// is not a valid token response.
pub async fn exchange_code(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<TokenResponse, CliError> {
    post_token(
        http,
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
            ("client_id", client_id),
        ],
    )
    .await
}

/// Exchanges a refresh token for a new access token at `token_url`.
///
/// # Errors
///
/// Returns [`CliError::Network`] if the request cannot be sent or the response body cannot be
/// read, and [`CliError::Auth`] if the token endpoint returns a non-success status (for example an
/// expired or revoked refresh token) or a body that is not a valid token response.
pub async fn refresh(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<TokenResponse, CliError> {
    post_token(
        http,
        token_url,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
        ],
    )
    .await
}

async fn post_token(
    http: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse, CliError> {
    let response = http
        .post(token_url)
        .form(form)
        .send()
        .await
        .map_err(|send_error| CliError::Network(format!("token request failed: {send_error}")))?;
    let status = response.status();
    let body = response.text().await.map_err(|read_error| {
        CliError::Network(format!("reading token response failed: {read_error}"))
    })?;
    if !status.is_success() {
        return Err(CliError::Auth(format!(
            "token endpoint returned {status}: {body}"
        )));
    }
    serde_json::from_str(&body)
        .map_err(|parse_error| CliError::Auth(format!("bad token response: {parse_error}")))
}

pub struct AuthCodeProvider {
    http: reqwest::Client,
    alias: String,
    token_url: String,
    client_id: String,
    store: Arc<dyn SecretStore>,
}

impl AuthCodeProvider {
    pub fn new(
        http: reqwest::Client,
        alias: String,
        token_url: String,
        client_id: String,
        store: Arc<dyn SecretStore>,
    ) -> Self {
        AuthCodeProvider {
            http,
            alias,
            token_url,
            client_id,
            store,
        }
    }

    async fn refresh_access_token(&self) -> Result<String, CliError> {
        let Some(AccountSecrets::AuthCode {
            refresh_token: Some(current_refresh),
            ..
        }) = self.store.get(&self.alias)?
        else {
            return Err(CliError::Auth(format!(
                "no refresh token for '{}'; run `netsuite-cli account add {} --flow auth-code …` to re-authenticate",
                self.alias, self.alias
            )));
        };
        let token = refresh(&self.http, &self.token_url, &self.client_id, &current_refresh)
            .await
            .map_err(|refresh_error| {
                CliError::Auth(format!(
                    "refresh failed ({refresh_error}); re-authenticate with `netsuite-cli account add {} --flow auth-code …`",
                    self.alias
                ))
            })?;
        match &token.refresh_token {
            Some(rotated_refresh) => {
                self.store
                    .set(
                        &self.alias,
                        &AccountSecrets::AuthCode {
                            client_id: self.client_id.clone(),
                            refresh_token: Some(rotated_refresh.clone()),
                        },
                    )
                    .map_err(|store_error| {
                        // NetSuite has already invalidated the old refresh token server-side by
                        // this point (refresh tokens are one-time-use), so there's no safe
                        // fallback — the fresh access token we hold in memory can't be persisted
                        // for reuse either without the rotated refresh token to pair it with next
                        // time. Make the account's broken state explicit instead of surfacing a
                        // bare keychain error that gives no indication the account now needs
                        // re-authentication.
                        CliError::Auth(format!(
                            "NetSuite rotated the refresh token but saving it to the keychain \
                             failed ({store_error}); this account must be re-authenticated: run \
                             `netsuite-cli account add {} --flow auth-code …`",
                            self.alias
                        ))
                    })?;
            }
            None => {
                // NetSuite documents that it rotates the refresh token on every use, so a
                // successful refresh response without one is unexpected — but the old refresh
                // token is still one-time-use and has already been invalidated server-side by
                // this call regardless. Don't fail the command that just got a perfectly good
                // access token; warn instead so the eventual "refresh failed" on the next
                // expiry isn't a surprise with no history to explain it.
                eprintln!(
                    "warning: NetSuite's refresh response for '{}' did not include a new \
                     refresh token; the stored one is one-time-use and has already been \
                     invalidated, so the next refresh will likely fail — if it does, \
                     re-authenticate with `netsuite-cli account add {} --flow auth-code …`",
                    self.alias, self.alias
                );
            }
        }
        let now_epoch = now_epoch();
        self.store.set_token(
            &self.alias,
            &CachedToken {
                access_token: token.access_token.clone(),
                expires_at_epoch: now_epoch + token.expires_in,
            },
        )?;
        Ok(token.access_token)
    }
}

impl TokenProvider for AuthCodeProvider {
    fn access_token<'life>(
        &'life self,
    ) -> Pin<Box<dyn Future<Output = Result<String, CliError>> + Send + 'life>> {
        Box::pin(async move {
            let now_epoch = now_epoch();
            if let Some(cached) = self.store.get_token(&self.alias)?
                && cached.is_valid_at(now_epoch)
            {
                return Ok(cached.access_token);
            }
            self.refresh_access_token().await
        })
    }

    fn invalidate(&self) {
        let _ = self.store.delete_token(&self.alias);
    }
}

/// The account a completed login belongs to: a pinned --account-id wins (trusted, user-supplied,
/// used as-is); otherwise the callback's `company` parameter (present when authorizing via
/// system.netsuite.com) is required and validated — without it, or with a value that doesn't look
/// like a NetSuite account id, the CLI cannot know which account issued the grant.
///
/// # Errors
///
/// Returns [`CliError::Auth`] if no `pinned` id was given and `company` is missing or does not
/// look like a NetSuite account id.
pub fn resolved_account_id(
    pinned: Option<&str>,
    company: Option<&str>,
) -> Result<String, CliError> {
    pinned
        .map(str::to_string)
        .or_else(|| {
            company
                .filter(|candidate| looks_like_netsuite_account_id(candidate))
                .map(str::to_string)
        })
        .ok_or_else(|| {
            CliError::Auth(
                "NetSuite's callback did not report which account was chosen — re-run with \
                 --account-id <id>"
                    .into(),
            )
        })
}

/// Whether `candidate` has NetSuite's account-id shape: a nonempty run of ASCII alphanumerics
/// (covers numeric ids like `1234567` and letter-prefixed test-drive/partner ids like
/// `TSTDRV1234567`), optionally followed by one underscore and an alphanumeric suffix (e.g.
/// `1234567_SB1`). The callback's `company` value becomes a URL host
/// (`crate::account::rest_base`), so this is a security boundary, not just cosmetic validation —
/// it rejects things like `evil.example/x` that would otherwise redirect the token exchange (auth
/// code + PKCE verifier) to an attacker-controlled host: `.` and `/` can't appear in an
/// alphanumeric run, so there's no way to escape the `*.suitetalk.api.netsuite.com` suffix.
fn looks_like_netsuite_account_id(candidate: &str) -> bool {
    let (base, rest) = match candidate.split_once('_') {
        Some((base, suffix)) => (base, Some(suffix)),
        None => (candidate, None),
    };
    if base.is_empty() || !base.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return false;
    }
    match rest {
        Some(suffix) => !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_alphanumeric()),
        None => true,
    }
}

/// A completed interactive login: the token NetSuite issued, the account it landed in
/// (pinned or discovered), plus the entity/role IDs its callback reported for the user who
/// logged in.
pub struct LoginOutcome {
    pub token: TokenResponse,
    pub account_id: String,
    pub entity: Option<String>,
    pub role: Option<String>,
}

/// Interactive login: opens the browser at the authorize URL, then either reads the
/// pasted redirect URL (`paste_mode`) or runs a one-shot HTTP loopback listener to
/// catch the redirect itself. The redirect URI must match one registered on the
/// integration record exactly, so a record set up for an older CLI version (which used
/// `https://localhost:{port}/callback`) needs the `http://` URI added.
///
/// With `account_id: None` the authorize URL goes to system.netsuite.com, NetSuite shows its
/// own account/role chooser during login, and the chosen account arrives in the callback's
/// `company` parameter — which is why the token URL can only be built after the callback.
///
/// # Errors
///
/// Returns [`CliError::Network`] if the loopback listener cannot bind or accept a connection, and
/// [`CliError::Auth`] if the pasted URL cannot be read, the callback is denied, has a mismatched
/// `state` or no code, or reports no usable account id (see [`resolved_account_id`]). Errors from
/// the token exchange are those of [`exchange_code`].
pub async fn run_login_flow(
    http: &reqwest::Client,
    account_id: Option<&str>,
    client_id: &str,
    port: u16,
    paste_mode: bool,
) -> Result<LoginOutcome, CliError> {
    let pkce = generate_pkce();
    let state = generate_state();
    let redirect_uri = format!("http://localhost:{port}/callback");
    let scopes = ["restlets", "rest_webservices", "suite_analytics"];
    let app_base = match account_id {
        Some(pinned) => crate::account::app_base(pinned),
        None => "https://system.netsuite.com".to_string(),
    };
    let url = authorize_url(
        &app_base,
        client_id,
        &redirect_uri,
        &scopes,
        &state,
        &pkce.challenge,
    )?;

    eprintln!("Open this URL to log in (or it will open automatically):\n{url}");
    let _ = webbrowser::open(&url);

    let grant = if paste_mode {
        loopback::read_pasted_redirect(|query| parse_callback_query(query, &state))?
    } else {
        loopback::listen_for_redirect(port, |query| parse_callback_query(query, &state)).await?
    };

    let resolved = resolved_account_id(account_id, grant.company.as_deref())?;
    let token_url = format!(
        "{}/services/rest/auth/oauth2/v1/token",
        crate::account::rest_base(&resolved)
    );
    let token = exchange_code(
        http,
        &token_url,
        client_id,
        &grant.code,
        &redirect_uri,
        &pkce.verifier,
    )
    .await?;
    Ok(LoginOutcome {
        token,
        account_id: resolved,
        entity: grant.entity,
        role: grant.role,
    })
}

#[cfg(test)]
mod provider_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_test_vector() {
        let challenge = challenge_for_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn generated_pkce_and_state_meet_netsuite_rules() {
        let pkce = generate_pkce();
        assert!(pkce.verifier.len() >= 43 && pkce.verifier.len() <= 128);
        assert!(
            pkce.verifier
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "-._~".contains(ch))
        );
        let state = generate_state();
        assert!(state.len() >= 22 && state.len() <= 1024);
    }

    #[test]
    fn authorize_url_rejects_malformed_base() {
        let error = authorize_url(
            "https://1234 567.app.netsuite.com",
            "cid",
            "http://localhost:8899/callback",
            &["restlets"],
            "STATE",
            "CHALLENGE",
        )
        .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "got: {error:?}");
    }

    #[test]
    fn authorize_url_contains_all_required_params() {
        let url = authorize_url(
            "https://123456-sb1.app.netsuite.com",
            "cid",
            "http://localhost:8899/callback",
            &["rest_webservices", "restlets"],
            "STATESTATESTATESTATE22",
            "CHALLENGE",
        )
        .unwrap();
        assert!(
            url.starts_with("https://123456-sb1.app.netsuite.com/app/login/oauth2/authorize.nl?")
        );
        for expected in [
            "response_type=code",
            "client_id=cid",
            "code_challenge_method=S256",
            "code_challenge=CHALLENGE",
            "state=STATESTATESTATESTATE22",
            "scope=rest_webservices+restlets",
            "redirect_uri=http%3A%2F%2Flocalhost%3A8899%2Fcallback",
        ] {
            assert!(url.contains(expected), "missing {expected} in {url}");
        }
    }

    #[test]
    fn callback_query_parsing_extracts_code_and_validates_state() {
        let parsed = parse_callback_query(
            "code=abc123&state=EXPECTED&role=3&entity=9&company=1234567_SB1",
            "EXPECTED",
        )
        .unwrap();
        assert_eq!(parsed.code, "abc123");
        assert_eq!(parsed.entity.as_deref(), Some("9"));
        assert_eq!(parsed.role.as_deref(), Some("3"));
        assert_eq!(parsed.company.as_deref(), Some("1234567_SB1"));
        assert!(parse_callback_query("code=abc&state=WRONG", "EXPECTED").is_err());
        assert!(parse_callback_query("error=access_denied&state=EXPECTED", "EXPECTED").is_err());
    }

    #[test]
    fn callback_without_entity_role_or_company_still_yields_the_code() {
        let parsed = parse_callback_query("code=abc123&state=EXPECTED", "EXPECTED").unwrap();
        assert_eq!(parsed.code, "abc123");
        assert!(parsed.entity.is_none());
        assert!(parsed.role.is_none());
        assert!(parsed.company.is_none());
    }

    #[test]
    fn resolved_account_id_prefers_pinned_then_company_then_errors() {
        assert_eq!(
            resolved_account_id(Some("1234567"), Some("7654321_SB1")).unwrap(),
            "1234567"
        );
        assert_eq!(
            resolved_account_id(None, Some("7654321_SB1")).unwrap(),
            "7654321_SB1"
        );
        assert_eq!(
            resolved_account_id(None, Some("7654321_RP")).unwrap(),
            "7654321_RP"
        );
        assert_eq!(
            resolved_account_id(None, Some("TSTDRV1234567")).unwrap(),
            "TSTDRV1234567"
        );
        let error = resolved_account_id(None, None).unwrap_err();
        match error {
            CliError::Auth(message) => assert!(message.contains("--account-id")),
            other => panic!("expected Auth error, got {other:?}"),
        }
    }

    #[test]
    fn resolved_account_id_rejects_a_company_that_is_not_a_netsuite_account_id() {
        let empty_company_error = resolved_account_id(None, Some("")).unwrap_err();
        match empty_company_error {
            CliError::Auth(message) => assert!(message.contains("--account-id")),
            other => panic!("expected Auth error, got {other:?}"),
        }

        let malicious_company_error =
            resolved_account_id(None, Some("evil.example/x")).unwrap_err();
        match malicious_company_error {
            CliError::Auth(message) => assert!(message.contains("--account-id")),
            other => panic!("expected Auth error, got {other:?}"),
        }
    }
}
