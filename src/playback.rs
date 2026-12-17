use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use keyring::Entry;
use librespot::{
    core::{SpotifyUri, authentication::Credentials, config::SessionConfig, session::Session},
    playback::{
        config::{AudioFormat, PlayerConfig, VolumeCtrl},
        mixer::{self, Mixer, MixerConfig},
        player::{Player, PlayerEventChannel},
    },
};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, CsrfToken, EndpointNotSet, EndpointSet,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, RefreshToken, RequestTokenError, Scope,
    TokenResponse, TokenUrl,
    basic::{BasicClient, BasicRequestTokenError},
};
use tokio::net::TcpListener;

#[cfg(test)]
use librespot::playback::player::PlayerEvent;

use crate::{
    audio_output, credential_worker,
    oauth_callback::receive_callback,
    oauth_page::{OAuthStep, success_page},
};

const PLAYBACK_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
const PLAYBACK_REDIRECT_URI: &str = "http://127.0.0.1:8898/login";
const KEYCHAIN_SERVICE: &str = "dev.twoducks.cadence";
const KEYCHAIN_ACCOUNT: &str = "playback-refresh-token";
const LOGGED_OUT_CREDENTIAL: &str = "cadence-logged-out";
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

type PlaybackOAuthClient =
    BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

pub(crate) struct PlaybackAuthorization {
    url: String,
    csrf_token: CsrfToken,
    pkce_verifier: PkceCodeVerifier,
    listener: TcpListener,
    after_library: bool,
}

/// The saved playback credentials cannot start a session, so only a browser
/// sign-in can.
#[derive(Debug)]
pub(crate) struct PlaybackSignInRequired;

impl std::fmt::Display for PlaybackSignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Playback needs you to log in again")
    }
}

impl std::error::Error for PlaybackSignInRequired {}

/// Only Spotify's own refusal means the saved credentials are dead. A
/// request that never got an answer may work on the next attempt.
fn refresh_error<RequestError>(error: BasicRequestTokenError<RequestError>) -> anyhow::Error
where
    RequestError: std::error::Error + Send + Sync + 'static,
{
    match error {
        RequestTokenError::ServerResponse(response) => {
            log::warn!("playback: Spotify rejected the saved credentials: {response}");
            PlaybackSignInRequired.into()
        }
        error => anyhow!("could not refresh Spotify playback credentials: {error}"),
    }
}

async fn refresh_playback_token(refresh_token: String) -> Result<PlaybackOAuthToken> {
    let http_client = oauth2_reqwest::ClientBuilder::new()
        .redirect(oauth2_reqwest::redirect::Policy::none())
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .build()?;
    let response = playback_oauth_client()?
        .exchange_refresh_token(&RefreshToken::new(refresh_token.clone()))
        .request_async(&http_client)
        .await
        .map_err(refresh_error)?;
    log::info!("playback: access token refreshed");
    Ok(PlaybackOAuthToken {
        access_token: response.access_token().secret().to_owned(),
        refresh_token: response
            .refresh_token()
            .map_or(refresh_token, |token| token.secret().to_owned()),
    })
}

impl PlaybackAuthorization {
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    async fn authorize(self) -> Result<PlaybackOAuthToken> {
        let mut callback = receive_callback(&self.listener, "/login")
            .await
            .context("could not receive the Spotify playback callback")?;
        let parameter = |name| {
            callback
                .url()
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        if let Some(error) = parameter("error") {
            return Err(anyhow!("Spotify playback authorization failed: {error}"));
        }
        let state = parameter("state").context("Spotify playback callback omitted state")?;
        if state != self.csrf_token.secret().as_str() {
            return Err(anyhow!("Spotify playback callback state did not match"));
        }
        let code = parameter("code").context("Spotify playback callback omitted code")?;

        let http_client = oauth2_reqwest::ClientBuilder::new()
            .redirect(oauth2_reqwest::redirect::Policy::none())
            .build()?;
        let response = playback_oauth_client()?
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(self.pkce_verifier)
            .request_async(&http_client)
            .await
            .map_err(|error| anyhow!("could not exchange Spotify playback code: {error}"))?;
        let body = success_page(
            OAuthStep::Playback {
                after_library: self.after_library,
            },
            None,
        );
        callback
            .respond_html(&body)
            .await
            .context("could not write the Spotify playback callback response")?;
        Ok(PlaybackOAuthToken {
            access_token: response.access_token().secret().to_owned(),
            refresh_token: response
                .refresh_token()
                .map(|token| token.secret().to_owned())
                .unwrap_or_default(),
        })
    }
}

struct PlaybackOAuthToken {
    access_token: String,
    refresh_token: String,
}

#[derive(Clone)]
pub struct Playback {
    engine: Engine,
}

#[derive(Clone)]
enum Engine {
    Librespot {
        player: Arc<Player>,
        mixer: Arc<dyn Mixer>,
        session: Session,
    },
    #[cfg(test)]
    Fake(Arc<FakePlayer>),
}

impl Playback {
    /// `after_library` says whether the listener reaches this page from the
    /// library sign-in, which makes it the second of two steps.
    pub(crate) async fn prepare_authorization(
        after_library: bool,
    ) -> Result<PlaybackAuthorization> {
        let listener = TcpListener::bind("127.0.0.1:8898")
            .await
            .context("could not listen for the Spotify playback callback")?;
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, csrf_token) = playback_oauth_client()?
            .authorize_url(CsrfToken::new_random)
            .add_scope(Scope::new("streaming".to_owned()))
            .set_pkce_challenge(pkce_challenge)
            .url();
        Ok(PlaybackAuthorization {
            url: url.to_string(),
            csrf_token,
            pkce_verifier,
            listener,
            after_library,
        })
    }

