use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use gpui_kit::SharedString;
use keyring::Entry;
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, CsrfToken, EndpointNotSet, EndpointSet,
    PkceCodeChallenge, RedirectUrl, Scope, TokenResponse, TokenUrl, basic::BasicClient,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    net::TcpListener,
    sync::Mutex as AsyncMutex,
    time::{Duration, timeout},
};

use crate::{
    credential_worker,
    model::{Album, AlbumRef, Artist, ArtistRef, Playlist, Provider, Track, UserProfile},
    oauth_callback::receive_callback,
    oauth_page::{OAuthStep, success_page},
};

const API_BASE_URL: &str = "https://api.spotify.com/v1/";
const AUTH_URL: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
const SCOPES: &[&str] = &[
    "streaming",
    "user-library-read",
    "playlist-read-private",
    "playlist-read-collaborative",
    "user-read-private",
];
const KEYCHAIN_SERVICE: &str = "dev.twoducks.cadence";
const KEYCHAIN_ACCOUNT: &str = "oauth-token";
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_EXPIRY_MARGIN_SECS: u64 = 10;
const LOGGED_OUT_CREDENTIAL: &str = "cadence-logged-out";
/// Spotify's page-size ceiling, used for the head probes.
const HEAD_PAGE_SIZE: u32 = 50;
/// How many single-track lookups overlap: enough to fit a 30-track radio
/// seed inside its timeout, small enough not to burst the rate limit.
const RESOLVE_CONCURRENCY: usize = 4;

type SpotifyOAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientIdSource {
    Environment,
    Saved,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotifyConfiguration {
    pub client_id: String,
    pub source: ClientIdSource,
}

pub fn resolve_configuration(
    environment_client_id: Option<&str>,
    saved_client_id: Option<&str>,
) -> Option<SpotifyConfiguration> {
    environment_client_id
        .and_then(normalized_client_id)
        .map(|client_id| SpotifyConfiguration {
            client_id,
            source: ClientIdSource::Environment,
        })
        .or_else(|| {
            saved_client_id
                .and_then(normalized_client_id)
                .map(|client_id| SpotifyConfiguration {
                    client_id,
                    source: ClientIdSource::Saved,
                })
        })
}

pub fn valid_client_id(client_id: &str) -> bool {
    let client_id = client_id.trim();
    client_id.len() == 32 && client_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What a failed Spotify request means for the caller, recovered from the
/// error chain before it is flattened into text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// The app exceeded Spotify's rolling rate-limit window. Retry no
    /// earlier than `retry_after` when Spotify sent one.
    RateLimited { retry_after: Option<Duration> },
    /// The token is missing, rejected, or expired beyond refresh: only a new
    /// sign-in can help.
    AuthExpired,
    /// Spotify understood the request and refuses it for this app or
    /// account. Signing in again does not help.
    Forbidden,
    /// Network trouble or a Spotify-side failure, worth retrying later.
    Transient,
    /// Everything else: bad request, parse failure, programmer error.
    Other,
}

/// The client has no token at all: the listener has to sign in.
#[derive(Debug)]
pub struct NotAuthorized;

impl std::fmt::Display for NotAuthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Spotify is not authorized")
    }
}

impl std::error::Error for NotAuthorized {}

/// Spotify serves a playlist's tracks only to its owner and collaborators,
/// and answers 403 for everyone else's.
#[derive(Debug)]
pub struct PlaylistNotAccessible;

impl std::fmt::Display for PlaylistNotAccessible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Spotify only lets this app open playlists you own or collaborate on")
    }
}

impl std::error::Error for PlaylistNotAccessible {}

/// A request was refused locally because the rate-limit gate is open: an
/// earlier request got a 429 and its cooldown has not passed yet.
#[derive(Debug)]
pub struct RateLimitActive {
    pub retry_after: Duration,
}

impl std::fmt::Display for RateLimitActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Spotify is rate limiting requests; retry in {}s",
            self.retry_after.as_secs().max(1)
        )
    }
}

impl std::error::Error for RateLimitActive {}

#[derive(Debug)]
enum SpotifyApiError {
    Status {
        status: u16,
        retry_after: Option<Duration>,
        detail: String,
    },
    Transport(String),
    InvalidToken,
}

impl std::fmt::Display for SpotifyApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status { status, detail, .. } if !detail.is_empty() => {
                write!(f, "Spotify API returned HTTP {status}: {detail}")
            }
            Self::Status { status, .. } => write!(f, "Spotify API returned HTTP {status}"),
            Self::Transport(message) => write!(f, "Spotify request failed: {message}"),
            Self::InvalidToken => f.write_str("Spotify access token is invalid"),
        }
    }
}

impl std::error::Error for SpotifyApiError {}

/// Fallback cooldown growth per consecutive 429 without a Retry-After
/// answer, and its cap.
const RATE_LIMIT_FALLBACK_BASE: Duration = Duration::from_secs(2);
const RATE_LIMIT_FALLBACK_MAX: Duration = Duration::from_secs(60);
/// Random extra hold-off so clients do not retry in lockstep.
const RATE_LIMIT_MAX_JITTER_MS: u64 = 750;

/// Cooldown shared by every Web API request. A 429 opens it for Spotify's
/// Retry-After answer (or an escalating fallback); while open, every request
/// fails fast with [`RateLimitActive`] instead of going to the network.
#[derive(Default)]
struct RateLimitGate {
    state: std::sync::Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    open_until: Option<std::time::Instant>,
    strikes: u32,
}

impl RateLimitGate {
    fn check(&self) -> Result<()> {
        self.check_at(std::time::Instant::now())
    }

    fn check_at(&self, now: std::time::Instant) -> Result<()> {
        let state = self.state.lock().expect("rate-limit gate lock");
        match state.open_until {
            Some(until) if until > now => Err(RateLimitActive {
                retry_after: until - now,
            }
            .into()),
            _ => Ok(()),
        }
    }

    fn trip(&self, retry_after: Option<Duration>) {
        self.trip_at(retry_after, std::time::Instant::now(), jitter());
    }

    fn trip_at(&self, retry_after: Option<Duration>, now: std::time::Instant, jitter: Duration) {
        let mut state = self.state.lock().expect("rate-limit gate lock");
        state.strikes = state.strikes.saturating_add(1);
        let wait = retry_after.unwrap_or_else(|| fallback_cooldown(state.strikes));
        state.open_until = Some(now + wait + jitter);
    }

    fn reset(&self) {
        self.reset_at(std::time::Instant::now());
    }

