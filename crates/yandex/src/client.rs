//! Yandex Music's mobile api at `api.music.yandex.net`, the one the Android app talks to. Every
//! call carries the account's OAuth token, and every answer wraps what was asked for in a
//! `result`, or says why not in an `error`.
//!
//! The endpoints follow the community clients, chiefly
//! [yandex-music-rs](https://github.com/vyfor/yandex-music-rs) and MarshalX's
//! `yandex-music-api`, since Yandex documents none of them.

use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures::StreamExt as _;
use serde_json::Value;

use ya_music::{PlaylistId, StreamQuality};

use crate::{decrypt, wire};
use music::features::{PlaylistVisibility, Radio};
use music::{
    Album, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, ArtistRef, CoverSize, Encoding,
    ItemId, MediaKind, MusicApi, Offer, Playlist, PlaylistDetail, Quality, SavedArtist,
    SignInFailure, SignInProblem, Throttled, Track, TrackId, UserProfile, distinct_covers, escape,
};

pub(crate) const API: &str = "https://api.music.yandex.net";
/// What the Android app calls itself, which some endpoints want before they answer in full.
const CLIENT: &str = "YandexMusicAndroid/24023621";
const AGENT: &str = "Yandex-Music-API";
/// Where the website shows a track, an album, an artist or a playlist.
const SITE: &str = "https://music.yandex.ru";

/// How many tracks one `tracks` lookup asks for, and how many lookups run at once.
const LOOKUP: usize = 250;
const LOOKUPS_AT_ONCE: usize = 4;
/// How many releases an artist page asks for at once.
const DISCOGRAPHY: u32 = 200;
/// How many results a search asks for.
const SEARCH_PAGE: u32 = 30;

/// The levels Yandex serves, best first: lossless, `nq` and `lq`.
pub(crate) const QUALITIES: &[Offer] = &[
    Offer {
        quality: Quality::Lossless,
        encoding: Encoding::Flac {
            depth: 24,
            rate: 48_000,
        },
        up_to: true,
    },
    Offer {
        quality: Quality::High,
        encoding: Encoding::Aac { kbps: 256 },
        up_to: true,
    },
    Offer {
        quality: Quality::Low,
        encoding: Encoding::Aac { kbps: 64 },
        up_to: true,
    },
];

/// A track's file as it starts to arrive, with what decrypts it and what it is.
pub struct Opened {
    pub response: reqwest::Response,
    /// The hex key the file is encrypted with, or `None` for a file sent in the clear.
    pub key: Option<String>,
    /// The codec `get-file-info` names, such as `flac` or `aac-mp4`.
    pub codec: Option<String>,
    /// The bitrate in kilobits a second, zero for a lossless file.
    pub bitrate: Option<u64>,
}

#[derive(Clone)]
pub struct YandexClient {
    pub(crate) http: reqwest::Client,
    /// The same token through [`ya_music`], which asks for My Wave and the personal playlists.
    ya: ya_music::Client,
    profile: UserProfile,
}

impl YandexClient {
    /// Signs in with an OAuth token: reads the account it belongs to, which also proves the
    /// token is still good.
    pub async fn connect(token: &str) -> Result<Self> {
        let mut client = Self::unopened(token)?;
        let status = client
            .get("/account/status")
            .await
            .context("cannot read the account")?;
        client.profile = wire::profile(&status);
        client
            .ya
            .account()
            .await
            .context("cannot read the account through ya-music")?;
        if client.profile.id.is_empty() {
            return Err(SignInFailure(SignInProblem::Credentials))
                .context("yandex answered with no account for that token");
        }
        Ok(client)
    }

    /// A client for `token` that has not reached Yandex, for playing what is already kept.
    pub fn offline(token: &str) -> Result<Self> {
        Self::unopened(token)
    }