    pub(crate) async fn connect(
        load_saved_token: bool,
        authorization: Option<PlaybackAuthorization>,
    ) -> Result<Self> {
        let saved_refresh_token = if load_saved_token {
            load_playback_refresh_token().await.context(
                "could not read playback credentials from Keychain; choose Always Allow when macOS asks",
            )?
        } else {
            None
        };
        log::info!("playback: credentials read from Keychain");
        let refreshed = match saved_refresh_token {
            Some(refresh_token) => refresh_playback_token(refresh_token).await,
            None => {
                log::warn!("playback: no saved credentials");
                Err(PlaybackSignInRequired.into())
            }
        };
        // Without a refreshed token or a prepared authorization nothing here
        // may open the browser, so the caller has to ask the listener to
        // sign in.
        let token = match (refreshed, authorization) {
            (Ok(token), _) => token,
            (Err(error), Some(authorization)) if error.is::<PlaybackSignInRequired>() => {
                authorization.authorize().await?
            }
            (Err(error), _) => return Err(error),
        };
        Self::connect_with_oauth_token(token).await
    }

    pub async fn reconnect() -> Result<Self> {
        let refresh_token = load_playback_refresh_token().await?.ok_or_else(|| {
            log::warn!("playback: no saved credentials to reconnect with");
            PlaybackSignInRequired
        })?;
        let token = refresh_playback_token(refresh_token).await?;
        persist_playback_refresh_token(token.refresh_token).await?;
        Self::connect_with_access_token(token.access_token).await
    }

    async fn connect_with_oauth_token(token: PlaybackOAuthToken) -> Result<Self> {
        let PlaybackOAuthToken {
            access_token,
            refresh_token,
        } = token;
        validate_refresh_token(&refresh_token)?;
        persist_playback_refresh_token(refresh_token).await?;
        Self::connect_with_access_token(access_token).await
    }

    async fn connect_with_access_token(access_token: String) -> Result<Self> {
        let session = Session::new(SessionConfig::default(), None);
        session
            .connect(Credentials::with_access_token(access_token), false)
            .await
            .context("librespot could not connect to Spotify")?;
        let mixer = mixer::find(None).context("no supported audio mixer is available")?(
            MixerConfig::default(),
        )?;
        let volume = mixer.get_soft_volume();
        let player_config = PlayerConfig {
            position_update_interval: Some(Duration::from_millis(250)),
            ..PlayerConfig::default()
        };
        let player = Player::new(player_config, session.clone(), volume, move || {
            audio_output::open(None, AudioFormat::F32)
        });
        Ok(Self {
            engine: Engine::Librespot {
                player,
                mixer,
                session,
            },
        })
    }

    /// A player that records commands instead of playing, and emits the
    /// events a test hands it.
    #[cfg(test)]
    pub(crate) fn fake() -> (Self, Arc<FakePlayer>) {
        let fake = Arc::new(FakePlayer::default());
        let playback = Self {
            engine: Engine::Fake(fake.clone()),
        };
        (playback, fake)
    }

    pub fn load(&self, spotify_uri: SpotifyUri, playing: bool, position_ms: u32) {
        match &self.engine {
            Engine::Librespot { player, .. } => player.load(spotify_uri, playing, position_ms),
            #[cfg(test)]
            Engine::Fake(fake) => fake.load(PlayerCall::Load {
                spotify_uri: spotify_uri.to_string(),
                playing,
                position_ms,
            }),
        }
    }

    pub fn play(&self) {
        match &self.engine {
            Engine::Librespot { player, .. } => player.play(),
            #[cfg(test)]
            Engine::Fake(fake) => fake.record(PlayerCall::Play),
        }
    }

    pub fn pause(&self) {
        match &self.engine {
            Engine::Librespot { player, .. } => player.pause(),
            #[cfg(test)]
            Engine::Fake(fake) => fake.record(PlayerCall::Pause),
        }
    }