    fn reset_at(&self, now: std::time::Instant) {
        let mut state = self.state.lock().expect("rate-limit gate lock");
        // A success that was already in flight when a concurrent 429 opened
        // the cooldown must not clear it, or the strikes it earned.
        let cooling = state.open_until.is_some_and(|until| until > now);
        if !cooling {
            *state = GateState::default();
        }
    }
}

fn fallback_cooldown(strikes: u32) -> Duration {
    let exponent = strikes.saturating_sub(1).min(5);
    (RATE_LIMIT_FALLBACK_BASE * 2u32.pow(exponent)).min(RATE_LIMIT_FALLBACK_MAX)
}

fn jitter() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as u64;
    Duration::from_millis(nanos % (RATE_LIMIT_MAX_JITTER_MS + 1))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn classify_error(error: &anyhow::Error) -> ErrorKind {
    for cause in error.chain() {
        if let Some(api_error) = cause.downcast_ref::<SpotifyApiError>() {
            return classify_api_error(api_error);
        }
        if let Some(cooldown) = cause.downcast_ref::<RateLimitActive>() {
            return ErrorKind::RateLimited {
                retry_after: Some(cooldown.retry_after),
            };
        }
        if cause.downcast_ref::<NotAuthorized>().is_some() {
            return ErrorKind::AuthExpired;
        }
        if cause
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
        {
            return ErrorKind::Transient;
        }
    }
    ErrorKind::Other
}

fn classify_api_error(error: &SpotifyApiError) -> ErrorKind {
    match error {
        SpotifyApiError::InvalidToken => ErrorKind::AuthExpired,
        SpotifyApiError::Transport(_) => ErrorKind::Transient,
        SpotifyApiError::Status {
            status,
            retry_after,
            ..
        } => match status {
            429 => ErrorKind::RateLimited {
                retry_after: *retry_after,
            },
            401 => ErrorKind::AuthExpired,
            403 => ErrorKind::Forbidden,
            500..=599 => ErrorKind::Transient,
            _ => ErrorKind::Other,
        },
    }
}

pub(crate) async fn open_in_browser(url: &str) -> Result<()> {
    let url = url.to_owned();
    tokio::task::spawn_blocking(move || open::that(url))
        .await
        .context("browser task failed")??;
    Ok(())
}

fn playlist_tracks_error(error: anyhow::Error) -> anyhow::Error {
    match classify_error(&error) {
        ErrorKind::Forbidden => PlaylistNotAccessible.into(),
        _ => error,
    }
}

fn normalized_client_id(client_id: &str) -> Option<String> {
    let client_id = client_id.trim();
    (!client_id.is_empty()).then(|| client_id.to_owned())
}

fn validate_spotify_id<'a>(id: &'a str, kind: &str) -> Result<&'a str> {
    if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Ok(id)
    } else {
        bail!("invalid Spotify {kind} ID: {id}")
    }
}

fn spotify_uri(kind: &str, id: &str) -> String {
    format!("spotify:{kind}:{id}")
}