    fn unopened(token: &str) -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!("OAuth {token}"))
            .context("the token holds characters a header cannot")?;
        authorization.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, authorization);
        headers.insert(
            "X-Yandex-Music-Client",
            reqwest::header::HeaderValue::from_static(CLIENT),
        );
        let http = reqwest::Client::builder()
            .user_agent(AGENT)
            .default_headers(headers)
            .build()
            .context("cannot build the yandex http client")?;
        let ya = ya_music::Client::authenticated(&ya_music::AccessToken::new(token))
            .context("cannot build the ya-music client")?;
        Ok(Self {
            http,
            ya,
            profile: UserProfile {
                id: String::new(),
                display_name: String::new(),
                avatar: None,
            },
        })
    }

    pub(crate) fn uid(&self) -> &str {
        &self.profile.id
    }

    pub(crate) fn ya(&self) -> &ya_music::Client {
        &self.ya
    }

    /// Full tracks for `ids`, in the order asked for.
    pub(crate) async fn lookup(&self, ids: &[String]) -> Result<Vec<Track>> {
        self.tracks(ids).await
    }

    pub(crate) async fn get(&self, path: &str) -> Result<Value> {
        let response = self
            .http
            .get(format!("{API}{path}"))
            .send()
            .await
            .context("cannot reach yandex music")?;
        answer(response).await
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Result<Value> {
        let response = self
            .http
            .post(format!("{API}{path}"))
            .form(form)
            .send()
            .await
            .context("cannot reach yandex music")?;
        answer(response).await
    }

    /// Full tracks for `ids`, each a track id or `track:album`, in the order asked for. Big
    /// lists are looked up a slice at a time, a few slices at once.
    async fn tracks(&self, ids: &[String]) -> Result<Vec<Track>> {
        let lookups: Vec<_> = ids
            .chunks(LOOKUP)
            .map(|chunk| {
                let (client, joined) = (self.clone(), chunk.join(","));
                async move {
                    let found = client
                        .post(
                            "/tracks",
                            &[("track-ids", &joined), ("with-positions", "true")],
                        )
                        .await?;
                    Ok(found
                        .as_array()
                        .map(|list| wire::tracks(list))
                        .unwrap_or_default())
                }
            })
            .collect();
        let pages: Vec<Result<Vec<Track>>> = futures::stream::iter(lookups)
            .buffered(LOOKUPS_AT_ONCE)
            .collect()
            .await;
        let mut tracks = Vec::with_capacity(ids.len());
        for page in pages {
            tracks.extend(page?);
        }
        Ok(tracks)
    }

    /// Likes or unlikes items of one `kind` (`track`, `album`, `artist` or `playlist`).
    async fn like(&self, kind: &str, id: &str, liked: bool) -> Result<()> {
        let ya = &self.ya;
        let number = || {
            id.parse::<u64>()
                .with_context(|| format!("{id} is not a yandex {kind} id"))
        };
        let done = match (kind, liked) {
            ("track", true) => ya.like_track(id).await,
            ("track", false) => ya.unlike_track(id).await,
            ("album", true) => ya.like_album(number()?).await,
            ("album", false) => ya.unlike_album(number()?).await,
            ("artist", true) => ya.like_artist(number()?).await,
            ("artist", false) => ya.unlike_artist(number()?).await,
            ("playlist", true) => ya.like_playlist(playlist_ref(id)?).await,
            ("playlist", false) => ya.unlike_playlist(playlist_ref(id)?).await,
            _ => bail!("yandex music has no likes on {kind}s"),
        };
        done.with_context(|| format!("cannot change the like on {kind} {id}"))
    }

    /// A playlist as the api answers it, with its tracks in full.
    async fn playlist_value(&self, playlist_id: &str) -> Result<Value> {
        let (owner, kind) = wire::split_playlist(playlist_id)
            .with_context(|| format!("{playlist_id} is not a yandex playlist id"))?;
        self.get(&format!(
            "/users/{}/playlists/{}?richTracks=true",
            escape::component(owner),
            escape::component(kind)
        ))
        .await
        .with_context(|| format!("cannot load the playlist {playlist_id}"))
    }

    /// The kind of one of the account's own playlists, refusing someone else's.
    fn own_kind<'a>(&self, playlist_id: &'a str) -> Result<&'a str> {
        match wire::split_playlist(playlist_id) {
            Some((owner, kind)) if owner == self.uid() => Ok(kind),
            Some(_) => bail!("only your own playlists can be changed"),
            None => bail!("{playlist_id} is not a yandex playlist id"),
        }
    }

    /// An owned playlist as [`ya_music`] names it, refusing anyone else's.
    fn own(&self, playlist_id: &str) -> Result<PlaylistId> {
        self.own_kind(playlist_id)?;
        playlist_ref(playlist_id)
    }

    /// The tracks of a playlist answer. A rich answer carries every track; a short one only
    /// names them, and the rest is looked up.
    async fn playlist_entries(&self, value: &Value) -> Result<Vec<Track>> {
        let entries = wire::list(value, "tracks");
        if entries.iter().all(|entry| entry.get("track").is_some()) {
            return Ok(entries.iter().filter_map(wire::entry).collect());
        }
        let ids: Vec<String> = entries.iter().filter_map(short_id).collect();
        self.tracks(&ids).await
    }

    /// Applies one change to an owned playlist, at the revision it was read at.
    async fn search_kind(&self, query: &str, kind: &str) -> Result<Value> {
        let found = self
            .get(&format!(
                "/search?text={}&type={kind}&page=0&page-size={SEARCH_PAGE}&nocorrect=false",
                escape::component(query)
            ))
            .await
            .context("cannot search yandex music")?;
        Ok(found[format!("{kind}s")]["results"].clone())
    }

    async fn brief(&self, artist_id: &str) -> Result<Value> {
        self.get(&format!(
            "/artists/{}/brief-info",
            escape::component(artist_id)
        ))
        .await
        .with_context(|| format!("cannot load the artist {artist_id}"))
    }

    /// The station seeded by a track, from its start or after the track `queue` names.
    async fn station(&self, track_id: &str, queue: Option<&str>) -> Result<Vec<Track>> {
        let mut path = format!(
            "/rotor/station/track:{}/tracks?settings2=true",
            escape::component(track_id)
        );
        if let Some(queue) = queue {
            path.push_str(&format!("&queue={}", escape::component(queue)));
        }
        let station = self.get(&path).await?;
        Ok(wire::list(&station, "sequence")
            .iter()
            .filter_map(|item| wire::track(&item["track"]))
            .collect())
    }

    async fn similar(&self, track_id: &str) -> Result<Vec<Track>> {
        let similar = self
            .get(&format!("/tracks/{}/similar", escape::component(track_id)))
            .await?;
        Ok(wire::tracks(wire::list(&similar, "similarTracks")))
    }

    /// What `get-file-info` calls `quality`, the level a file is asked for at. It names where
    /// a kept file sits in the vault, so it stays the service's own word.
    pub(crate) fn served(quality: Quality) -> &'static str {
        match Self::tier(quality) {
            StreamQuality::Lossless => "lossless",
            StreamQuality::High => "nq",
            StreamQuality::Standard => "lq",
        }
    }

    fn tier(quality: Quality) -> StreamQuality {
        match quality.within(QUALITIES) {
            Quality::HiRes | Quality::Lossless => StreamQuality::Lossless,
            Quality::High | Quality::Normal => StreamQuality::High,
            Quality::Low => StreamQuality::Standard,
        }
    }

    /// Asks [`ya_music`] where a track's file is at `quality` and starts downloading it. A
    /// lossless file comes encrypted, with its key beside the address.
    pub async fn open_stream(&self, track_id: &str, quality: Quality) -> Result<Opened> {
        let source = self
            .ya
            .stream_source(track_id, Self::tier(quality))
            .await
            .with_context(|| format!("cannot find the file of {track_id}"))?;
        let response = self
            .http
            .get(&source.url)
            .send()
            .await
            .context("cannot reach the yandex storage")?
            .error_for_status()
            .context("the yandex storage refused the file")?;
        Ok(Opened {
            response,
            key: source.key.as_ref().map(|key| hex(key.expose())),
            codec: Some(source.codec),
            bitrate: (source.bitrate_kbps > 0).then_some(u64::from(source.bitrate_kbps)),
        })
    }
}