    pub fn seek(&self, position_ms: u32) {
        match &self.engine {
            Engine::Librespot { player, .. } => player.seek(position_ms),
            #[cfg(test)]
            Engine::Fake(fake) => fake.record(PlayerCall::Seek(position_ms)),
        }
    }

    pub fn set_volume(&self, volume: f32) {
        match &self.engine {
            Engine::Librespot { mixer, .. } => {
                mixer.set_volume((volume.clamp(0., 1.) * f32::from(VolumeCtrl::MAX_VOLUME)) as u16)
            }
            #[cfg(test)]
            Engine::Fake(_) => {}
        }
    }

    pub fn stop(&self) {
        match &self.engine {
            Engine::Librespot { player, .. } => player.stop(),
            #[cfg(test)]
            Engine::Fake(fake) => fake.record(PlayerCall::Stop),
        }
    }

    pub fn events(&self) -> PlayerEventChannel {
        match &self.engine {
            Engine::Librespot { player, .. } => player.get_player_event_channel(),
            #[cfg(test)]
            Engine::Fake(fake) => fake.subscribe(),
        }
    }

    pub fn is_connected(&self) -> bool {
        match &self.engine {
            Engine::Librespot { session, .. } => !session.is_invalid(),
            #[cfg(test)]
            Engine::Fake(_) => true,
        }
    }

    pub async fn radio_track_uris(&self, seed_uri: &str) -> Result<Vec<String>> {
        let session = match &self.engine {
            Engine::Librespot { session, .. } => session,
            #[cfg(test)]
            Engine::Fake(_) => return Err(anyhow!("a fake player has no track radio")),
        };
        let seed = SpotifyUri::from_uri(seed_uri).context("invalid radio seed track URI")?;
        let response = session
            .spclient()
            .get_apollo_station("tracks", &seed.to_uri()?, Some(30), Vec::new(), true)
            .await
            .context("Spotify track radio endpoint failed")?;
        extract_track_uris(&response).context("Spotify track radio returned invalid JSON")
    }
}

/// A command a [`Playback::fake`] received.
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PlayerCall {
    Load {
        spotify_uri: String,
        playing: bool,
        position_ms: u32,
    },
    Play,
    Pause,
    Seek(u32),
    Stop,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakePlayer {
    calls: std::sync::Mutex<Vec<PlayerCall>>,
    play_request_id: std::sync::atomic::AtomicU64,
    subscribers: std::sync::Mutex<Vec<tokio::sync::mpsc::UnboundedSender<PlayerEvent>>>,
}

#[cfg(test)]
impl FakePlayer {
    /// Delivers `event` to every observer, the way librespot reports it.
    pub(crate) fn emit(&self, event: PlayerEvent) {
        for subscriber in self.subscribers.lock().unwrap().iter() {
            let _ = subscriber.send(event.clone());
        }
    }

    /// The request librespot would tag the latest load's events with.
    pub(crate) fn play_request_id(&self) -> u64 {
        self.play_request_id
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The commands received since the last call.
    pub(crate) fn take_calls(&self) -> Vec<PlayerCall> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }

    fn record(&self, call: PlayerCall) {
        self.calls.lock().unwrap().push(call);
    }

    /// Announces the load the way librespot does before acting on it.
    fn load(&self, call: PlayerCall) {
        self.record(call);
        let play_request_id = self
            .play_request_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.emit(PlayerEvent::PlayRequestIdChanged { play_request_id });
    }

    fn subscribe(&self) -> PlayerEventChannel {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.subscribers.lock().unwrap().push(sender);
        receiver
    }
}

fn playback_oauth_client() -> Result<PlaybackOAuthClient> {
    Ok(
        BasicClient::new(ClientId::new(PLAYBACK_CLIENT_ID.to_owned()))
            .set_auth_uri(AuthUrl::new(
                "https://accounts.spotify.com/authorize".to_owned(),
            )?)
            .set_token_uri(TokenUrl::new(
                "https://accounts.spotify.com/api/token".to_owned(),
            )?)
            .set_redirect_uri(RedirectUrl::new(PLAYBACK_REDIRECT_URI.to_owned())?),
    )
}

fn extract_track_uris(json: &[u8]) -> serde_json::Result<Vec<String>> {
    fn visit(value: &serde_json::Value, seen: &mut HashSet<String>, uris: &mut Vec<String>) {
        match value {
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(value, seen, uris);
                }
            }
            serde_json::Value::Object(values) => {
                for value in values.values() {
                    visit(value, seen, uris);
                }
            }
            serde_json::Value::String(value) => {
                let mut rest = value.as_str();
                while let Some(offset) = rest.find("spotify:track:") {
                    let candidate = &rest[offset..];
                    let id = candidate["spotify:track:".len()..]
                        .chars()
                        .take_while(char::is_ascii_alphanumeric)
                        .collect::<String>();
                    if id.len() == 22 {
                        let uri = format!("spotify:track:{id}");
                        if seen.insert(uri.clone()) {
                            uris.push(uri);
                        }
                    }
                    rest = &candidate["spotify:track:".len()..];
                }
            }
            _ => {}
        }
    }

    let value = serde_json::from_slice(json)?;
    let mut seen = HashSet::new();
    let mut uris = Vec::new();
    visit(&value, &mut seen, &mut uris);
    Ok(uris)
}

