//! Sign-in credentials for Yandex Music: the OAuth token the Yandex Music app is issued, kept
//! in the provider's own accounts folder.
//!
//! The token comes from Yandex's own OAuth page for the Android app's client. Once the listener
//! has signed in there, the page sends them on to an address that carries the token after
//! `#access_token=`, and either that whole address or the token alone is pasted back.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use music::credentials;

/// Where the token is handed out: Yandex's OAuth page for the Android app's client, answering
/// with the token in the address it redirects to.
pub const TOKEN_PAGE: &str = "https://oauth.yandex.ru/authorize?response_type=token&client_id=23cabbbdc6cd418abb4b39c32c41195d";

/// The Yandex Music app's OAuth client, the one [`TOKEN_PAGE`] names too. It is public: every
/// client of the service signs in with this pair.
const CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";
const CLIENT_SECRET: &str = "53bc75238f0c4d08a118e51fe9203300";
/// What the confirmation page calls this device.
const DEVICE_NAME: &str = "Sonora";
/// How long before its end a token is renewed.
const RENEW_BEFORE: u64 = 7 * 24 * 60 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub token: String,
    /// What renews `token`, from the device sign-in. A pasted token has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
    /// When `token` runs out, in unix seconds, when Yandex said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Credentials {
    /// What a device sign-in or a renewal granted. A renewal that names no new refresh token
    /// keeps the one it was made with.
    pub fn granted(grant: ya_music::TokenGrant, refresh: Option<String>) -> Self {
        Self {
            token: grant.access.expose().to_owned(),
            refresh: grant
                .refresh
                .map(|refresh| refresh.expose().to_owned())
                .or(refresh),
            expires_at: grant.expires_in.map(|left| now() + left.as_secs()),
        }
    }

    /// Whether the token runs out within a week and can be renewed.
    pub fn due(&self) -> bool {
        self.refresh.is_some()
            && self
                .expires_at
                .is_some_and(|end| end.saturating_sub(now()) < RENEW_BEFORE)
    }
}

/// The device sign-in: the listener confirms a code on Yandex's page.
pub(crate) fn device_flow() -> Result<ya_music::DeviceFlow> {
    let mut config = ya_music::Config::new(CLIENT_ID, CLIENT_SECRET);
    config.device_name = DEVICE_NAME.to_owned();
    ya_music::DeviceFlow::new(config).context("cannot start the yandex device sign-in")
}

/// A new token for `credentials` from its refresh token, kept at once.
pub(crate) async fn renew(credentials: &Credentials) -> Result<Credentials> {
    let refresh = credentials
        .refresh
        .clone()
        .context("the yandex token cannot be renewed")?;
    let grant = device_flow()?
        .refresh(&ya_music::RefreshToken::new(refresh.clone()))
        .await
        .context("cannot renew the yandex token")?;
    let renewed = Credentials::granted(grant, Some(refresh));
    store(&renewed)?;
    Ok(renewed)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn path() -> PathBuf {
    credentials::dir("yandex").join(credentials::FILE)
}

/// Extracts the token from what the listener pastes: the address the OAuth page redirected
/// to, an `access_token=…` pair, or the bare token. Refuses anything without one.
pub fn token(input: &str) -> Result<String> {
    let trimmed = input.trim();
    if let Some((_, rest)) = trimmed.split_once("access_token=") {
        let value = rest.split(['&', '#', ' ']).next().unwrap_or_default();
        if valid(value) {
            return Ok(value.to_owned());
        }
        bail!("the access_token in that address does not look like one");
    }
    let bare = trimmed.strip_prefix("OAuth ").unwrap_or(trimmed).trim();
    if valid(bare) {
        return Ok(bare.to_owned());
    }
    bail!("that is no yandex music token; paste the address the sign-in page ended on");
}

/// A token is a few dozen url-safe characters, `y0_…` on newer accounts.
fn valid(value: &str) -> bool {
    value.len() >= 20
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub(crate) fn load() -> Option<Credentials> {
    let bytes = std::fs::read(path()).ok()?;
    let credentials: Credentials = serde_json::from_slice(&bytes).ok()?;
    valid(&credentials.token).then_some(credentials)
}

pub(crate) fn store(credentials: &Credentials) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(credentials).context("cannot serialize yandex credentials")?;
    credentials::write(&path(), &bytes).context("cannot store yandex credentials")
}

pub(crate) fn forget() {
    credentials::remove(&path());
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "y0_AgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn the_token_reads_from_every_paste() {
        let redirect = format!(
            "https://music.yandex.ru/#access_token={TOKEN}&token_type=bearer&expires_in=31535999"
        );
        assert_eq!(token(&redirect).unwrap(), TOKEN);
        assert_eq!(token(&format!("access_token={TOKEN}")).unwrap(), TOKEN);
        assert_eq!(token(&format!("  {TOKEN}\n")).unwrap(), TOKEN);
        assert_eq!(token(&format!("OAuth {TOKEN}")).unwrap(), TOKEN);
    }

    #[test]
    fn a_pasted_token_stored_before_renewal_still_reads() {
        let old: Credentials = serde_json::from_str(&format!(r#"{{"token":"{TOKEN}"}}"#)).unwrap();
        assert_eq!(old.refresh, None);
        assert!(!old.due());
    }

    #[test]
    fn only_a_renewable_token_near_its_end_is_due() {
        let soon = Credentials {
            token: TOKEN.into(),
            refresh: Some("r".into()),
            expires_at: Some(now() + 60),
        };
        let later = Credentials {
            expires_at: Some(now() + 30 * 24 * 60 * 60),
            ..soon.clone()
        };
        let pasted = Credentials {
            refresh: None,
            ..soon.clone()
        };
        assert!(soon.due());
        assert!(!later.due());
        assert!(!pasted.due());
    }

    #[test]
    fn anything_else_is_refused() {
        assert!(token("").is_err());
        assert!(token("short").is_err());
        assert!(token("https://music.yandex.ru/#access_token=&x=1").is_err());
        assert!(token("not a token at all, with spaces").is_err());
    }
}