/// A playlist id of ours, `owner:kind`, as [`ya_music`] takes it.
fn playlist_ref(id: &str) -> Result<PlaylistId> {
    let (owner, kind) =
        wire::split_playlist(id).with_context(|| format!("{id} is not a yandex playlist id"))?;
    Ok(PlaylistId {
        owner_uid: owner
            .parse()
            .with_context(|| format!("{id} has no numeric owner"))?,
        kind: kind
            .parse()
            .with_context(|| format!("{id} has no numeric kind"))?,
    })
}

/// A [`ya_music`] playlist id as ours.
fn playlist_text(id: PlaylistId) -> String {
    wire::playlist_id(&id.owner_uid.to_string(), &id.kind.to_string())
}

/// A file key as the hex the vault keeps it in.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What a codec `get-file-info` names is, at its bitrate in kilobits a second. FLAC is left
/// for the decoder to tell, since nothing here says its depth or its rate.
pub(crate) fn encoding(codec: Option<&str>, kbps: Option<u64>) -> Option<Encoding> {
    let kbps = kbps.unwrap_or_default() as u32;
    Some(match codec? {
        "flac" | "flac-mp4" => return None,
        "aac" | "he-aac" | "aac-mp4" | "he-aac-mp4" => Encoding::Aac { kbps },
        "mp3" => Encoding::Mp3 { kbps },
        _ => Encoding::Other,
    })
}

