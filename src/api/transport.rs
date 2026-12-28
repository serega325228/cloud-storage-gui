use std::{
    io::{BufReader, Read},
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{
    Method, StatusCode, Url,
    blocking::{Client as HttpClient, RequestBuilder, Response},
    redirect, retry,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use unicode_segmentation::UnicodeSegmentation;

use super::{Account, Device};
use crate::vault::Vault;

mod saved;
use saved::{Persistence, Saved};

pub struct Client {
    base: Url,
    http: HttpClient,
    pub(super) capabilities: Capabilities,
    session: Option<Session>,
    user_id: String,
    persistence: Persistence,
    storage_warning: Option<&'static str>,
}

#[derive(Default, Deserialize)]
pub(super) struct Capabilities {
    pub(super) search_v2: Option<bool>,
    pub(super) chat_v2: Option<bool>,
    pub(super) ai_enabled: Option<bool>,
    // List and detail payloads remain authoritative even when metadata is advertised.
    #[serde(rename = "node_metadata")]
    _node_metadata: Option<bool>,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    access_token: String,
    refresh_token: String,
    expires_in: u64,
    #[serde(skip, default = "Instant::now")]
    issued: Instant,
}

#[derive(Deserialize)]
struct Grant {
    #[serde(flatten)]
    account: Account,
    #[serde(flatten)]
    session: Session,
}

fn auth_action(password: &str, register: bool) -> Result<&'static str> {
    if !register {
        return Ok("login");
    }
    ensure!(
        (12..=20).contains(&password.graphemes(true).take(21).count()),
        "Password must be 12–20 characters."
    );
    Ok("register")
}

fn server_url(address: &str) -> Result<Url> {
    let address = address.trim();
    let invalid = "Enter a server address starting with https:// or http://";
    let (scheme, rest) = address.split_once("://").context(invalid)?;
    ensure!(
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !rest.is_empty()
            && !rest.starts_with('/')
            && !address.contains('\\')
            && !address.chars().any(|c| c.is_whitespace() || c.is_control()),
        invalid
    );
    let url = Url::parse(address).context(invalid)?;
    ensure!(url.port() != Some(0), "Enter a port between 1 and 65535");
    ensure!(
        url.port() != Some(3001),
        "Use the private API address, not the public downloads port."
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Remove credentials, query parameters and fragments from the server address"
    );
    ensure!(
        !url.path().trim_end_matches('/').ends_with("/v2"),
        "Enter the private API base address without the final /v2. Keep any server path prefix."
    );
    let host = url.host_str().context(invalid)?;
    if url.scheme() == "http" && host != "localhost" {
        // Never allow cleartext based on a domain suffix or a transient DNS lookup.
        let literal = host.trim_matches(['[', ']']).parse::<IpAddr>();
        let local = match literal.map(|ip| ip.to_canonical()) {
            Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
            Ok(IpAddr::V6(ip)) => {
                ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
            }
            Err(_) => false,
        };
        ensure!(
            local,
            "Use HTTPS unless connecting to localhost or a private IP address"
        );
    }
    Ok(url)
}

#[derive(Debug)]
struct ConnectionFailed;

impl std::fmt::Display for ConnectionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not connect. Check the server address and network connection")
    }
}

impl std::error::Error for ConnectionFailed {}

fn transmit(request: RequestBuilder) -> Result<Response> {
    request.send().map_err(|error| {
        if error.is_timeout() {
            anyhow!("The server took too long to respond")
        } else if error.is_connect() {
            ConnectionFailed.into()
        } else {
            error.without_url().into()
        }
    })
}

#[derive(Debug)]
pub(super) struct HttpFailure {
    pub(super) status: StatusCode,
    pub(super) message: String,
    pub(super) code: Option<String>,
}

impl HttpFailure {
    pub(super) fn read(status: StatusCode, body: impl Read) -> Self {
        #[derive(Default, Deserialize)]
        struct Failure {
            error: Option<String>,
            code: Option<String>,
        }
        let body = BufReader::new(body.take(4096));
        let failure = serde_json::from_reader::<_, Failure>(body).unwrap_or_default();
        Self {
            status,
            message: failure
                .error
                .unwrap_or_else(|| format!("Server returned {status}")),
            code: failure.code,
        }
    }
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpFailure {}

fn checked(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    if status.is_redirection() {
        bail!("The server redirected the request. Enter the final server address instead");
    }
    Err(HttpFailure::read(status, response).into())
}

fn decode<T: DeserializeOwned>(response: Response) -> Result<T> {
    response
        .json()
        .map_err(|_| anyhow!("Invalid response from the storage server"))
}

impl Client {
    pub(crate) fn status(error: &anyhow::Error) -> Option<StatusCode> {
        error
            .downcast_ref::<HttpFailure>()
            .map(|failure| failure.status)
    }

