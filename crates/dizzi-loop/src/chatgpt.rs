//! Sign in with ChatGPT for plan usage (docs/subscriptions.md): dizzi
//! registers itself with the human's ChatGPT account through the browser
//! (OpenAI's flow for open-source local clients), and its requests to the
//! Responses API then count against their plan, not an API key.
//!
//! The credentials are dizzi's own, never Codex's: one JSON record in
//! `~/.dizzi/chatgpt-key` (0600, out of the bash sandbox's reach), and this
//! machine's host id in `~/.dizzi/chatgpt-host`. Access tokens last an
//! hour and are refreshed under a lock, since the refresh token rotates and
//! two sessions refreshing at once would end the grant.
//!
//! The URL, callback, claim and refresh rules are pure; the rest is IO.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp::oauth::{open_browser, pkce_challenge, random, token_request, wait_for_callback};

pub const ISSUER: &str = "https://auth.openai.com";
/// The audience of plan tokens, and where requests go.
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope that lets requests use the plan; signing in without it is
/// identity only.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The client id of a first sign-in, which registers dizzi for the account.
pub const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
/// The name the human sees when they approve dizzi. The same everywhere.
pub const AGENT_NAME: &str = "dizzi";
pub const CALLBACK_PATH: &str = "/auth/callback";
/// Where the human reviews and limits what dizzi uses of their plan.
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
pub const KEY_FILE: &str = "chatgpt-key";
const HOST_FILE: &str = "chatgpt-host";
/// The callback's usual port; any free one if it is taken.
const PORT: u16 = 1455;
/// Refresh this long before the access token expires.
const EARLY_SECS: u64 = 300;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Where the sign-in goes. Tests point these at a local server.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub authorize: String,
    pub token: String,
    pub revoke: String,
    pub jwks: String,
}

impl Endpoints {
    /// OpenAI's, as its OpenID configuration lists them.
    pub fn openai() -> Self {
        Self {
            authorize: format!("{ISSUER}/api/accounts/authorize"),
            token: format!("{ISSUER}/api/accounts/oauth/token"),
            revoke: format!("{ISSUER}/api/accounts/oauth/revoke"),
            jwks: format!("{ISSUER}/.well-known/jwks.json"),
        }
    }
}

/// One signed-in account. Signing out clears the tokens and keeps the
/// client id and host id, so signing in again reuses the registration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    pub email: Option<String>,
    pub issuer: String,
    /// The ID token's verified `sub`: which account this is.
    pub subject: String,
    /// Issued at the first sign-in (`oaiapp_...`), never `DYNAMIC_CLIENT`.
    pub client_id: String,
    pub ext_agent_host_id: String,
    pub id_token: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    /// Unix seconds.
    pub expires_at: Option<u64>,
    pub scopes: Vec<String>,
    pub saved_at: u64,
}