fn track_id_from_uri(uri: &str) -> Option<&str> {
    uri.strip_prefix("spotify:track:")
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn oauth_client(client_id: &str) -> Result<SpotifyOAuthClient> {
    Ok(BasicClient::new(ClientId::new(client_id.to_owned()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.to_owned())?)
        .set_token_uri(TokenUrl::new(TOKEN_URL.to_owned())?)
        .set_redirect_uri(RedirectUrl::new(REDIRECT_URI.to_owned())?))
}

fn classify_refresh_status(
    status: u16,
    retry_after: Option<Duration>,
    body: &str,
) -> anyhow::Error {
    #[derive(Deserialize)]
    struct OAuthErrorBody {
        #[serde(default)]
        error: String,
        #[serde(default)]
        error_description: String,
    }

    if let Ok(parsed) = serde_json::from_str::<OAuthErrorBody>(body)
        && !parsed.error.is_empty()
    {
        log::warn!(
            "spotify: token refresh failed ({status}): {} ({})",
            parsed.error,
            parsed.error_description
        );
        match parsed.error.as_str() {
            "invalid_grant" => return SpotifyApiError::InvalidToken.into(),
            "temporarily_unavailable" | "server_error" => {
                return SpotifyApiError::Transport(parsed.error).into();
            }
            _ => {}
        }
    }

    let detail = extract_spotify_error_message(body);
    SpotifyApiError::Status {
        status,
        retry_after,
        detail,
    }
    .into()
}

fn parse_refresh_token_body(body: &str, fallback_refresh: Option<String>) -> Result<Token> {
    #[derive(Deserialize)]
    struct RefreshTokenResponse {
        access_token: String,
        #[serde(default)]
        expires_in: Option<u64>,
        #[serde(default)]
        refresh_token: Option<String>,
    }

    let parsed: RefreshTokenResponse =
        serde_json::from_str(body).context("could not parse Spotify token refresh response")?;
    Ok(Token {
        access_token: parsed.access_token,
        expires_at_unix: parsed
            .expires_in
            .map(|seconds| now_unix_secs().saturating_add(seconds)),
        refresh_token: parsed.refresh_token.or(fallback_refresh),
    })
}

fn resolve_api_url(path_or_url: &str) -> Result<String> {
    if path_or_url.starts_with(API_BASE_URL) {
        Ok(path_or_url.to_owned())
    } else if path_or_url.contains("://") {
        bail!("refusing to send Spotify credentials to unexpected URL: {path_or_url}")
    } else {
        Ok(format!(
            "{API_BASE_URL}{}",
            path_or_url.trim_start_matches('/')
        ))
    }
}

fn parse_retry_after(headers: &oauth2_reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|seconds| seconds.parse().ok())
        .map(Duration::from_secs)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Token {
    access_token: String,
    #[serde(default)]
    expires_at_unix: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
}

impl Token {
    fn from_oauth_response<T: TokenResponse>(
        response: &T,
        fallback_refresh: Option<String>,
    ) -> Self {
        let expires_at_unix = response
            .expires_in()
            .map(|duration| now_unix_secs().saturating_add(duration.as_secs()));
        Self {
            access_token: response.access_token().secret().to_owned(),
            expires_at_unix,
            refresh_token: response
                .refresh_token()
                .map(|token| token.secret().to_owned())
                .or(fallback_refresh),
        }
    }

    fn is_expired(&self) -> bool {
        self.is_expired_at(now_unix_secs())
    }

    fn is_expired_at(&self, now_unix: u64) -> bool {
        self.expires_at_unix.is_none_or(|expires_at| {
            now_unix.saturating_add(TOKEN_EXPIRY_MARGIN_SECS) >= expires_at
        })
    }
}

#[derive(Clone)]
pub struct Spotify {
    client_id: String,
    http: oauth2_reqwest::Client,
    oauth_http: oauth2_reqwest::Client,
    token: Arc<AsyncMutex<Option<Token>>>,
    refresh_lock: Arc<AsyncMutex<()>>,
    gate: Arc<RateLimitGate>,
}

impl Spotify {
    pub async fn from_client_id(client_id: &str, load_saved_token: bool) -> Result<Self> {
        let http = oauth2_reqwest::ClientBuilder::new()
            .timeout(API_REQUEST_TIMEOUT)
            .build()
            .context("could not build Spotify HTTP client")?;
        let oauth_http = oauth2_reqwest::ClientBuilder::new()
            .redirect(oauth2_reqwest::redirect::Policy::none())
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .build()
            .context("could not build Spotify OAuth HTTP client")?;
        let saved_token = if load_saved_token {
            credential_worker::run(TokenVault::load).await?
        } else {
            None
        };
        Ok(Self {
            client_id: client_id.to_owned(),
            http,
            oauth_http,
            token: Arc::new(AsyncMutex::new(saved_token)),
            refresh_lock: Arc::new(AsyncMutex::new(())),
            gate: Arc::new(RateLimitGate::default()),
        })
    }

    pub async fn is_authorized(&self) -> Result<bool> {
        Ok(self.token.lock().await.is_some())
    }

    pub async fn logout(&self) -> Result<()> {
        let _refresh_guard = self.refresh_lock.lock().await;
        *self.token.lock().await = None;
        credential_worker::run(TokenVault::delete).await
    }

    pub async fn authorize(&mut self, playback_authorization_url: Option<&str>) -> Result<()> {
        if self.is_authorized().await? {
            if let Some(url) = playback_authorization_url {
                open_in_browser(url)
                    .await
                    .context("could not open the Spotify playback authorization page")?;
            }
            return Ok(());
        }
        let listener = TcpListener::bind("127.0.0.1:8888")
            .await
            .context("could not listen for the Spotify authorization callback")?;
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        let oauth = oauth_client(&self.client_id)?;
        let (authorize_url, csrf_token) = oauth
            .authorize_url(CsrfToken::new_random)
            .add_scopes(SCOPES.iter().map(|scope| Scope::new((*scope).to_owned())))
            .set_pkce_challenge(pkce_challenge)
            .url();
        open_in_browser(authorize_url.as_str())
            .await
            .context("could not open the Spotify authorization page")?;

        let mut callback = receive_callback(&listener, "/callback")
            .await
            .context("could not receive the Spotify authorization callback")?;
        let parameter = |name| {
            callback
                .url()
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if let Some(error) = parameter("error") {
            bail!("Spotify authorization failed: {error}");
        }
        let state = parameter("state").context("Spotify callback omitted state")?;
        if state != csrf_token.secret().as_str() {
            bail!("Spotify callback state did not match");
        }
        let code = parameter("code").context("Spotify did not return an authorization code")?;

        let response = timeout(
            TOKEN_REQUEST_TIMEOUT,
            oauth
                .exchange_code(AuthorizationCode::new(code))
                .set_pkce_verifier(pkce_verifier)
                .request_async(&self.oauth_http),
        )
        .await
        .context("Spotify token request timed out")?
        .map_err(|error| anyhow!("could not exchange Spotify authorization code: {error}"))?;

        let token = Token::from_oauth_response(&response, None);
        let token_to_save = token.clone();
        {
            let _refresh_guard = self.refresh_lock.lock().await;
            credential_worker::run(move || TokenVault::save(&token_to_save)).await?;
            *self.token.lock().await = Some(token);
        }

        let body = success_page(OAuthStep::Library, playback_authorization_url);
        callback.respond_html(&body).await?;
        Ok(())
    }

    pub async fn search_tracks(&self, query: &str) -> Result<Vec<Track>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.gated(self.search_tracks_request(query)).await
    }

    async fn search_tracks_request(&self, query: &str) -> Result<Vec<Track>> {
        let response: SearchTracksResponse = self
            .api_get(
                "search",
                &[("q", query), ("type", "track"), ("limit", "10")],
            )
            .await?;
        response
            .tracks
            .items
            .into_iter()
            .flatten()
            .filter(|track| !track.is_local && track.id.is_some())
            .filter_map(|track| {
                convert_track(track)
                    .map(|track| track.is_displayable().then_some(track))
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()
    }

    pub async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.gated(async {
            let response: SearchPlaylistsResponse = self
                .api_get(
                    "search",
                    &[("q", query), ("type", "playlist"), ("limit", "10")],
                )
                .await?;
            Ok(response
                .playlists
                .items
                .into_iter()
                .flatten()
                .map(convert_playlist)
                .collect())
        })
        .await
    }

    pub async fn liked_tracks(&self) -> Result<Vec<Track>> {
        self.gated(async {
            let saved: Vec<SavedTrackObject> =
                self.paginate("me/tracks", &[("limit", "50")]).await?;
            saved
                .into_iter()
                .filter_map(|saved| convert_saved_track(saved).transpose())
                .collect::<Result<Vec<_>>>()
        })
        .await
    }

    /// First page of the liked collection plus Spotify's total, for change
    /// detection before committing to a full walk.
    pub async fn liked_tracks_head(&self) -> Result<(Vec<Track>, u32)> {
        self.gated(async {
            let limit = HEAD_PAGE_SIZE.to_string();
            let page: Page<SavedTrackObject> = self
                .api_get("me/tracks", &[("limit", &limit), ("offset", "0")])
                .await?;
            let total = page.total;
            let tracks = page
                .items
                .into_iter()
                .filter_map(|saved| convert_saved_track(saved).transpose())
                .collect::<Result<Vec<_>>>()?;
            Ok((tracks, total))
        })
        .await
    }

    pub async fn profile(&self) -> Result<UserProfile> {
        self.gated(async {
            let profile: UserProfileResponse = self.api_get("me", &[]).await?;
            Ok(UserProfile {
                display_name: profile.display_name.unwrap_or(profile.id).into(),
                artwork_url: profile.images.into_iter().next().map(|image| image.url),
            })
        })
        .await
    }

    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        self.gated(async {
            let items: Vec<PlaylistObject> =
                self.paginate("me/playlists", &[("limit", "50")]).await?;
            Ok(items.into_iter().map(convert_playlist).collect())
        })
        .await
    }

    /// First page of the playlist list plus Spotify's total, for change
    /// detection before committing to a full walk. Each playlist comes with
    /// its snapshot_id, which Spotify changes on every playlist edit, so
    /// in-playlist changes are visible without fetching any tracks.
    pub async fn playlists_head(&self) -> Result<(Vec<(Playlist, String)>, u32)> {
        self.gated(async {
            let limit = HEAD_PAGE_SIZE.to_string();
            let page: Page<PlaylistObject> = self
                .api_get("me/playlists", &[("limit", &limit), ("offset", "0")])
                .await?;
            let total = page.total;
            let playlists = page
                .items
                .into_iter()
                .map(|playlist| {
                    let snapshot = playlist.snapshot_id.clone();
                    (convert_playlist(playlist), snapshot)
                })
                .collect();
            Ok((playlists, total))
        })
        .await
    }

    pub async fn playlist_tracks(&self, source_id: &str) -> Result<Vec<Track>> {
        let playlist_id = validate_spotify_id(source_id, "playlist")?;
        let path = format!("playlists/{playlist_id}/items");
        self.gated(async {
            let items: Vec<PlaylistItemObject> = self.paginate(&path, &[("limit", "50")]).await?;
            items
                .into_iter()
                .filter_map(|item| convert_playlist_item(item).transpose())
                .collect::<Result<Vec<_>>>()
        })
        .await
        .map_err(playlist_tracks_error)
    }

    pub async fn artist(&self, source_id: &str) -> Result<(Artist, Vec<Track>, Vec<Album>)> {
        self.gated(self.artist_request(source_id)).await
    }

    async fn artist_request(&self, source_id: &str) -> Result<(Artist, Vec<Track>, Vec<Album>)> {
        let artist_id = validate_spotify_id(source_id, "artist")?;
        let artist: ArtistObject = self
            .api_get(&format!("artists/{artist_id}"), &[])
            .await
            .context("could not load Spotify artist metadata")?;
        let albums: Page<SimplifiedAlbumObject> = self
            .api_get(
                &format!("artists/{artist_id}/albums"),
                &[
                    ("include_groups", "album,single,compilation"),
                    // Spotify Development Mode rejects artist-album limits above 10.
                    ("limit", "10"),
                ],
            )
            .await
            .context("could not load Spotify artist albums")?;
        let mut artist = convert_artist(artist);
        let albums = albums
            .items
            .into_iter()
            .filter_map(convert_simplified_album)
            .collect::<Vec<_>>();
        if artist.artwork_url.is_none() {
            artist.artwork_url = albums.iter().find_map(|album| album.artwork_url.clone());
        }
        let query = format!("artist:\"{}\"", artist.name.replace('"', ""));
        let tracks = self
            .search_tracks_request(&query)
            .await?
            .into_iter()
            .filter(|track| {
                track
                    .artists
                    .iter()
                    .any(|candidate| candidate.source_id.as_deref() == Some(source_id))
            })
            .collect();
        Ok((artist, tracks, albums))
    }

    pub async fn album(&self, source_id: &str) -> Result<(Album, Vec<Track>)> {
        self.gated(self.album_request(source_id)).await
    }

    async fn album_request(&self, source_id: &str) -> Result<(Album, Vec<Track>)> {
        let album_id = validate_spotify_id(source_id, "album")?;
        let album: AlbumResponse = self.api_get(&format!("albums/{album_id}"), &[]).await?;
        let album_model = convert_album_response(&album);
        let album_ref = album_ref_from_response(&album);
        let tracks = self.collect_page(album.tracks).await?;
        let tracks = tracks
            .into_iter()
            .filter(|track| track.id.is_some())
            .filter_map(|track| {
                convert_simplified_track(track, album_ref.clone())
                    .map(|track| track.is_displayable().then_some(track))
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((album_model, tracks))
    }

    /// Resolves URIs one track at a time; Spotify removed the batch tracks
    /// endpoint in March 2026. Lookups overlap a few at a time and a missing
    /// track is skipped. A 429 trips the gate and returns what
    /// resolved so far: a radio that starts with 29 of 30 tracks beats none,
    /// and the favorites repair keeps its partial progress. Auth failure is
    /// fatal: nothing later can succeed.
    pub async fn resolve_track_uris(&self, uris: &[String]) -> Result<Vec<Track>> {
        self.resolve_tracks(uris, None).await
    }

    /// Like [`Self::resolve_track_uris`], but asks Spotify for the listener's own
    /// market so tracks that cannot play there are skipped. Spotify only
    /// reports playability when a market is given.
    pub async fn resolve_playable_track_uris(&self, uris: &[String]) -> Result<Vec<Track>> {
        self.resolve_tracks(uris, Some("from_token")).await
    }

    async fn resolve_tracks(&self, uris: &[String], market: Option<&str>) -> Result<Vec<Track>> {
        self.gated(async {
            let ids: Vec<&str> = uris
                .iter()
                .filter_map(|uri| track_id_from_uri(uri))
                .collect();
            let mut tracks = Vec::with_capacity(ids.len());
            let query: Vec<(&str, &str)> = market
                .map(|market| vec![("market", market)])
                .unwrap_or_default();
            'batches: for batch in ids.chunks(RESOLVE_CONCURRENCY) {
                let lookups = batch.iter().map(|id| {
                    let path = format!("tracks/{id}");
                    let query = &query;
                    async move { self.api_get::<TrackObject>(&path, query).await }
                });
                for result in futures::future::join_all(lookups).await {
                    let track = match result {
                        Ok(track) => track,
                        Err(error) => match classify_error(&error) {
                            ErrorKind::RateLimited { retry_after } => {
                                self.gate.trip(retry_after);
                                break 'batches;
                            }
                            ErrorKind::AuthExpired => return Err(error),
                            _ => continue,
                        },
                    };
                    if track.is_local || track.is_playable == Some(false) || track.id.is_none() {
                        continue;
                    }
                    let track = convert_track(track)?;
                    if track.is_displayable() {
                        tracks.push(track);
                    }
                }
            }
            Ok(tracks)
        })
        .await
    }

    async fn api_get<T: DeserializeOwned>(
        &self,
        path_or_url: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let access_token = self
            .token
            .lock()
            .await
            .as_ref()
            .map(|token| token.access_token.clone())
            .ok_or(NotAuthorized)?;
        let url = resolve_api_url(path_or_url)?;
        let mut request = self.http.get(&url).bearer_auth(access_token);
        if !query.is_empty() {
            request = request.query(query);
        }
        let response = request
            .send()
            .await
            .map_err(|error| SpotifyApiError::Transport(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(response.headers());
            let body = response.text().await.unwrap_or_default();
            let detail = extract_spotify_error_message(&body);
            return Err(SpotifyApiError::Status {
                status: status.as_u16(),
                retry_after,
                detail,
            }
            .into());
        }
        let body = response
            .text()
            .await
            .map_err(|error| SpotifyApiError::Transport(error.to_string()))?;
        serde_json::from_str(&body).context("could not parse Spotify API response")
    }

    async fn paginate<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>> {
        let first_page: Page<T> = self.api_get(path, query).await?;
        self.collect_page(first_page).await
    }

    async fn collect_page<T: DeserializeOwned>(&self, mut page: Page<T>) -> Result<Vec<T>> {
        let mut items = Vec::with_capacity(page.total as usize);
        items.append(&mut page.items);
        while let Some(next_url) = page.next.filter(|url| !url.is_empty()) {
            page = self.api_get(&next_url, &[]).await?;
            items.append(&mut page.items);
        }
        Ok(items)
    }

    /// Runs one Web API request behind the rate-limit gate: fail fast while
    /// a cooldown is open, trip it on a fresh 429, clear it on success. The
    /// token refresh runs inside the match, so its 429s trip the gate too.
    async fn gated<T>(&self, request: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        self.gate.check()?;
        let result = match self.refresh_if_needed().await {
            Ok(()) => request.await,
            Err(error) => Err(error),
        };
        match &result {
            Ok(_) => self.gate.reset(),
            Err(error) => {
                if let ErrorKind::RateLimited { retry_after } = classify_error(error) {
                    self.gate.trip(retry_after);
                }
            }
        }
        result
    }

    async fn refresh_if_needed(&self) -> Result<()> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let previous = self.token.lock().await.clone();
        let Some(previous) = previous else {
            return Err(NotAuthorized.into());
        };
        if !previous.is_expired() {
            return Ok(());
        }
        let Some(refresh_token) = previous.refresh_token.clone() else {
            return Err(SpotifyApiError::InvalidToken.into());
        };

        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", &refresh_token)
            .append_pair("client_id", &self.client_id)
            .finish();
        let response = timeout(
            TOKEN_REQUEST_TIMEOUT,
            self.oauth_http
                .post(TOKEN_URL)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form)
                .send(),
        )
        .await
        .context("Spotify token refresh timed out")?
        .map_err(|error| SpotifyApiError::Transport(error.to_string()))?;

        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        let body = response
            .text()
            .await
            .map_err(|error| SpotifyApiError::Transport(error.to_string()))?;
        if !status.is_success() {
            return Err(classify_refresh_status(status.as_u16(), retry_after, &body));
        }

        let refreshed = parse_refresh_token_body(&body, previous.refresh_token)?;
        let token_to_save = refreshed.clone();
        credential_worker::run(move || TokenVault::save(&token_to_save)).await?;
        *self.token.lock().await = Some(refreshed);
        Ok(())
    }
}

fn extract_spotify_error_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorEnvelope {
        error: ErrorBody,
    }
    #[derive(Deserialize)]
    struct ErrorBody {
        message: String,
    }

    serde_json::from_str::<ErrorEnvelope>(body)
        .map(|envelope| envelope.error.message)
        .unwrap_or_default()
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Page<T> {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: Vec<T>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    total: u32,
}

#[derive(Clone, Deserialize)]
struct ImageObject {
    url: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

#[derive(Clone, Deserialize)]
struct SimplifiedArtistObject {
    #[serde(default)]
    id: Option<String>,
    name: String,
}

#[derive(Deserialize)]
struct ArtistObject {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<ImageObject>,
}

#[derive(Deserialize)]
struct SimplifiedAlbumObject {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<SimplifiedArtistObject>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<ImageObject>,
}

#[derive(Deserialize)]
struct AlbumResponse {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<SimplifiedArtistObject>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<ImageObject>,
    tracks: Page<SimplifiedTrackObject>,
}

#[derive(Deserialize)]
struct SimplifiedTrackObject {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<SimplifiedArtistObject>,
    duration_ms: u64,
}

#[derive(Deserialize)]
struct TrackObject {
    #[serde(default)]
    id: Option<String>,
    name: String,
    album: SimplifiedAlbumObject,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<SimplifiedArtistObject>,
    duration_ms: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_local: bool,
    #[serde(default)]
    is_playable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    external_ids: HashMap<String, String>,
}

#[derive(Deserialize)]
struct SavedTrackObject {
    track: TrackObject,
}

#[derive(Deserialize)]
struct SearchTracksResponse {
    tracks: Page<Option<TrackObject>>,
}

#[derive(Deserialize)]
struct SearchPlaylistsResponse {
    playlists: Page<Option<PlaylistObject>>,
}

#[derive(Deserialize)]
struct UserProfileResponse {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<ImageObject>,
}

#[derive(Default, Deserialize)]
struct PlaylistOwner {
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Default, Deserialize)]
struct PlaylistItemsRef {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    total: u32,
}

#[derive(Deserialize)]
struct PlaylistObject {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    owner: PlaylistOwner,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    snapshot_id: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<ImageObject>,
    #[serde(default)]
    items: Option<PlaylistItemsRef>,
    #[serde(default)]
    tracks: Option<PlaylistItemsRef>,
}

#[derive(Deserialize)]
struct PlaylistItemObject {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_local: bool,
    #[serde(default)]
    item: Option<serde_json::Value>,
    #[serde(default)]
    track: Option<serde_json::Value>,
}

fn convert_saved_track(saved: SavedTrackObject) -> Result<Option<Track>> {
    if saved.track.is_local || saved.track.id.is_none() {
        return Ok(None);
    }
    convert_track(saved.track).map(|track| track.is_displayable().then_some(track))
}

fn convert_playlist_item(item: PlaylistItemObject) -> Result<Option<Track>> {
    if item.is_local {
        return Ok(None);
    }
    let Some(playable) = item.item.or(item.track) else {
        return Ok(None);
    };
    if playable.get("type").and_then(serde_json::Value::as_str) != Some("track") {
        return Ok(None);
    }
    let track: TrackObject =
        serde_json::from_value(playable).context("could not parse Spotify playlist track")?;
    if track.is_local || track.id.is_none() {
        return Ok(None);
    }
    convert_track(track).map(|track| track.is_displayable().then_some(track))
}

fn convert_track(track: TrackObject) -> Result<Track> {
    let source_id = track.id.context("Spotify track has no ID")?;
    let duration_ms =
        u32::try_from(track.duration_ms).context("Spotify returned an invalid track duration")?;
    let artists = track
        .artists
        .into_iter()
        .map(convert_artist_ref)
        .collect::<Vec<_>>();
    let album_ref = AlbumRef {
        name: track.album.name.into(),
        spotify_uri: track.album.id.as_deref().map(|id| spotify_uri("album", id)),
        source_id: track.album.id,
        artwork_url: artwork_url(&track.album.images),
    };
    Ok(Track {
        provider: Provider::Spotify,
        spotify_uri: Some(spotify_uri("track", &source_id)),
        source_id,
        isrc: track.external_ids.get("isrc").cloned(),
        title: track.name.into(),
        artist: joined_artist_names(&artists),
        artists,
        album: album_ref.name.clone(),
        album_ref: Some(album_ref),
        duration_ms,
        artwork_url: artwork_url(&track.album.images),
    })
}

fn convert_simplified_track(track: SimplifiedTrackObject, album: AlbumRef) -> Result<Track> {
    let source_id = track.id.context("Spotify track has no ID")?;
    let duration_ms =
        u32::try_from(track.duration_ms).context("Spotify returned an invalid track duration")?;
    let artists = track
        .artists
        .into_iter()
        .map(convert_artist_ref)
        .collect::<Vec<_>>();
    Ok(Track {
        provider: Provider::Spotify,
        spotify_uri: Some(spotify_uri("track", &source_id)),
        source_id,
        isrc: None,
        title: track.name.into(),
        artist: joined_artist_names(&artists),
        artists,
        album: album.name.clone(),
        album_ref: Some(album.clone()),
        duration_ms,
        artwork_url: album.artwork_url,
    })
}

fn joined_artist_names(artists: &[ArtistRef]) -> SharedString {
    artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
        .into()
}

fn convert_artist_ref(artist: SimplifiedArtistObject) -> ArtistRef {
    let spotify_uri = artist.id.as_deref().map(|id| spotify_uri("artist", id));
    ArtistRef {
        name: artist.name.into(),
        source_id: artist.id,
        spotify_uri,
    }
}

fn convert_artist(artist: ArtistObject) -> Artist {
    Artist {
        provider: Provider::Spotify,
        spotify_uri: Some(spotify_uri("artist", &artist.id)),
        source_id: artist.id,
        name: artist.name.into(),
        artwork_url: artwork_url(&artist.images),
    }
}

fn convert_simplified_album(album: SimplifiedAlbumObject) -> Option<Album> {
    let id = album.id?;
    Some(Album {
        provider: Provider::Spotify,
        spotify_uri: Some(spotify_uri("album", &id)),
        source_id: id,
        name: album.name.into(),
        artists: album.artists.into_iter().map(convert_artist_ref).collect(),
        release_date: album.release_date,
        artwork_url: artwork_url(&album.images),
        track_count: None,
    })
}

fn convert_album_response(album: &AlbumResponse) -> Album {
    Album {
        provider: Provider::Spotify,
        source_id: album.id.clone(),
        spotify_uri: Some(spotify_uri("album", &album.id)),
        name: SharedString::from(&album.name),
        artists: album
            .artists
            .iter()
            .cloned()
            .map(convert_artist_ref)
            .collect(),
        release_date: album.release_date.clone(),
        artwork_url: artwork_url(&album.images),
        track_count: Some(album.tracks.total),
    }
}

fn album_ref_from_response(album: &AlbumResponse) -> AlbumRef {
    AlbumRef {
        name: SharedString::from(&album.name),
        source_id: Some(album.id.clone()),
        spotify_uri: Some(spotify_uri("album", &album.id)),
        artwork_url: artwork_url(&album.images),
    }
}

fn artwork_url(images: &[ImageObject]) -> Option<String> {
    const TARGET_ARTWORK_SIZE: u32 = 300;

    let image_size = |image: &ImageObject| image.width.or(image.height);
    images
        .iter()
        .filter_map(|image| image_size(image).map(|size| (image, size)))
        .filter(|(_, size)| *size >= TARGET_ARTWORK_SIZE)
        .min_by_key(|(_, size)| *size)
        .map(|(image, _)| image)
        .or_else(|| {
            images
                .iter()
                .filter_map(|image| image_size(image).map(|size| (image, size)))
                .max_by_key(|(_, size)| *size)
                .map(|(image, _)| image)
        })
        .or_else(|| images.iter().find(|image| image_size(image).is_none()))
        .map(|image| image.url.clone())
}

fn convert_playlist(playlist: PlaylistObject) -> Playlist {
    let track_count = playlist.items.or(playlist.tracks).unwrap_or_default().total;
    Playlist {
        provider: Provider::Spotify,
        source_id: playlist.id,
        name: playlist.name.into(),
        owner: playlist
            .owner
            .display_name
            .map_or_else(|| SharedString::new_static("Spotify"), SharedString::from),
        track_count,
        artwork_url: artwork_url(&playlist.images),
    }
}

struct TokenVault;

impl TokenVault {
    fn entry() -> Result<Entry> {
        Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).map_err(Into::into)
    }

    fn load() -> Result<Option<Token>> {
        match Self::entry()?.get_password() {
            Ok(json) if json == LOGGED_OUT_CREDENTIAL => Ok(None),
            Ok(json) => Ok(Some(serde_json::from_str(&json)?)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(anyhow!(error)),
        }
    }

    fn save(token: &Token) -> Result<()> {
        let mut token = token.clone();
        if token.refresh_token.is_none() {
            token.refresh_token = Self::load()?.and_then(|token| token.refresh_token);
        }
        Self::entry()?
            .set_password(&serde_json::to_string(&token)?)
            .map_err(Into::into)
    }

    fn delete() -> Result<()> {
        match Self::entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(delete_error) => Self::entry()?
                .set_password(LOGGED_OUT_CREDENTIAL)
                .with_context(|| format!("could not invalidate credential after {delete_error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AlbumResponse, ClientIdSource, Duration, ErrorKind, ImageObject, NotAuthorized,
        PlaylistItemObject, PlaylistNotAccessible, PlaylistObject, RateLimitGate, SpotifyApiError,
        Token, album_ref_from_response, anyhow, artwork_url, classify_error,
        classify_refresh_status, convert_album_response, convert_playlist, convert_playlist_item,
        convert_simplified_track, extract_spotify_error_message, parse_refresh_token_body,
        playlist_tracks_error, resolve_api_url, resolve_configuration, track_id_from_uri,
        valid_client_id,
    };

    fn status_error(status: u16, retry_after: Option<u64>) -> anyhow::Error {
        SpotifyApiError::Status {
            status,
            retry_after: retry_after.map(Duration::from_secs),
            detail: String::new(),
        }
        .into()
    }

    #[test]
    fn rate_limited_carries_retry_after() {
        assert_eq!(
            classify_error(&status_error(429, Some(7))),
            ErrorKind::RateLimited {
                retry_after: Some(Duration::from_secs(7))
            }
        );
        assert_eq!(
            classify_error(&status_error(429, None)),
            ErrorKind::RateLimited { retry_after: None }
        );
    }

    #[test]
    fn auth_failures_classify_as_auth_expired() {
        assert_eq!(
            classify_error(&status_error(401, None)),
            ErrorKind::AuthExpired
        );
        assert_eq!(
            classify_error(&anyhow::Error::from(SpotifyApiError::InvalidToken)),
            ErrorKind::AuthExpired
        );
        // Context wrapping must not hide the classification.
        assert_eq!(
            classify_error(&anyhow::Error::new(NotAuthorized).context("loading library")),
            ErrorKind::AuthExpired
        );
    }

    #[test]
    fn server_failures_classify_as_transient() {
        assert_eq!(
            classify_error(&status_error(503, None)),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error(&anyhow::Error::from(SpotifyApiError::Transport(
                "connection reset".to_owned()
            ))),
            ErrorKind::Transient
        );
    }

    #[tokio::test]
    async fn timeouts_classify_as_transient() {
        let elapsed = tokio::time::timeout(Duration::from_millis(1), std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(
            classify_error(&anyhow::Error::new(elapsed).context("request timed out")),
            ErrorKind::Transient
        );
    }

    #[test]
    fn everything_else_classifies_as_other() {
        assert_eq!(classify_error(&anyhow!("boom")), ErrorKind::Other);
        assert_eq!(classify_error(&status_error(404, None)), ErrorKind::Other);
    }

    #[test]
    fn forbidden_playlist_explains_the_ownership_rule() {
        let error = playlist_tracks_error(status_error(403, None));

        assert!(error.downcast_ref::<PlaylistNotAccessible>().is_some());
        assert_eq!(
            format!("{error:#}"),
            "Spotify only lets this app open playlists you own or collaborate on"
        );
    }

    #[test]
    fn other_playlist_failures_keep_their_error() {
        let error = playlist_tracks_error(status_error(404, None));

        assert!(error.downcast_ref::<PlaylistNotAccessible>().is_none());
        assert_eq!(classify_error(&error), ErrorKind::Other);
    }

    #[test]
    fn gate_holds_requests_for_the_cooldown() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        assert!(gate.check_at(now).is_ok());

        gate.trip_at(Some(Duration::from_secs(5)), now, Duration::ZERO);
        let held = gate.check_at(now + Duration::from_secs(4)).unwrap_err();
        assert!(matches!(
            classify_error(&held),
            ErrorKind::RateLimited {
                retry_after: Some(_)
            }
        ));
        assert!(gate.check_at(now + Duration::from_secs(6)).is_ok());
    }

    #[test]
    fn gate_fallback_escalates_and_resets() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_ok());

        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_err());
        assert!(gate.check_at(now + Duration::from_secs(5)).is_ok());

        // A success after the cooldown has passed clears the strikes.
        gate.reset_at(now + Duration::from_secs(10));
        gate.trip_at(None, now, Duration::ZERO);
        assert!(gate.check_at(now + Duration::from_secs(3)).is_ok());
    }

    #[test]
    fn gate_success_during_cooldown_does_not_clear_it() {
        let gate = RateLimitGate::default();
        let now = std::time::Instant::now();
        gate.trip_at(Some(Duration::from_secs(30)), now, Duration::ZERO);
        // An in-flight request finishing Ok must not wipe the cooldown a
        // concurrent 429 just opened.
        gate.reset_at(now + Duration::from_secs(1));
        assert!(gate.check_at(now + Duration::from_secs(2)).is_err());
        assert!(gate.check_at(now + Duration::from_secs(31)).is_ok());
    }

    #[test]
    fn gate_fallback_is_capped() {
        assert_eq!(super::fallback_cooldown(1), Duration::from_secs(2));
        assert_eq!(super::fallback_cooldown(3), Duration::from_secs(8));
        assert_eq!(super::fallback_cooldown(100), Duration::from_secs(60));
    }

    fn image(size: Option<u32>, url: &str) -> ImageObject {
        ImageObject {
            height: size,
            width: size,
            url: url.to_owned(),
        }
    }

    #[test]
    fn environment_configuration_takes_precedence_over_saved_configuration() {
        let configuration = resolve_configuration(
            Some(" 0123456789abcdef0123456789abcdef "),
            Some("fedcba9876543210fedcba9876543210"),
        )
        .unwrap();

        assert_eq!(configuration.source, ClientIdSource::Environment);
        assert_eq!(configuration.client_id, "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn saved_configuration_is_used_when_environment_is_blank() {
        let configuration =
            resolve_configuration(Some("   "), Some("fedcba9876543210fedcba9876543210")).unwrap();

        assert_eq!(configuration.source, ClientIdSource::Saved);
    }

    #[test]
    fn client_id_validation_requires_32_hexadecimal_characters() {
        assert!(valid_client_id("0123456789abcdef0123456789ABCDEF"));
        assert!(valid_client_id(" 0123456789abcdef0123456789abcdef "));
        assert!(!valid_client_id("0527571"));
        assert!(!valid_client_id("z123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn chooses_artwork_closest_to_display_size() {
        let images = [
            image(Some(640), "large"),
            image(Some(64), "small"),
            image(Some(300), "target"),
        ];

        assert_eq!(artwork_url(&images).as_deref(), Some("target"));
    }

    #[test]
    fn falls_back_to_unknown_size_artwork() {
        assert_eq!(
            artwork_url(&[image(None, "unknown")]).as_deref(),
            Some("unknown")
        );
        assert_eq!(artwork_url(&[]), None);
    }

    #[test]
    fn prefers_the_largest_artwork_when_none_reaches_display_size() {
        let images = [image(Some(64), "small"), image(Some(200), "medium")];

        assert_eq!(artwork_url(&images).as_deref(), Some("medium"));
    }

    #[test]
    fn legacy_rspotify_token_deserializes_and_triggers_refresh() {
        let legacy_json = r#"{
            "access_token": "old-access",
            "expires_in": 3600,
            "expires_at": "2026-12-16T13:50:00Z",
            "refresh_token": "saved-refresh",
            "scope": "streaming user-library-read"
        }"#;

        let token: Token = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(token.access_token, "old-access");
        assert_eq!(token.refresh_token.as_deref(), Some("saved-refresh"));
        assert!(token.is_expired_at(1_700_000_000));
    }

    #[test]
    fn track_uri_extraction_rejects_malformed_uris() {
        assert_eq!(
            track_id_from_uri("spotify:track:9z8y7x6w5v4u3t2s1r0q9p"),
            Some("9z8y7x6w5v4u3t2s1r0q9p")
        );
        assert_eq!(track_id_from_uri("spotify:album:12345"), None);
        assert_eq!(track_id_from_uri("spotify:track:../me"), None);
        assert_eq!(track_id_from_uri("spotify:track:"), None);
    }

    #[test]
    fn album_response_parses_without_deprecated_genres_field() {
        let payload = r#"{
            "album_type": "album",
            "artists": [
                {
                    "id": "4a8K3n1X2b3c4d5e6f7g8h",
                    "name": "Joan Soriano"
                }
            ],
            "id": "1a2b3c4d5e6f7g8h9i0j1k",
            "images": [
                {"height": 640, "url": "https://i.scdn.co/image/large", "width": 640},
                {"height": 300, "url": "https://i.scdn.co/image/target", "width": 300}
            ],
            "name": "El Duque de la Bachata",
            "release_date": "2010-06-22",
            "tracks": {
                "items": [
                    {
                        "artists": [
                            {
                                "id": "4a8K3n1X2b3c4d5e6f7g8h",
                                "name": "Joan Soriano"
                            }
                        ],
                        "duration_ms": 215000,
                        "id": "9z8y7x6w5v4u3t2s1r0q9p",
                        "name": "Vocales de Amor"
                    }
                ],
                "next": null,
                "total": 1
            }
        }"#;

        let response: AlbumResponse = serde_json::from_str(payload).unwrap();
        let album = convert_album_response(&response);
        let album_ref = album_ref_from_response(&response);
        let track =
            convert_simplified_track(response.tracks.items.into_iter().next().unwrap(), album_ref)
                .unwrap();

        assert_eq!(album.name.as_ref(), "El Duque de la Bachata");
        assert_eq!(album.source_id, "1a2b3c4d5e6f7g8h9i0j1k");
        assert_eq!(album.release_date.as_deref(), Some("2010-06-22"));
        assert_eq!(
            album.artwork_url.as_deref(),
            Some("https://i.scdn.co/image/target")
        );
        assert_eq!(album.track_count, Some(1));
        assert_eq!(track.title.as_ref(), "Vocales de Amor");
        assert_eq!(track.artist.as_ref(), "Joan Soriano");
        assert_eq!(track.album.as_ref(), "El Duque de la Bachata");
    }

    #[test]
    fn playlist_accepts_both_items_and_legacy_tracks_fields() {
        let modern: PlaylistObject = serde_json::from_str(
            r#"{
                "id": "pl1",
                "name": "Modern",
                "owner": {"display_name": "Ada"},
                "snapshot_id": "snap-1",
                "images": null,
                "items": {"total": 12}
            }"#,
        )
        .unwrap();
        let legacy: PlaylistObject = serde_json::from_str(
            r#"{
                "id": "pl2",
                "name": "Legacy",
                "owner": {},
                "snapshot_id": "snap-2",
                "tracks": {"total": 4}
            }"#,
        )
        .unwrap();

        let modern = convert_playlist(modern);
        assert_eq!(modern.track_count, 12);
        assert_eq!(modern.owner.as_ref(), "Ada");
        assert_eq!(modern.artwork_url, None);

        let legacy = convert_playlist(legacy);
        assert_eq!(legacy.track_count, 4);
        assert_eq!(legacy.owner.as_ref(), "Spotify");
    }

    #[test]
    fn playlist_items_parse_tracks_and_skip_episodes_and_local_files() {
        let track_item: PlaylistItemObject = serde_json::from_str(
            r#"{
                "is_local": false,
                "item": {
                    "type": "track",
                    "id": "9z8y7x6w5v4u3t2s1r0q9p",
                    "name": "Vocales de Amor",
                    "duration_ms": 215000,
                    "album": {"id": "1a2b3c4d5e6f7g8h9i0j1k", "name": "El Duque"},
                    "artists": [{"id": "4a8K3n1X2b3c4d5e6f7g8h", "name": "Joan Soriano"}]
                }
            }"#,
        )
        .unwrap();
        let episode_item: PlaylistItemObject = serde_json::from_str(
            r#"{
                "is_local": false,
                "item": {"type": "episode", "id": "ep1", "name": "Episode 1"}
            }"#,
        )
        .unwrap();
        let local_item: PlaylistItemObject = serde_json::from_str(
            r#"{
                "is_local": true,
                "item": {"type": "track", "id": null, "name": "Local"}
            }"#,
        )
        .unwrap();

        assert_eq!(
            convert_playlist_item(track_item)
                .unwrap()
                .unwrap()
                .title
                .as_ref(),
            "Vocales de Amor"
        );
        assert!(convert_playlist_item(episode_item).unwrap().is_none());
        assert!(convert_playlist_item(local_item).unwrap().is_none());
    }

    #[test]
    fn token_expiry_respects_safety_margin() {
        let token = Token {
            access_token: "token".to_owned(),
            expires_at_unix: Some(1_000),
            refresh_token: None,
        };
        assert!(!token.is_expired_at(989));
        assert!(token.is_expired_at(990));
        assert!(token.is_expired_at(1_000));
    }

    #[test]
    fn refresh_status_preserves_rate_limits_and_oauth_error_kinds() {
        let rate_limited = classify_refresh_status(429, Some(Duration::from_secs(12)), "");
        assert_eq!(
            classify_error(&rate_limited),
            ErrorKind::RateLimited {
                retry_after: Some(Duration::from_secs(12))
            }
        );

        let revoked = classify_refresh_status(
            400,
            None,
            r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#,
        );
        assert_eq!(classify_error(&revoked), ErrorKind::AuthExpired);

        let transient = classify_refresh_status(
            503,
            None,
            r#"{"error":"temporarily_unavailable","error_description":"Try again"}"#,
        );
        assert_eq!(classify_error(&transient), ErrorKind::Transient);
    }

    #[test]
    fn parse_refresh_response_falls_back_to_previous_refresh_token() {
        let refreshed = parse_refresh_token_body(
            r#"{"access_token":"fresh","expires_in":3600}"#,
            Some("keep-me".to_owned()),
        )
        .unwrap();
        assert_eq!(refreshed.access_token, "fresh");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("keep-me"));
        assert!(refreshed.expires_at_unix.is_some());
    }

    #[test]
    fn api_url_resolution_rejects_external_and_plaintext_urls() {
        assert_eq!(
            resolve_api_url("albums/123").unwrap(),
            "https://api.spotify.com/v1/albums/123"
        );
        assert_eq!(
            resolve_api_url("https://api.spotify.com/v1/me/tracks?offset=50").unwrap(),
            "https://api.spotify.com/v1/me/tracks?offset=50"
        );
        assert!(resolve_api_url("http://api.spotify.com/v1/me").is_err());
        assert!(resolve_api_url("https://evil.example/v1/me").is_err());
    }

    #[test]
    fn extracts_spotify_error_message_from_json_envelope() {
        assert_eq!(
            extract_spotify_error_message(r#"{"error":{"status":403,"message":"Forbidden"}}"#),
            "Forbidden"
        );
        assert_eq!(extract_spotify_error_message("not json"), "");
    }
}