/// The key for an encrypted file, read from the hex `get-file-info` names it by.
pub(crate) fn file_key(hex: Option<&str>) -> Result<Option<decrypt::Key>> {
    hex.map(decrypt::key).transpose()
}

/// Reads an answer: its `result` when it has one, or the reason it was refused.
async fn answer(response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .with_context(|| format!("yandex answered {status} with something other than json"))?;
    let error = &body["error"];
    let reason = wire::text(error, &["message", "name"])
        .or_else(|| error.as_str())
        .unwrap_or_default()
        .to_owned();
    match status.as_u16() {
        401 | 403 => {
            return Err(SignInFailure(SignInProblem::Credentials))
                .with_context(|| format!("yandex refused the token: {reason}"));
        }
        429 => return Err(Throttled).context("yandex is refusing for now"),
        _ => {}
    }
    if !status.is_success() || !error.is_null() {
        bail!("yandex answered {status}: {reason}");
    }
    Ok(body.get("result").cloned().unwrap_or(body))
}

/// The `track:album` id a short playlist entry or a like names its track by.
fn short_id(entry: &Value) -> Option<String> {
    let track = wire::id(&entry["id"])?;
    Some(match wire::id(&entry["albumId"]) {
        Some(album) => format!("{track}:{album}"),
        None => track,
    })
}

#[async_trait]
impl MusicApi for YandexClient {
    fn cover_at(&self, cover: &str, size: CoverSize) -> Option<String> {
        let size = match size {
            CoverSize::Large => wire::LARGE,
            CoverSize::Full => wire::FULL,
        };
        wire::resize(cover, size)
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        let path = match kind {
            MediaKind::Track => format!("track/{}", escape::component(id)),
            MediaKind::Album => format!("album/{}", escape::component(id)),
            MediaKind::Artist => format!("artist/{}", escape::component(id)),
            MediaKind::Playlist => {
                let (owner, kind) = wire::split_playlist(id)?;
                format!(
                    "users/{}/playlists/{}",
                    escape::component(owner),
                    escape::component(kind)
                )
            }
        };
        Some(format!("{SITE}/{path}"))
    }

    async fn profile(&self) -> Result<UserProfile> {
        Ok(self.profile.clone())
    }

    async fn home(&self) -> Result<music::HomeFeed> {
        self.wave_home().await
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let brief = self.brief(artist_id).await?;
        let artist = &brief["artist"];
        let own = ArtistRef {
            name: wire::text(artist, &["name"]).unwrap_or_default().to_owned(),
            id: Some(ItemId::provider(artist_id)),
            ..ArtistRef::default()
        };
        Ok(Artist {
            name: own.name.clone(),
            cover_large: wire::portrait(artist, wire::LARGE),
            biography: wire::text(&artist["description"], &["text"]).map(str::to_owned),
            monthly_listeners: wire::number(&brief["stats"], &["lastMonthListeners"]),
            top_tracks: wire::tracks(wire::list(&brief, "popularTracks")),
            albums: wire::list(&brief, "albums")
                .iter()
                .filter_map(wire::album)
                .map(|album| album.credit(&own))
                .collect(),
            ..Artist::default()
        })
    }