impl Credentials {
    pub fn plan_granted(&self) -> bool {
        self.scopes.iter().any(|s| s == PLAN_SCOPE)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The browser's sign-in URL. A first sign-in (`client_id` none) registers
/// dizzi by name; later ones reuse the issued id and send no name.
pub fn authorize_url(
    e: &Endpoints,
    client_id: Option<&str>,
    host_id: &str,
    redirect: &str,
    state: &str,
    nonce: &str,
    challenge: &str,
) -> Result<String> {
    let mut u = url::Url::parse(&e.authorize)?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("client_id", client_id.unwrap_or(DYNAMIC_CLIENT));
        if client_id.is_none() {
            q.append_pair("agent_name_hint", AGENT_NAME);
        }
        q.append_pair("ext_agent_host_id", host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", redirect)
            .append_pair("scope", SCOPES)
            .append_pair("resource", RESOURCE)
            .append_pair("state", state)
            .append_pair("nonce", nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", challenge);
    }
    Ok(u.into())
}

/// The browser's return: its code, and on a first sign-in the client id
/// OpenAI issued. The state is checked before anything else is trusted.
pub fn callback(
    query: &[(String, String)],
    state: &str,
    registering: bool,
) -> Result<(String, Option<String>)> {
    let get = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if get("state") != Some(state) {
        bail!("the sign-in came back with a different state; not using it");
    }
    match get("error") {
        Some("access_denied") => bail!("the sign-in was declined in the browser"),
        Some(e) => bail!(
            "ChatGPT refused the sign-in: {e}{}",
            get("error_description").map_or(String::new(), |d| format!(" ({d})"))
        ),
        None => {}
    }
    let code = get("code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| anyhow!("the sign-in came back without a code"))?;
    let issued = match get("client_id") {
        Some(id) if !id.is_empty() && id != DYNAMIC_CLIENT => Some(id.to_string()),
        _ if registering => {
            bail!("the registration came back without an issued client id, so it is not complete")
        }
        _ => None,
    };
    Ok((code.to_string(), issued))
}

/// A token response's granted scopes.
pub fn scopes(t: &Value) -> Vec<String> {
    t["scope"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Whether a token that expires at `expires_at` should be refreshed at
/// `now`. One with no expiry is refreshed: it cannot be trusted to last.
pub fn due(expires_at: Option<u64>, now: u64) -> bool {
    expires_at.map_or(true, |at| at <= now + EARLY_SECS)
}

/// A refresh error that means the grant is gone and only a new sign-in
/// helps, as against a network or server failure worth trying later.
pub fn grant_gone(message: &str) -> bool {
    [
        "invalid_grant",
        "invalid_refresh_token",
        "token_expired",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "refresh_token_reused",
    ]
    .iter()
    .any(|c| message.contains(c))
}

/// The ID token's claims, once its RS256 signature checks out against
/// `jwks`. Nothing in it is trusted before then.
pub fn verify_id_token(token: &str, jwks: &Value) -> Result<Value> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let parts: Vec<&str> = token.split('.').collect();
    let [head, body, sig] = parts[..] else {
        bail!("the ID token is not a JWT");
    };
    let header: Value =
        serde_json::from_slice(&b64.decode(head).context("the ID token's header")?)?;
    if header["alg"] != "RS256" {
        bail!("the ID token is signed with {}, not RS256", header["alg"]);
    }
    let kid = header["kid"].as_str().unwrap_or_default();
    let key = jwks["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k["kid"] == kid && k["kty"] == "RSA")
        .ok_or_else(|| anyhow!("no published key {kid:?} signs the ID token"))?;
    let n = b64.decode(key["n"].as_str().unwrap_or_default())?;
    let e = b64.decode(key["e"].as_str().unwrap_or_default())?;
    ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            format!("{head}.{body}").as_bytes(),
            &b64.decode(sig).context("the ID token's signature")?,
        )
        .map_err(|_| anyhow!("the ID token's signature does not check out"))?;
    Ok(serde_json::from_slice(
        &b64.decode(body).context("the ID token's claims")?,
    )?)
}

/// The claims of a verified ID token: from OpenAI, for this client,
/// unexpired, and for this sign-in (`nonce`).
pub fn check_claims(c: &Value, client_id: &str, nonce: &str, now: u64) -> Result<()> {
    if c["iss"] != ISSUER {
        bail!("the ID token is from {}, not {ISSUER}", c["iss"]);
    }
    let for_us = match &c["aud"] {
        Value::String(a) => a == client_id,
        Value::Array(a) => a.iter().any(|x| x == client_id),
        _ => false,
    };
    if !for_us {
        bail!("the ID token is not for this client");
    }
    if c["exp"].as_u64().map_or(true, |exp| exp <= now) {
        bail!("the ID token has expired");
    }
    if c["nonce"] != nonce {
        bail!("the ID token is not from this sign-in (nonce)");
    }
    if c["sub"].as_str().map_or(true, str::is_empty) {
        bail!("the ID token names no account");
    }
    Ok(())
}

/// What a sign-in that came back as `subject` means for the saved record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Returning {
    /// The registered account: reuse its registration.
    Same,
    /// Another account while the saved one is still signed in.
    SignOutFirst,
    /// Another account after signing out: the old registration belongs to
    /// the old account, so this one is registered anew.
    Another,
}

pub fn returning(saved: &Credentials, subject: &str) -> Returning {
    if saved.subject == subject {
        Returning::Same
    } else if saved.refresh_token.is_some() {
        Returning::SignOutFirst
    } else {
        Returning::Another
    }
}

pub fn key_path(home: &Path) -> PathBuf {
    home.join(KEY_FILE)
}

pub fn load(home: &Path) -> Result<Option<Credentials>> {
    let p = key_path(home);
    match std::fs::read_to_string(&p) {
        Ok(t) => Ok(Some(
            serde_json::from_str(&t).with_context(|| format!("parse {}", p.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn save(home: &Path, c: &Credentials) -> Result<()> {
    crate::providers::write_private(&key_path(home), &serde_json::to_string_pretty(c)?)
}

/// Signed in, with plan use granted: what a session needs.
pub fn ready(home: &Path) -> Result<bool> {
    Ok(load(home)?.is_some_and(|c| c.refresh_token.is_some() && c.plan_granted()))
}

/// This machine's host id, made once and kept.
fn host_id(home: &Path) -> Result<String> {
    let p = home.join(HOST_FILE);
    match std::fs::read_to_string(&p) {
        Ok(t) if !t.trim().is_empty() => return Ok(t.trim().to_string()),
        Ok(_) => bail!("{} is empty", p.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
    }
    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    crate::providers::write_private(&p, &format!("{id}\n"))?;
    Ok(id)
}

/// Holds the refresh lock until dropped, which closes the file and so
/// releases it.
struct Lock {
    _file: std::fs::File,
}

fn lock(home: &Path) -> Result<Lock> {
    std::fs::create_dir_all(home).with_context(|| format!("create {}", home.display()))?;
    let p = home.join(format!("{KEY_FILE}.lock"));
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&p)
        .with_context(|| format!("open {}", p.display()))?;
    rustix::fs::flock(&f, rustix::fs::FlockOperation::LockExclusive)
        .with_context(|| format!("lock {}", p.display()))?;
    Ok(Lock { _file: f })
}

/// The access token for a request, refreshed first when it is about to
/// expire. Never falls back to anything else: an error says what to do.
pub fn access_token(home: &Path) -> Result<String> {
    access_token_with(home, &Endpoints::openai(), now())
}

pub fn access_token_with(home: &Path, e: &Endpoints, at: u64) -> Result<String> {
    let not_signed_in =
        || anyhow!("not signed in to ChatGPT: run `dizzi providers` and choose ChatGPT plan");
    let c = load(home)?.ok_or_else(not_signed_in)?;
    if !c.plan_granted() {
        bail!("ChatGPT plan use was not granted to dizzi: run `dizzi providers` and choose ChatGPT plan to allow it");
    }
    if let (Some(t), false) = (&c.access_token, due(c.expires_at, at)) {
        return Ok(t.clone());
    }
    let _held = lock(home)?;
    // Another session may have refreshed while this one waited.
    let c = load(home)?.ok_or_else(not_signed_in)?;
    if let (Some(t), false) = (&c.access_token, due(c.expires_at, at)) {
        return Ok(t.clone());
    }
    refresh(home, e, c, at)
}

fn refresh(home: &Path, e: &Endpoints, mut c: Credentials, at: u64) -> Result<String> {
    let rt = c.refresh_token.clone().ok_or_else(|| {
        anyhow!("signed out of ChatGPT: run `dizzi providers` and choose ChatGPT plan")
    })?;
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
    let t = match token_request(
        &agent,
        &e.token,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &c.client_id),
            ("refresh_token", &rt),
            ("resource", RESOURCE),
        ],
    ) {
        Ok(t) => t,
        Err(err) if grant_gone(&format!("{err:#}")) => {
            c.access_token = None;
            c.refresh_token = None;
            c.expires_at = None;
            save(home, &c)?;
            bail!("the ChatGPT sign-in ended ({err:#}): run `dizzi providers` and choose ChatGPT plan to sign in again");
        }
        Err(err) => return Err(err.context("refresh the ChatGPT sign-in")),
    };
    absorb(&mut c, &t, at)?;
    save(home, &c)?;
    c.access_token
        .ok_or_else(|| anyhow!("the refresh answered without an access token"))
}

/// A token response into `c`: the access token, its expiry and the scopes
/// together, and the rotated refresh token.
fn absorb(c: &mut Credentials, t: &Value, at: u64) -> Result<()> {
    let access = t["access_token"]
        .as_str()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| anyhow!("the token response has no access_token"))?;
    c.access_token = Some(access.to_string());
    if let Some(r) = t["refresh_token"].as_str() {
        c.refresh_token = Some(r.to_string());
    }
    if let Some(i) = t["id_token"].as_str() {
        c.id_token = Some(i.to_string());
    }
    c.expires_at = t["expires_in"].as_u64().map(|e| at + e);
    let granted = scopes(t);
    if !granted.is_empty() {
        c.scopes = granted;
    }
    c.saved_at = at;
    Ok(())
}

/// Signs in through the browser and saves the credentials. `show` is given
/// the URL to open, which is also tried in the browser. Plan use not
/// granted keeps the sign-in and is an error.
pub fn sign_in(home: &Path, show: &mut dyn FnMut(&str)) -> Result<Credentials> {
    sign_in_with(home, &Endpoints::openai(), show)
}

pub fn sign_in_with(home: &Path, e: &Endpoints, show: &mut dyn FnMut(&str)) -> Result<Credentials> {
    sign_in_from(home, e, show, load(home)?, true)
}

/// One sign-in from `saved`. `again` allows one more, as a new
/// registration, when another account comes back after a sign-out.
fn sign_in_from(
    home: &Path,
    e: &Endpoints,
    show: &mut dyn FnMut(&str),
    saved: Option<Credentials>,
    again: bool,
) -> Result<Credentials> {
    let host = host_id(home)?;
    let listener = TcpListener::bind(("127.0.0.1", PORT))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .context("listen for the sign-in on 127.0.0.1")?;
    let redirect = format!(
        "http://127.0.0.1:{}{CALLBACK_PATH}",
        listener.local_addr()?.port()
    );
    let (state, nonce, verifier) = (random()?, random()?, random()?);
    let known = saved.as_ref().map(|c| c.client_id.as_str());
    let url = authorize_url(
        e,
        known,
        &host,
        &redirect,
        &state,
        &nonce,
        &pkce_challenge(&verifier),
    )?;
    open_browser(&url);
    show(&url);
    let query = wait_for_callback(&listener, CALLBACK_PATH)?;
    let (code, issued) = callback(&query, &state, known.is_none())?;
    let client_id = issued
        .or_else(|| known.map(str::to_string))
        .context("a client id")?;
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
    let t = token_request(
        &agent,
        &e.token,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &client_id),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
            ("resource", RESOURCE),
        ],
    )
    .context("exchange the sign-in code")?;
    let id_token = t["id_token"]
        .as_str()
        .ok_or_else(|| anyhow!("the token response has no id_token"))?;
    let jwks: Value = agent
        .get(&e.jwks)
        .call()
        .with_context(|| format!("fetch {}", e.jwks))?
        .into_json()?;
    let claims = verify_id_token(id_token, &jwks)?;
    let at = now();
    check_claims(&claims, &client_id, &nonce, at)?;
    let subject = claims["sub"].as_str().unwrap_or_default().to_string();
    if let Some(s) = &saved {
        match returning(s, &subject) {
            Returning::Same => {}
            Returning::SignOutFirst => bail!(
                "dizzi is signed in as another ChatGPT account ({}); remove ChatGPT plan in `dizzi providers` to sign out of it first",
                s.email.as_deref().unwrap_or("its email is not known")
            ),
            Returning::Another if again => {
                // Forget the old account's registration first, so even a
                // failure below leaves the next try registering anew.
                remove_record(home)?;
                if let Some(rt) = t["refresh_token"].as_str() {
                    revoke(&agent, e, rt, &client_id).map_err(|err| {
                        anyhow!("that was another ChatGPT account, and its sign-in on dizzi's old registration could not be cancelled ({err:#}); disconnect dizzi in ChatGPT Settings > Security and login > Sign in with ChatGPT, then sign in again")
                    })?;
                }
                return sign_in_from(home, e, show, None, false);
            }
            Returning::Another => {
                bail!("the sign-in came back as yet another ChatGPT account; not using it")
            }
        }
    }
    let mut c = Credentials {
        email: claims["email"].as_str().map(str::to_string),
        issuer: ISSUER.into(),
        subject,
        client_id,
        ext_agent_host_id: host,
        saved_at: at,
        ..Credentials::default()
    };
    absorb(&mut c, &t, at)?;
    save(home, &c)?;
    if !c.plan_granted() {
        bail!("signed in, but ChatGPT plan use was not granted, so dizzi cannot send requests on it; sign in again and allow \"Use your ChatGPT plan\"");
    }
    Ok(c)
}

/// Signs out: revokes the refresh token, then clears the tokens and keeps
/// the registration. Returns a note when the revocation was not confirmed.
pub fn sign_out(home: &Path) -> Result<Option<String>> {
    sign_out_with(home, &Endpoints::openai())
}

pub fn sign_out_with(home: &Path, e: &Endpoints) -> Result<Option<String>> {
    let Some(mut c) = load(home)? else {
        return Ok(None);
    };
    let note = match &c.refresh_token {
        None => None,
        Some(rt) => {
            let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
            match revoke(&agent, e, rt, &c.client_id) {
                Ok(()) => None,
                Err(err) => Some(format!(
                    "signed out here, but OpenAI did not confirm it ({err:#}); to be sure, disconnect dizzi in ChatGPT Settings > Security and login > Sign in with ChatGPT"
                )),
            }
        }
    };
    c.access_token = None;
    c.refresh_token = None;
    c.id_token = None;
    c.expires_at = None;
    save(home, &c)?;
    Ok(note)
}

/// Revokes a refresh token issued to `client_id`.
fn revoke(agent: &ureq::Agent, e: &Endpoints, refresh_token: &str, client_id: &str) -> Result<()> {
    agent
        .post(&e.revoke)
        .send_form(&[
            ("token", refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ])
        .with_context(|| format!("revoke at {}", e.revoke))?;
    Ok(())
}

/// Deletes the saved record (the registration with it). Already gone is
/// not an error.
fn remove_record(home: &Path) -> Result<()> {
    let p = key_path(home);
    match std::fs::remove_file(&p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("delete {}", p.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn after_signing_out_another_account_is_registered_anew() {
        let a = Credentials {
            subject: "user-a".into(),
            client_id: "oaiapp_a".into(),
            refresh_token: Some(format!("r-{}", 1)),
            ..Credentials::default()
        };
        assert_eq!(returning(&a, "user-a"), Returning::Same);
        assert_eq!(returning(&a, "user-b"), Returning::SignOutFirst);
        let signed_out = Credentials {
            refresh_token: None,
            ..a.clone()
        };
        assert_eq!(returning(&signed_out, "user-b"), Returning::Another);
        assert_eq!(
            returning(&signed_out, "user-a"),
            Returning::Same,
            "the same account keeps its registration"
        );
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &signed_out).unwrap();
        remove_record(dir.path()).unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        remove_record(dir.path()).unwrap();
    }

    fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn query_of(url: &str) -> std::collections::BTreeMap<String, String> {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[test]
    fn a_first_sign_in_registers_dizzi_and_a_later_one_reuses_the_client() {
        let e = Endpoints::openai();
        let redirect = "http://127.0.0.1:1455/auth/callback";
        let first = authorize_url(&e, None, "urn:uuid:h", redirect, "s", "n", "c").unwrap();
        assert!(first.starts_with("https://auth.openai.com/api/accounts/authorize?"));
        let f = query_of(&first);
        assert_eq!(f["client_id"], DYNAMIC_CLIENT);
        assert_eq!(f["agent_name_hint"], "dizzi");
        assert_eq!(f["ext_agent_host_id"], "urn:uuid:h");
        assert_eq!(f["scope"], SCOPES);
        assert_eq!(f["resource"], "https://api.openai.com/v1");
        assert_eq!(f["redirect_uri"], redirect);
        assert_eq!(
            (
                f["state"].as_str(),
                f["nonce"].as_str(),
                f["code_challenge"].as_str()
            ),
            ("s", "n", "c")
        );
        assert_eq!(f["code_challenge_method"], "S256");
        let later = query_of(
            &authorize_url(&e, Some("oaiapp_1"), "urn:uuid:h", redirect, "s", "n", "c").unwrap(),
        );
        assert_eq!(later["client_id"], "oaiapp_1");
        assert!(
            !later.contains_key("agent_name_hint"),
            "the name goes only with a registration"
        );
    }

    #[test]
    fn the_callback_checks_state_first_and_needs_an_issued_client_to_register() {
        let ok = q(&[("code", "c1"), ("state", "s"), ("client_id", "oaiapp_1")]);
        assert_eq!(
            callback(&ok, "s", true).unwrap(),
            ("c1".into(), Some("oaiapp_1".into()))
        );
        assert!(callback(&ok, "other", true)
            .unwrap_err()
            .to_string()
            .contains("state"));
        let declined = q(&[("error", "access_denied"), ("state", "s")]);
        assert!(callback(&declined, "s", true)
            .unwrap_err()
            .to_string()
            .contains("declined"));
        let unissued = q(&[
            ("code", "c1"),
            ("state", "s"),
            ("client_id", DYNAMIC_CLIENT),
        ]);
        assert!(callback(&unissued, "s", true)
            .unwrap_err()
            .to_string()
            .contains("issued client id"));
        // A returning sign-in already has its client id.
        assert_eq!(
            callback(&q(&[("code", "c1"), ("state", "s")]), "s", false).unwrap(),
            ("c1".into(), None)
        );
        assert!(callback(&q(&[("state", "s")]), "s", false).is_err());
    }

    /// A token signed offline with a throwaway key; only its public half
    /// is here. The header and claims are built at run time.
    const N: &str = "8kc2bABykklnrwVSIIHSyPFb0kOAw8J4RVo9JPY5NDOYFvjbiBjoW0l8m18WBKcCUaj2Wo7AZJAh4AoNO0BK9gAKe3O5IDMYYgjFYlk9kUeKLJ7Vo_AMUe_QNGVJLVxeX4c2XXcIWU_Io5x30I92K1SdVAKm6RSjHphlfMr071xr_fsdL0aRWOvia2ysmbHhhn-kYvHPloyN0N0E8bpGExAh7wH6iQMmuaCJzx-oeaLSm_7lsaJK3YSM5xUzet4LNSoBXq_7c1exWljoyFAVuNfko3vQRktnfvPUTCP8AE6azWtXijrNSWk7P9AfRfzirqnFfImIgSXho_1vVvoHtw";
    const SIG: &str = "fZJV3_JepduWYfglyYB5Mr5vXe9J9axVNplKPQWIrJheuYfQNxxu5_9q6f2Vn3mk2O54c5QnzEgOYskyI8XFfD0e9h9o1hl6nwwCHZiNKbhK8SyRwVyemC00LLgXIw_k_kUbYCqj4bnNp_BEHg5my7W0tsohHV2UmE_mlzXIfhFdcwpayP3cO4Pl6bWegBZsyA9R6jYbHYuFMQGJQRqlKF_CyXL0g7OyJHkqOTe7nXd2icvD_0W80PvAnC2MLLGoLDlfcnp_kvAy3XO5HBen3W_-leAZn338qwgtr-9iSjF4PwuCOYSgK-IdWjCttx21hrPd73IJCmw0CE_ZZZqb1Q";

    fn signed(claims: &str) -> String {
        let b = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!(
            "{}.{}.{SIG}",
            b(r#"{"alg":"RS256","kid":"k1","typ":"JWT"}"#),
            b(claims)
        )
    }

    const CLAIMS: &str = r#"{"iss":"https://auth.openai.com","aud":["oaiapp_test"],"sub":"user-1","email":"user@example.com","nonce":"n-1","exp":4102444800}"#;

    #[test]
    fn the_id_token_is_trusted_only_once_signed_by_a_published_key() {
        let jwks =
            json!({"keys": [{"kty": "RSA", "kid": "k1", "alg": "RS256", "n": N, "e": "AQAB"}]});
        let c = verify_id_token(&signed(CLAIMS), &jwks).unwrap();
        assert_eq!(c["sub"], "user-1");
        // A claim changed after signing.
        let forged = CLAIMS.replace("user-1", "user-2");
        assert!(verify_id_token(&signed(&forged), &jwks)
            .unwrap_err()
            .to_string()
            .contains("does not check out"));
        let other = json!({"keys": [{"kty": "RSA", "kid": "k2", "n": N, "e": "AQAB"}]});
        assert!(verify_id_token(&signed(CLAIMS), &other).is_err());
        assert!(verify_id_token("not.a-jwt", &jwks).is_err());
    }

    #[test]
    fn claims_must_be_openais_for_this_client_unexpired_and_this_sign_ins() {
        let c: Value = serde_json::from_str(CLAIMS).unwrap();
        let t = 1_800_000_000;
        check_claims(&c, "oaiapp_test", "n-1", t).unwrap();
        assert!(check_claims(&c, "oaiapp_other", "n-1", t).is_err());
        assert!(check_claims(&c, "oaiapp_test", "n-2", t).is_err());
        assert!(check_claims(&c, "oaiapp_test", "n-1", 4_102_444_800).is_err());
        let mut wrong = c.clone();
        wrong["iss"] = json!("https://elsewhere.example");
        assert!(check_claims(&wrong, "oaiapp_test", "n-1", t).is_err());
        let mut single = c.clone();
        single["aud"] = json!("oaiapp_test");
        check_claims(&single, "oaiapp_test", "n-1", t).unwrap();
    }

    #[test]
    fn refresh_timing_and_terminal_errors() {
        assert!(!due(Some(10_000), 1_000));
        assert!(due(Some(1_200), 1_000), "within five minutes of expiry");
        assert!(due(None, 1_000));
        assert!(grant_gone(
            "the token endpoint answered 400: invalid_grant "
        ));
        assert!(grant_gone(
            "the token endpoint answered 400: refresh_token_reused "
        ));
        assert!(!grant_gone("could not reach the token endpoint: timed out"));
        assert_eq!(
            scopes(&json!({"scope": "openid chatgpt.tokens.use.direct"})).len(),
            2
        );
    }

    /// A token endpoint that answers every request with `status` and
    /// `body`, and records each request's body.
    fn serve(status: u16, body: String) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf).unwrap();
                tx.send(String::from_utf8(buf).unwrap()).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, rx)
    }

    fn at(token: &str) -> Endpoints {
        Endpoints {
            token: token.into(),
            revoke: token.into(),
            ..Endpoints::openai()
        }
    }

    fn signed_in(home: &Path, expires_at: u64) {
        save(
            home,
            &Credentials {
                issuer: ISSUER.into(),
                subject: "user-1".into(),
                client_id: "oaiapp_1".into(),
                ext_agent_host_id: "urn:uuid:h".into(),
                access_token: Some(format!("a-{}", 1)),
                refresh_token: Some(format!("r-{}", 1)),
                expires_at: Some(expires_at),
                scopes: vec![PLAN_SCOPE.into()],
                ..Credentials::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn a_fresh_token_is_used_and_a_stale_one_refreshed_with_its_rotation_saved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let e = at("http://127.0.0.1:1/token");
        assert!(access_token_with(home, &e, 1_000)
            .unwrap_err()
            .to_string()
            .contains("dizzi providers"));
        signed_in(home, 10_000);
        assert_eq!(
            std::fs::metadata(key_path(home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(ready(home).unwrap());
        // Fresh: no request (port 1 has nothing listening).
        assert_eq!(access_token_with(home, &e, 1_000).unwrap(), "a-1");
        let reply = json!({"access_token": format!("a-{}", 2), "refresh_token": format!("r-{}", 2),
            "expires_in": 3600, "scope": format!("openid {PLAN_SCOPE}")});
        let (url, seen) = serve(200, reply.to_string());
        assert_eq!(access_token_with(home, &at(&url), 9_900).unwrap(), "a-2");
        let form = seen.recv().unwrap();
        for part in [
            "grant_type=refresh_token",
            "client_id=oaiapp_1",
            "refresh_token=r-1",
            "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
        ] {
            assert!(form.contains(part), "{form}");
        }
        let c = load(home).unwrap().unwrap();
        assert_eq!(
            c.refresh_token.as_deref(),
            Some("r-2"),
            "the rotated token is kept"
        );
        assert_eq!(c.expires_at, Some(9_900 + 3600));
    }

    #[test]
    fn a_dead_grant_clears_the_tokens_and_says_to_sign_in_again() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        signed_in(home, 10);
        let (url, _seen) = serve(400, json!({"error": "refresh_token_reused"}).to_string());
        let e = access_token_with(home, &at(&url), 1_000)
            .unwrap_err()
            .to_string();
        assert!(e.contains("sign in again"), "{e}");
        let c = load(home).unwrap().unwrap();
        assert_eq!((c.access_token, c.refresh_token), (None, None));
        assert_eq!(c.client_id, "oaiapp_1", "the registration stays");
        assert!(!ready(home).unwrap());
        // A server error is not a dead grant: the tokens stay.
        signed_in(home, 10);
        let (url, _seen) = serve(503, "{}".into());
        assert!(access_token_with(home, &at(&url), 1_000).is_err());
        assert!(load(home).unwrap().unwrap().refresh_token.is_some());
    }

    #[test]
    fn plan_use_not_granted_is_refused_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        signed_in(home, 10_000);
        let mut c = load(home).unwrap().unwrap();
        c.scopes = vec!["openid".into()];
        save(home, &c).unwrap();
        let e = access_token_with(home, &Endpoints::openai(), 1_000)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not granted"), "{e}");
    }

    #[test]
    fn signing_out_revokes_and_keeps_the_registration() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(sign_out_with(home, &Endpoints::openai()).unwrap(), None);
        signed_in(home, 10_000);
        let (url, seen) = serve(200, String::new());
        assert_eq!(sign_out_with(home, &at(&url)).unwrap(), None);
        let form = seen.recv().unwrap();
        assert!(
            form.contains("token=r-1") && form.contains("token_type_hint=refresh_token"),
            "{form}"
        );
        let c = load(home).unwrap().unwrap();
        assert_eq!((c.access_token, c.refresh_token), (None, None));
        assert_eq!(
            (c.client_id.as_str(), c.ext_agent_host_id.as_str()),
            ("oaiapp_1", "urn:uuid:h")
        );
        // Unconfirmed: still signed out here, and the human is told.
        signed_in(home, 10_000);
        let note = sign_out_with(home, &at("http://127.0.0.1:1/revoke"))
            .unwrap()
            .unwrap();
        assert!(note.contains("Sign in with ChatGPT"), "{note}");
        assert!(load(home).unwrap().unwrap().refresh_token.is_none());
    }

    #[test]
    fn the_host_id_is_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let a = host_id(dir.path()).unwrap();
        assert!(a.starts_with("urn:uuid:"));
        assert_eq!(host_id(dir.path()).unwrap(), a);
    }
}
