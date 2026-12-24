use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::credentials::{Credentials, ServiceAccountCredentials};
use crate::error::{Error, Result};
use crate::mode::SkipperMode;

const SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets";
const SCOPE_READONLY: &str = "https://www.googleapis.com/auth/spreadsheets.readonly";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const SHEETS_BASE: &str = "https://sheets.googleapis.com/v4/spreadsheets";

const READ_ATTEMPTS: u32 = 4;

/// Wait before retry number `retry` (from 0): Retry-After, else 0.5s, 1s, 2s plus jitter.
fn retry_delay(retry: u32, retry_after: Option<&str>) -> Duration {
    // shortcut: only the delta-seconds form of Retry-After; the date form falls back to backoff.
    if let Some(secs) = retry_after.and_then(|v| v.parse::<u64>().ok()) {
        if secs > 0 {
            return Duration::from_secs(secs.min(60));
        }
    }
    let base = 500u64 << retry;
    // Clock nanoseconds are random enough for jitter and save a dependency.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    Duration::from_millis(base + nanos % base)
}

/// Repeats a read on quota and transient server errors. Never use it for writes:
/// repeating an append or a row deletion could corrupt the sheet.
// ureq::Error is large, but it is what the calls return.
#[allow(clippy::result_large_err)]
fn retry_read<T>(
    mut read: impl FnMut() -> std::result::Result<T, ureq::Error>,
    sleep: impl Fn(Duration),
) -> std::result::Result<T, ureq::Error> {
    let mut retry = 0;
    loop {
        match read() {
            Err(ureq::Error::Status(status @ (429 | 500 | 502 | 503 | 504), response))
                if retry < READ_ATTEMPTS - 1 =>
            {
                let delay = retry_delay(retry, response.header("retry-after"));
                retry += 1;
                crate::logger::log(format!(
                    "Sheets API returned {status}; retry {retry}/{} in {delay:?}",
                    READ_ATTEMPTS - 1
                ));
                sleep(delay);
            }
            result => return result,
        }
    }
}

/// The four Google Sheets v4 calls Skipper needs. Implemented over HTTP by
/// [`HttpSheetsApi`]; tests can provide an in-memory fake.
pub trait SheetsApi {
    /// `GET /spreadsheets/{id}` — metadata (sheet titles and ids).
    fn get_spreadsheet(&self, spreadsheet_id: &str) -> Result<Value>;
    /// `GET /spreadsheets/{id}/values/{range}`.
    fn get_values(&self, spreadsheet_id: &str, range: &str) -> Result<Value>;
    /// `POST /spreadsheets/{id}/values/{range}:append?valueInputOption=RAW`.
    fn append_values(
        &self,
        spreadsheet_id: &str,
        range: &str,
        rows: Vec<Vec<String>>,
    ) -> Result<()>;
    /// `POST /spreadsheets/{id}:batchUpdate`.
    fn batch_update(&self, spreadsheet_id: &str, requests: Vec<Value>) -> Result<()>;
}

/// Sheets API over HTTPS, authenticated with a service-account JWT
/// (OAuth 2.0 `jwt-bearer` grant). The access token is cached until shortly
/// before it expires.
pub struct HttpSheetsApi {
    account: ServiceAccountCredentials,
    scope: &'static str,
    /// `SKIPPER_ACCESS_TOKEN`: a pre-issued token that replaces the service-account key.
    static_token: Option<String>,
    agent: ureq::Agent,
    token: Mutex<Option<(String, Instant)>>,
}

impl HttpSheetsApi {
    /// Requests the write scope only when `SKIPPER_MODE=sync`; read-only runs
    /// only need a Viewer share.
    pub fn new(credentials: &Credentials) -> Result<Self> {
        Self::with_writable(credentials, SkipperMode::from_env() == SkipperMode::Sync)
    }

    /// Like [`HttpSheetsApi::new`], with an explicit choice of the write scope.
    pub fn with_writable(credentials: &Credentials, writable: bool) -> Result<Self> {
        // A pre-issued token (e.g. GitHub OIDC + Workload Identity Federation) replaces the
        // key; it carries its own scope, so the credentials are not even read.
        let static_token = std::env::var("SKIPPER_ACCESS_TOKEN")
            .ok()
            .filter(|t| !t.is_empty());
        let account = if static_token.is_some() {
            ServiceAccountCredentials::default()
        } else {
            credentials.service_account()?
        };
        if static_token.is_none()
            && (account.client_email.is_empty() || account.private_key.is_empty())
        {
            return Err(Error::new(
                "credentials missing client_email or private_key",
            ));
        }
        Ok(HttpSheetsApi {
            account,
            scope: if writable { SCOPE } else { SCOPE_READONLY },
            static_token,
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(30))
                .build(),
            token: Mutex::new(None),
        })
    }

    fn access_token(&self) -> Result<String> {
        if let Some(tok) = &self.static_token {
            return Ok(tok.clone());
        }
        let mut guard = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((tok, exp)) = guard.as_ref() {
            if Instant::now() < *exp {
                return Ok(tok.clone());
            }
        }
        let token_uri = if self.account.token_uri.is_empty() {
            DEFAULT_TOKEN_URI
        } else {
            &self.account.token_uri
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Error(e.to_string()))?
            .as_secs();
        let claims = json!({
            "iss": self.account.client_email,
            "scope": self.scope,
            "aud": token_uri,
            "iat": now,
            "exp": now + 3600,
        });
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        if !self.account.private_key_id.is_empty() {
            header.kid = Some(self.account.private_key_id.clone());
        }
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(self.account.private_key.as_bytes())?;
        let assertion = jsonwebtoken::encode(&header, &claims, &key)?;

        let resp: Value = self
            .agent
            .post(token_uri)
            .send_form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &assertion),
            ])?
            .into_json()?;
        let tok = resp["access_token"]
            .as_str()
            .ok_or_else(|| Error::new("token response without access_token"))?
            .to_string();
        let ttl = resp["expires_in"]
            .as_u64()
            .unwrap_or(3600)
            .saturating_sub(60);
        *guard = Some((tok.clone(), Instant::now() + Duration::from_secs(ttl)));
        Ok(tok)
    }

    fn bearer(&self) -> Result<String> {
        Ok(format!("Bearer {}", self.access_token()?))
    }

    #[allow(clippy::result_large_err)]
    fn get_json(&self, url: &str) -> Result<Value> {
        let bearer = self.bearer()?;
        Ok(retry_read(
            || self.agent.get(url).set("Authorization", &bearer).call(),
            std::thread::sleep,
        )?
        .into_json()?)
    }
}