fn playback_token_entry() -> Result<Entry> {
    Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT).map_err(Into::into)
}

fn playback_refresh_token() -> Result<Option<String>> {
    match playback_token_entry()?.get_password() {
        Ok(token) if token == LOGGED_OUT_CREDENTIAL => Ok(None),
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(anyhow!(error)),
    }
}

fn save_playback_refresh_token(refresh_token: &str) -> Result<()> {
    let refresh_token = validate_refresh_token(refresh_token)?;
    playback_token_entry()?
        .set_password(refresh_token)
        .map_err(Into::into)
}

async fn load_playback_refresh_token() -> Result<Option<String>> {
    credential_worker::run(playback_refresh_token).await
}

async fn persist_playback_refresh_token(refresh_token: String) -> Result<()> {
    credential_worker::run(move || save_playback_refresh_token(&refresh_token)).await
}

fn validate_refresh_token(refresh_token: &str) -> Result<&str> {
    if refresh_token.is_empty() {
        Err(anyhow!("Spotify returned an empty playback refresh token"))
    } else {
        Ok(refresh_token)
    }
}

pub async fn delete_playback_refresh_token() -> Result<()> {
    credential_worker::run(|| match playback_token_entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(delete_error) => playback_token_entry()?
            .set_password(LOGGED_OUT_CREDENTIAL)
            .with_context(|| format!("could not invalidate credential after {delete_error}")),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        Playback, PlaybackSignInRequired, extract_track_uris, refresh_error, validate_refresh_token,
    };
    use oauth2::basic::{BasicErrorResponse, BasicErrorResponseType};
    use oauth2::{RequestTokenError, StandardErrorResponse};

    #[test]
    fn a_refresh_spotify_rejects_requires_sign_in() {
        let invalid_grant: BasicErrorResponse =
            StandardErrorResponse::new(BasicErrorResponseType::InvalidGrant, None, None);
        let rejected = RequestTokenError::<std::io::Error, _>::ServerResponse(invalid_grant);

        assert!(refresh_error(rejected).is::<PlaybackSignInRequired>());
    }

    #[test]
    fn a_refresh_that_got_no_answer_does_not_require_sign_in() {
        let offline = RequestTokenError::Request(std::io::Error::other("network is down"));
        let unreadable = RequestTokenError::<std::io::Error, _>::Other("empty reply".to_owned());

        assert!(!refresh_error(offline).is::<PlaybackSignInRequired>());
        assert!(!refresh_error(unreadable).is::<PlaybackSignInRequired>());
    }

    #[test]
    fn empty_refresh_tokens_are_rejected() {
        assert!(validate_refresh_token("").is_err());
        assert_eq!(
            validate_refresh_token("refresh-token").unwrap(),
            "refresh-token"
        );
    }

    #[tokio::test]
    async fn prepared_authorization_has_pkce_state_and_expected_redirect() {
        let authorization = Playback::prepare_authorization(false).await.unwrap();
        let url = url::Url::parse(authorization.url()).unwrap();
        let parameters = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(url.host_str(), Some("accounts.spotify.com"));
        assert_eq!(parameters.get("scope").unwrap(), "streaming");
        assert_eq!(parameters.get("code_challenge_method").unwrap(), "S256");
        assert!(parameters.contains_key("code_challenge"));
        assert!(parameters.contains_key("state"));
    }

    #[test]
    fn extracts_unique_track_uris_from_nested_radio_json() {
        let json = br#"{
            "items":[
                {"uri":"spotify:track:0123456789ABCDEFGHIJKL"},
                {"metadata":{"context":"before spotify:track:abcdefghijklmnopqrstuv after"}},
                {"uri":"spotify:track:0123456789ABCDEFGHIJKL"},
                {"uri":"spotify:album:0123456789ABCDEFGHIJKL"},
                {"uri":"spotify:track:short"}
            ]
        }"#;

        assert_eq!(
            extract_track_uris(json).unwrap(),
            vec![
                "spotify:track:0123456789ABCDEFGHIJKL",
                "spotify:track:abcdefghijklmnopqrstuv"
            ]
        );
    }
}
