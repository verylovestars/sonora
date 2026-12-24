//! Yandex Music: sign-in with an OAuth token, the catalogue, the account's likes and playlists
//! over the mobile api the Android app uses, and files that arrive AES-encrypted.

mod auth;
mod client;
mod decrypt;
mod links;
mod playback;
mod wave;
mod wire;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;

use music::features::{Keeps, PlaylistVisibility, Qualities, Radio, Stations};
use music::{
    Features, InputSource, MusicApi as _, MusicProvider, PlaybackFactory, PromptSink,
    ProviderSession, Shape, SignIn, SignInPrompt,
};

pub use auth::{TOKEN_PAGE, token};
pub use client::YandexClient;
pub use decrypt::Sealed;
pub use wave::MY_WAVE;

/// A Yandex track downloading and decrypting as it plays.
pub type Stream = sound::stream::Stream<Sealed>;

pub struct YandexProvider;

impl YandexProvider {
    pub fn new() -> Self {
        Self
    }

    async fn connect(input: &str) -> Result<ProviderSession> {
        let token = auth::token(input)?;
        let client = YandexClient::connect(&token)
            .await
            .context("cannot reach yandex music with that token")?;
        let profile = client.profile().await?;
        auth::store(&auth::Credentials {
            token,
            refresh: None,
            expires_at: None,
        })?;
        Ok(session(client, profile))
    }

    /// Signs in with the device flow: shows the code to confirm on Yandex's page, waits for
    /// it, and keeps the token with what renews it.
    async fn device(prompt: PromptSink) -> Result<ProviderSession> {
        let flow = auth::device_flow()?;
        let grant = flow
            .begin()
            .await
            .context("cannot start the yandex sign-in")?;
        prompt(SignInPrompt::Code {
            code: grant.user_code.clone(),
            url: grant.verification_url.clone(),
        });
        let granted = flow
            .poll_until_granted(&grant, tokio::time::sleep)
            .await
            .context("the yandex sign-in was not confirmed")?;
        let credentials = auth::Credentials::granted(granted, None);
        let client = YandexClient::connect(&credentials.token)
            .await
            .context("cannot reach yandex music with the new token")?;
        let profile = client.profile().await?;
        auth::store(&credentials)?;
        Ok(session(client, profile))
    }

    async fn restore_stored() -> Result<Option<ProviderSession>> {
        let Some(mut remembered) = auth::load() else {
            return Ok(None);
        };
        if remembered.due() {
            match auth::renew(&remembered).await {
                Ok(renewed) => remembered = renewed,
                Err(error) => log::warn!("yandex: {error:#}"),
            }
        }
        let connected = match YandexClient::connect(&remembered.token).await {
            Err(error)
                if remembered.refresh.is_some()
                    && !music::trouble::offline(&format!("{error:#}")) =>
            {
                log::info!("yandex: the stored token was refused, renewing it: {error:#}");
                match auth::renew(&remembered).await {
                    Ok(renewed) => YandexClient::connect(&renewed.token).await,
                    Err(renewal) => Err(error.context(format!("{renewal:#}"))),
                }
            }
            connected => connected,
        };
        match connected {
            Ok(client) => {
                let profile = client.profile().await?;
                Ok(Some(session(client, profile)))
            }
            Err(error) if music::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) => {
                log::warn!("yandex: the stored token is no longer usable: {error:#}");
                Ok(None)
            }
        }
    }
}

fn session(client: YandexClient, profile: music::UserProfile) -> ProviderSession {
    let api = Arc::new(client.clone());
    ProviderSession {
        profile,
        playback: playback::factory(client),
        shape: Shape::Saved,
        authenticated: true,
        features: Features::default()
            .with::<dyn Radio>(api.clone())
            .with::<dyn Stations>(api.clone())
            .with::<dyn PlaylistVisibility>(api.clone())
            .fact(Keeps)
            .fact(Qualities(client::QUALITIES)),
        api,
    }
}

impl Default for YandexProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MusicProvider for YandexProvider {
    fn name(&self) -> &'static str {
        "Yandex Music"
    }

    fn slug(&self) -> &'static str {
        "yandex"
    }

    fn link(&self, link: &str) -> Option<music::link::Linked> {
        links::read(link)
    }

    fn reach(&self) -> Option<String> {
        Some("api.music.yandex.net".to_owned())
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Default]
    }

    fn stored(&self) -> bool {
        auth::load().is_some()
    }

    fn public_art(&self) -> bool {
        // covers live on avatars.yandex.net, open to anyone with the url
        true
    }

    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        let remembered = auth::load()?;
        let client = YandexClient::offline(&remembered.token)
            .inspect_err(|error| log::warn!("yandex: cannot build an offline client: {error:#}"))
            .ok()?;
        Some(playback::factory(client))
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored().await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        prompt: PromptSink,
        mut input: InputSource,
    ) -> Result<ProviderSession> {
        match method {
            SignIn::Default => Self::device(prompt).await,
            SignIn::Secret => {
                prompt(SignInPrompt::Secret);
                let pasted = input.recv().await.context("sign-in was cancelled")?;
                Self::connect(&pasted).await
            }
            SignIn::Anonymous => Err(anyhow::anyhow!("yandex music has no anonymous sign-in")),
            SignIn::Path(_) => Err(anyhow::anyhow!(
                "yandex music does not sign in with a folder path"
            )),
            SignIn::Credentials { .. } => Err(anyhow::anyhow!(
                "yandex music does not sign in with a server address"
            )),
        }
    }

    fn sign_out(&self) {
        auth::forget();
    }
}