impl SheetsApi for HttpSheetsApi {
    fn get_spreadsheet(&self, id: &str) -> Result<Value> {
        let url = format!("{SHEETS_BASE}/{}", encode(id));
        self.get_json(&url)
    }

    fn get_values(&self, id: &str, range: &str) -> Result<Value> {
        let url = format!("{SHEETS_BASE}/{}/values/{}", encode(id), encode(range));
        self.get_json(&url)
    }

    fn append_values(&self, id: &str, range: &str, rows: Vec<Vec<String>>) -> Result<()> {
        let url = format!(
            "{SHEETS_BASE}/{}/values/{}:append?valueInputOption=RAW",
            encode(id),
            encode(range)
        );
        self.agent
            .post(&url)
            .set("Authorization", &self.bearer()?)
            .send_json(json!({ "values": rows }))?;
        Ok(())
    }

    fn batch_update(&self, id: &str, requests: Vec<Value>) -> Result<()> {
        let url = format!("{SHEETS_BASE}/{}:batchUpdate", encode(id));
        self.agent
            .post(&url)
            .set("Authorization", &self.bearer()?)
            .send_json(json!({ "requests": requests }))?;
        Ok(())
    }
}

/// Percent-encode a URL path segment (RFC 3986 unreserved chars kept).
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::credentials::Credentials;
    use std::time::Duration;

    fn creds() -> Credentials {
        Credentials::ServiceAccount(Box::new(crate::credentials::ServiceAccountCredentials {
            client_email: "a@b".into(),
            private_key: "k".into(),
            ..Default::default()
        }))
    }

    /// jsonwebtoken panics at signing time, not at build time, without a crypto backend.
    #[test]
    fn rs256_signing_has_a_crypto_backend() {
        let pem = std::process::Command::new("openssl")
            .args(["genrsa", "2048"])
            .output()
            .expect("openssl")
            .stdout;
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(&pem).unwrap();
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        jsonwebtoken::encode(&header, &serde_json::json!({"sub": "x"}), &key).unwrap();
    }

    #[test]
    fn access_token_replaces_the_key() {
        // Env vars are process-global: this is the only test in the crate touching this one.
        let saved = std::env::var("SKIPPER_ACCESS_TOKEN").ok();
        std::env::set_var("SKIPPER_ACCESS_TOKEN", "tok");
        let api = super::HttpSheetsApi::with_writable(&Credentials::Base64(String::new()), false);
        match saved {
            Some(v) => std::env::set_var("SKIPPER_ACCESS_TOKEN", v),
            None => std::env::remove_var("SKIPPER_ACCESS_TOKEN"),
        }
        assert_eq!(api.unwrap().access_token().unwrap(), "tok");
    }

    #[test]
    fn scope_follows_writable() {
        assert_eq!(
            super::HttpSheetsApi::with_writable(&creds(), false)
                .unwrap()
                .scope,
            super::SCOPE_READONLY
        );
        assert_eq!(
            super::HttpSheetsApi::with_writable(&creds(), true)
                .unwrap()
                .scope,
            super::SCOPE
        );
    }

    fn status(code: u16) -> ureq::Error {
        let raw = format!("HTTP/1.1 {code} Error\r\nRetry-After: 3\r\n\r\n");
        ureq::Error::Status(code, raw.parse().unwrap())
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn retries_reads_on_transient_statuses() {
        for (code, failures, calls, ok) in
            [(429, 2, 3, true), (503, 9, 4, false), (403, 9, 1, false)]
        {
            let mut seen = 0;
            let delays = std::cell::RefCell::new(Vec::new());
            let result = super::retry_read(
                || {
                    seen += 1;
                    if seen <= failures {
                        Err(status(code))
                    } else {
                        Ok(())
                    }
                },
                |d| delays.borrow_mut().push(d),
            );
            assert_eq!((seen, result.is_ok()), (calls, ok), "{code}");
            assert_eq!(delays.into_inner(), vec![Duration::from_secs(3); calls - 1]);
        }
    }

    #[test]
    fn retry_delay_backs_off_without_retry_after() {
        assert_eq!(super::retry_delay(0, Some("3600")), Duration::from_secs(60));
        let ms = super::retry_delay(2, Some("soon")).as_millis();
        assert!((2000..4000).contains(&ms), "{ms}");
    }

    #[test]
    fn encodes_path_segments() {
        assert_eq!(super::encode("My Sheet/1'"), "My%20Sheet%2F1%27");
        assert_eq!(super::encode("skipper-rust"), "skipper-rust");
    }
}
