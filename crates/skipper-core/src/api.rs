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
}

impl SheetsApi for HttpSheetsApi {
    fn get_spreadsheet(&self, id: &str) -> Result<Value> {
        let url = format!("{SHEETS_BASE}/{}", encode(id));
        Ok(self
            .agent
            .get(&url)
            .set("Authorization", &self.bearer()?)
            .call()?
            .into_json()?)
    }

    fn get_values(&self, id: &str, range: &str) -> Result<Value> {
        let url = format!("{SHEETS_BASE}/{}/values/{}", encode(id), encode(range));
        Ok(self
            .agent
            .get(&url)
            .set("Authorization", &self.bearer()?)
            .call()?
            .into_json()?)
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

    #[test]
    fn encodes_path_segments() {
        assert_eq!(super::encode("My Sheet/1'"), "My%20Sheet%2F1%27");
        assert_eq!(super::encode("skipper-rust"), "skipper-rust");
    }
}