    async fn artist_catalogue(&self, artist_id: &str, _known: &[Track]) -> Result<ArtistCatalogue> {
        let path = format!(
            "/artists/{}/direct-albums?page=0&page-size={DISCOGRAPHY}&sort-by=year",
            escape::component(artist_id)
        );
        let (albums, brief) = tokio::join!(self.get(&path), self.brief(artist_id));
        let albums = albums.context("cannot load the discography")?;
        Ok(ArtistCatalogue {
            albums: wire::list(&albums, "albums")
                .iter()
                .filter_map(wire::album)
                .collect(),
            top_tracks: Vec::new(),
            appears_on: brief
                .map(|brief| {
                    wire::list(&brief, "alsoAlbums")
                        .iter()
                        .filter_map(wire::album)
                        .collect()
                })
                .unwrap_or_default(),
            ..ArtistCatalogue::default()
        })
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        let brief = self.brief(artist_id).await?;
        let artist = &brief["artist"];
        Ok(ArtistProfile {
            name: wire::text(artist, &["name"]).unwrap_or_default().to_owned(),
            cover_large: wire::portrait(artist, wire::LARGE),
            biography: wire::text(&artist["description"], &["text"]).map(str::to_owned),
        })
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let found = self
            .post("/artists", &[("artist-ids", &ids.join(","))])
            .await
            .context("cannot load the artists")?;
        Ok(found
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(wire::saved_artist)
            .filter_map(|artist| Some((artist.id.as_str().to_owned(), artist.cover?)))
            .collect())
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let likes = self
            .get(&format!(
                "/users/{}/likes/tracks",
                escape::component(self.uid())
            ))
            .await
            .context("cannot load the liked tracks")?;
        let entries = wire::list(&likes["library"], "tracks");
        let ids: Vec<String> = entries.iter().filter_map(short_id).collect();
        let added: HashMap<String, i64> = entries
            .iter()
            .filter_map(|entry| {
                let at = music::iso_8601_to_epoch(wire::text(entry, &["timestamp"]))?;
                Some((wire::id(&entry["id"])?, at))
            })
            .collect();
        let mut tracks = self.tracks(&ids).await?;
        for track in &mut tracks {
            track.added_at = track
                .id
                .as_ref()
                .and_then(TrackId::provider)
                .and_then(|id| added.get(id).copied());
        }
        Ok(tracks)
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        self.like("track", track_id, saved).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let found = self
            .get(&format!("/tracks/{}", escape::component(track_id)))
            .await
            .with_context(|| format!("cannot load the track {track_id}"))?;
        found
            .as_array()
            .and_then(|list| list.first())
            .and_then(wire::track)
            .with_context(|| format!("cannot read the yandex track {track_id}"))
    }

