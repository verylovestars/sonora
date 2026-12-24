//! My Wave, Yandex's endless station tuned to the account, and the playlists Yandex makes for
//! it, both asked of [`ya_music`]. The tracks the wave names are looked up again through the
//! mobile api, so they arrive with their album and artists as every other track does.

use anyhow::{Context as _, Result};
use async_trait::async_trait;

use music::features::Stations;
use music::{GenreItem, GenreSection, HomeFeed, ItemId, Playlist, Station, Track};
use ya_music::WaveFeedback;

use crate::client::YandexClient;
use crate::wire;

/// The station id My Wave goes by in Sonora, the one Yandex's rotor gives it.
pub const MY_WAVE: &str = "user:onyourwave";

/// What the home feed calls the wave and the playlists made for the account. They are the
/// provider's own content, as every other shelf title a provider sends is.
const WAVE_TITLE: &str = "My Wave";
const MADE_FOR_YOU: &str = "Made for you";

impl YandexClient {
    /// The home feed: My Wave first, then the playlists Yandex generated for the account. A
    /// shelf that does not answer is left out rather than failing the whole feed.
    pub(crate) async fn wave_home(&self) -> Result<HomeFeed> {
        let mut sections = vec![GenreSection {
            title: WAVE_TITLE.to_owned(),
            items: vec![GenreItem::Station(my_wave())],
            more: None,
        }];
        match self.ya().personal_playlists().await {
            Ok(personal) => {
                let items: Vec<GenreItem> = personal
                    .into_iter()
                    .filter_map(|playlist| {
                        let id = playlist.id?;
                        let owner = id.owner_uid.to_string();
                        Some(GenreItem::Playlist(Playlist {
                            id: ItemId::provider(wire::playlist_id(&owner, &id.kind.to_string())),
                            name: playlist.title,
                            owned: owner == self.uid(),
                            owner_id: owner,
                            cover: wire::picture(playlist.cover_uri.as_deref(), wire::LARGE),
                            read_only: true,
                            ..Playlist::default()
                        }))
                    })
                    .collect();
                if !items.is_empty() {
                    sections.push(GenreSection {
                        title: MADE_FOR_YOU.to_owned(),
                        items,
                        more: None,
                    });
                }
            }
            Err(error) => log::warn!("yandex: the personal playlists did not answer: {error}"),
        }
        Ok(HomeFeed {
            sections,
            ..HomeFeed::default()
        })
    }
}

#[async_trait]
impl Stations for YandexClient {
    async fn station(&self, station_id: &str) -> Result<Station> {
        match station_id {
            MY_WAVE => Ok(my_wave()),
            other => anyhow::bail!("yandex music has no station {other}"),
        }
    }

    fn share_url(&self, _station_id: &str) -> Option<String> {
        None
    }

    /// The next batch of the wave, continuing after the last track of the one before. Opening
    /// the wave tells Yandex it started, which tunes what it picks.
    async fn stretch(
        &self,
        station_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        if station_id != MY_WAVE {
            anyhow::bail!("yandex music has no station {station_id}");
        }
        let ya = self.ya();
        if from.is_none()
            && let Err(error) = ya.send_wave_feedback(&WaveFeedback::WaveStarted).await
        {
            log::warn!("yandex: cannot tell my wave it started: {error}");
        }
        let batch = ya
            .wave_batch(from)
            .await
            .context("cannot load the next tracks of my wave")?;
        let ids: Vec<String> = batch.tracks.iter().map(|track| track.id.clone()).collect();
        let tracks = self.lookup(&ids).await?;
        let next = ids.last().cloned();
        Ok((tracks, next))
    }
}

/// My Wave as a station card.
fn my_wave() -> Station {
    Station {
        id: ItemId::provider(MY_WAVE),
        name: WAVE_TITLE.to_owned(),
        cover: None,
    }
}