    pub(crate) fn connection_failed(error: &anyhow::Error) -> bool {
        error.is::<ConnectionFailed>()
    }

    pub(crate) fn code(error: &anyhow::Error) -> Option<&str> {
        error.downcast_ref::<HttpFailure>()?.code.as_deref()
    }

    pub fn new(base: &str) -> Result<Self> {
        let base = server_url(base)?;
        let mut builder = HttpClient::builder()
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60));
        if base.scheme() == "http" {
            builder = builder.no_proxy().resolve_to_addrs(
                "localhost",
                &[
                    ([127, 0, 0, 1], 0).into(),
                    (std::net::Ipv6Addr::LOCALHOST, 0).into(),
                ],
            );
        }
        Ok(Self {
            base,
            http: builder.build()?,
            capabilities: Capabilities::default(),
            session: None,
            user_id: String::new(),
            persistence: Persistence::Temporary,
            storage_warning: None,
        })
    }

    pub(super) fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP URLs have path segments")
            .pop_if_empty()
            .extend(path);
        self.http.request(method, url)
    }

    // Probe once with the just-issued access token. A proxy blocking this optional
    // endpoint (even with a 401) must not spend a refresh token or end the session.
    pub(crate) fn load_capabilities(&mut self) {
        self.capabilities = self
            .session
            .as_ref()
            .and_then(|session| {
                let request = self
                    .request(Method::GET, &["capabilities"])
                    .timeout(Duration::from_secs(5))
                    .bearer_auth(&session.access_token);
                let response = transmit(request).ok()?;
                if !response.status().is_success() {
                    return None;
                }
                serde_json::from_reader(BufReader::new(response.take(4096))).ok()
            })
            .unwrap_or_default();
    }

    pub fn health(&mut self) -> Result<()> {
        checked(transmit(self.request(Method::GET, &["health"]))?)?;
        Ok(())
    }

    pub fn signed_in(&self) -> bool {
        self.session.is_some()
    }

    fn grant(&self, action: &str, body: &impl Serialize) -> Result<Grant> {
        // Omitting X-Refresh-Mode selects the native token-in-body transport.
        let request = self.request(Method::POST, &["auth", action]).json(body);
        let response = checked(transmit(request)?).map_err(|mut error| {
            if let Some(failure) = error.downcast_mut::<HttpFailure>() {
                failure.message = match failure.status {
                    StatusCode::UNAUTHORIZED => "Sign-in failed. Check your username and password.".into(),
                    StatusCode::CONFLICT if action == "register" => "That username is already taken.".into(),
                    StatusCode::TOO_MANY_REQUESTS => "Too many sign-in attempts. Try again later.".into(),
                    _ => format!("POST /auth/{action} · HTTP {}. Check the private API address and account details.", failure.status.as_u16()),
                };
            }
            error
        })?;
        let grant: Grant = decode(response)?;
        ensure!(
            !grant.session.access_token.is_empty()
                && !grant.session.refresh_token.is_empty()
                && !grant.session.session_id.is_empty()
                && !grant.account.user_id.is_empty()
                && !grant.account.username.trim().is_empty()
                && grant.session.expires_in > 0,
            "Incomplete sign-in response"
        );
        Ok(grant)
    }

    pub fn authenticate(
        &mut self,
        username: &str,
        password: &str,
        register: bool,
    ) -> Result<Account> {
        #[derive(Serialize)]
        struct Credentials<'a> {
            username: &'a str,
            password: &'a str,
        }
        let action = auth_action(password, register)?;
        let grant = self.grant(action, &Credentials { username, password })?;
        self.user_id.clone_from(&grant.account.user_id);
        self.session = Some(grant.session);
        Ok(grant.account)
    }

    fn refresh(&mut self) -> Result<&Session> {
        let session = self.session.take().context("Sign in to continue")?;
        self.rotate(Saved {
            base: self.base.to_string(),
            user_id: self.user_id.clone(),
            session_id: session.session_id,
            refresh_token: session.refresh_token,
        })?;
        self.session.as_ref().context("Sign in to continue")
    }

    pub(super) fn send(&mut self, request: RequestBuilder) -> Result<Response> {
        let session = self.session.as_ref().context("Sign in to continue")?;
        if session.issued.elapsed().as_secs() < session.expires_in.saturating_sub(5) {
            // Every request body is buffered (including just one upload chunk),
            // so the clone shares its bytes and can be retried once on a 401.
            let first = request.try_clone().context("Cannot replay request")?;
            let response = transmit(first.bearer_auth(&session.access_token))?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return checked(response);
            }
        }
        let session = self.refresh()?;
        let response = transmit(request.bearer_auth(&session.access_token))?;
        if response.status() == StatusCode::UNAUTHORIZED {
            self.session = None;
            self.forget()?;
        }
        checked(response)
    }

    pub(super) fn json<T: DeserializeOwned>(&mut self, request: RequestBuilder) -> Result<T> {
        decode(self.send(request)?)
    }

    pub fn logout(&mut self) -> Result<()> {
        // Disarm persistence before send: logout itself can trigger renewal.
        let local = self.forget();
        let request = self.request(Method::POST, &["auth", "logout"]);
        let result = if local.is_err() {
            // The store might still contain this token. Revoke using only
            // the access token; never rotate or save during a failed logout.
            self.session
                .as_ref()
                .context("Sign in to continue")
                .and_then(|session| checked(transmit(request.bearer_auth(&session.access_token))?))
        } else {
            self.send(request)
        };
        self.session = None;
        local?;
        result.map(|_| ()).map_err(|_| anyhow!("Signed out locally. The server could not confirm revocation. Check your sessions after signing in again."))
    }

    pub fn sessions(&mut self) -> Result<Vec<Device>> {
        self.json(self.request(Method::GET, &["auth", "sessions"]))
    }

    pub fn revoke_session(&mut self, id: &str) -> Result<()> {
        self.send(self.request(Method::DELETE, &["auth", "sessions", id]))?;
        if self.session.as_ref().is_some_and(|s| s.session_id == id) {
            self.session = None;
            self.forget()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registration_limits_password_graphemes() {
        for cluster in ["a", "e\u{301}", "\u{1f469}\u{200d}\u{1f4bb}"] {
            assert!(auth_action(&cluster.repeat(11), true).is_err());
            for length in [12, 20] {
                assert_eq!(
                    auth_action(&cluster.repeat(length), true).unwrap(),
                    "register"
                );
            }
            let legacy = cluster.repeat(21);
            assert!(auth_action(&legacy, true).is_err());
            assert_eq!(auth_action(&legacy, false).unwrap(), "login");
        }
        assert_eq!(auth_action(" 1234567890 ", true).unwrap(), "register");
    }

    #[test]
    fn preserves_optional_error_code_separately_from_message() {
        let body = br#"{"code":"public_links_disabled","error":"Disabled"}"#;
        let error = anyhow::Error::new(HttpFailure::read(StatusCode::FORBIDDEN, &body[..]));
        assert_eq!(Client::status(&error), Some(StatusCode::FORBIDDEN));
        assert_eq!(Client::code(&error), Some("public_links_disabled"));
        assert_eq!(error.to_string(), "Disabled");

        let legacy = br#"{"error":"Not found"}"#;
        let error = anyhow::Error::new(HttpFailure::read(StatusCode::NOT_FOUND, &legacy[..]));
        assert_eq!(Client::code(&error), None);
        assert_eq!(error.to_string(), "Not found");
    }

    #[test]
    fn cleartext_requires_an_unambiguous_local_destination() {
        for url in [
            "http://localhost:3000",
            "http://127.0.0.1",
            "http://10.0.2.2:3000",
            "http://192.168.3.8",
            "http://[::1]",
            "http://[fd00::7]:3000",
            "https://example.org/storage/",
            "https://example.org/v2/storage/",
        ] {
            assert!(server_url(url).is_ok(), "{url}");
        }
        for url in [
            "localhost:3000",
            "file:///tmp/storage",
            "http://localhost.example.org",
            "http://127.0.0.1:3001",
            "http://192.168.1.1.example.org",
            "http://172.32.0.1",
            "http://[::ffff:8.8.8.8]",
            "https://user:password@example.org",
            "http://example.org@127.0.0.1",
            "https://example.org?token=example",
            "https://example.org#fragment",
            "https://example.org/v2",
            "https://example.org/storage/v2/",
            "https:///example.org",
            "https://example.org:0",
            "https:example.org/path://other",
        ] {
            assert!(server_url(url).is_err(), "{url}");
        }
    }
}