    /// Yandex names nobody beyond a track's artists, so the song page credits those itself.
    async fn credits(&self, _track_id: &str) -> Result<Vec<music::Credit>> {
        Ok(Vec::new())
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let uid = escape::component(self.uid());
        let (own_path, liked_path) = (
            format!("/users/{uid}/playlists/list"),
            format!("/users/{uid}/likes/playlists"),
        );
        let (own, liked) = tokio::join!(self.get(&own_path), self.get(&liked_path));
        let own = own.context("cannot load the playlists")?;
        let liked = liked
            .inspect_err(|error| log::warn!("yandex: cannot load the liked playlists: {error:#}"))
            .unwrap_or_default();
        let mut seen = HashSet::new();
        Ok([own, liked]
            .iter()
            .flat_map(|list| list.as_array().map(Vec::as_slice).unwrap_or_default())
            .filter_map(|value| wire::playlist(value, self.uid()))
            .filter(|playlist| seen.insert(playlist.id.clone()))
            .collect())
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        let created = self
            .ya
            .create_playlist(name)
            .await
            .context("cannot create the playlist")?;
        // ya-music creates a public playlist, while a new one in Sonora starts private
        self.ya
            .set_playlist_visibility(created.id, ya_music::PlaylistVisibility::Private)
            .await
            .context("cannot make the new playlist private")?;
        Ok(playlist_text(created.id))
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        self.ya
            .rename_playlist(self.own(playlist_id)?, name)
            .await
            .context("cannot rename the playlist")?;
        Ok(())
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        self.ya
            .delete_playlist(self.own(playlist_id)?)
            .await
            .context("cannot delete the playlist")
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        self.like("playlist", playlist_id, false).await
    }

    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        self.like("playlist", playlist_id, true).await
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.add_tracks_to_playlist(playlist_id, &[track_id.to_owned()])
            .await
    }

    /// Inserts every track at the end in one change.
    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        // ya-music refuses an empty insert, and a new playlist is created with nothing in it
        if track_ids.is_empty() {
            return Ok(());
        }
        self.ya
            .add_playlist_tracks(self.own(playlist_id)?, track_ids)
            .await
            .context("cannot add the tracks to the playlist")?;
        Ok(())
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.ya
            .remove_playlist_tracks(self.own(playlist_id)?, &[track_id.to_owned()])
            .await
            .context("cannot remove the track from the playlist")?;
        Ok(())
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        let liked = self
            .get(&format!(
                "/users/{}/likes/albums?rich=true",
                escape::component(self.uid())
            ))
            .await
            .context("cannot load the liked albums")?;
        Ok(liked
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(wire::liked_album)
            .collect())
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.like("album", album_id, saved).await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        let liked = self
            .get(&format!(
                "/users/{}/likes/artists?with-timestamps=true",
                escape::component(self.uid())
            ))
            .await
            .context("cannot load the liked artists")?;
        Ok(liked
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(wire::saved_artist)
            .collect())
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.like("artist", artist_id, saved).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let value = self
            .get(&format!(
                "/albums/{}/with-tracks",
                escape::component(album_id)
            ))
            .await
            .with_context(|| format!("cannot load the album {album_id}"))?;
        let album =
            wire::album(&value).with_context(|| format!("cannot read the album {album_id}"))?;
        Ok(AlbumDetail {
            album,
            tracks: wire::volumes(&value),
            ..AlbumDetail::default()
        })
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album(album_id).await?.tracks)
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let value = self.playlist_value(playlist_id).await?;
        let playlist = wire::playlist(&value, self.uid())
            .with_context(|| format!("cannot read the playlist {playlist_id}"))?;
        let tracks = self.playlist_entries(&value).await?;
        Ok(PlaylistDetail {
            playlist,
            tracks,
            continuation: None,
        })
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        let value = self.playlist_value(playlist_id).await?;
        self.playlist_entries(&value).await
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        let tracks = self.playlist_tracks(playlist_id).await?;
        Ok(distinct_covers(&tracks, wanted))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let found = self.search_kind(query, "track").await?;
        Ok(found
            .as_array()
            .map(|list| wire::tracks(list))
            .unwrap_or_default())
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let found = self.search_kind(query, "album").await?;
        Ok(found
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(wire::album)
            .collect())
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let found = self.search_kind(query, "playlist").await?;
        Ok(found
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|value| wire::playlist(value, self.uid()))
            .collect())
    }
}

#[async_trait]
impl PlaylistVisibility for YandexClient {
    async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()> {
        let visibility = match public {
            true => ya_music::PlaylistVisibility::Public,
            false => ya_music::PlaylistVisibility::Private,
        };
        self.ya
            .set_playlist_visibility(self.own(playlist_id)?, visibility)
            .await
            .context("cannot change the playlist's visibility")?;
        Ok(())
    }
}

#[async_trait]
impl Radio for YandexClient {
    /// The track's station, a stretch at a time, each continuing after the last track of the
    /// one before. Where the station will not answer, the similar tracks stand in for it.
    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        match self.station(track_id, from).await {
            Ok(tracks) if !tracks.is_empty() => {
                let next = tracks
                    .last()
                    .and_then(|track| track.id.clone()?.into_provider());
                Ok((tracks, next))
            }
            Ok(_) if from.is_some() => Ok((Vec::new(), None)),
            result => {
                if let Err(error) = result {
                    log::warn!("yandex: the station of {track_id} did not answer: {error:#}");
                }
                let similar = self
                    .similar(track_id)
                    .await
                    .context("cannot load the similar tracks")?;
                Ok((similar, None))
            }
        }
    }
}
