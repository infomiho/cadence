use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender as StdSender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use librespot::{core::SpotifyUri, playback::player::PlayerEvent};
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender};

use crate::{
    model::{Album, Artist, CachedLibrary, LibraryFingerprint, Playlist, Track, UserProfile},
    playback::{
        Playback, PlaybackAuthorization, PlaybackSignInRequired, delete_playback_refresh_token,
    },
    spotify::{
        ClientIdSource, Spotify, SpotifyConfiguration, open_in_browser, resolve_configuration,
        valid_client_id,
    },
    storage::{PlaybackSnapshot, Store},
};

const CATALOG_TIMEOUT_SECONDS: u64 = 30;
const LIBRARY_TIMEOUT_SECONDS: u64 = 60;
const COMMAND_CAPACITY: usize = 256;
const CONTROL_CAPACITY: usize = 8;
/// A stop this close to the track's length is the track finishing.
const FINISH_TOLERANCE_MS: u32 = 5_000;
/// Waits before each attempt to resume an interrupted track.
const RESUME_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// Playback this far past the resume point means the track recovered.
const RECOVERED_PROGRESS_MS: u32 = 5_000;
const TRACK_STALLED: &str = "Playback stopped and could not be resumed. Press Play to try again.";
const TRACK_UNPLAYABLE: &str = "Spotify cannot play this track";

struct AuthorizationSuccess {
    playback: Option<PlaybackConnectionRequest>,
}

struct PlaybackConnectionRequest {
    load_saved_token: bool,
    authorization: Option<PlaybackAuthorization>,
}

#[derive(Clone)]
struct BlockingStore {
    jobs: std::sync::mpsc::Sender<StoreJob>,
}

type StoreJob = Box<dyn FnOnce(&mut Store) + Send>;
type RadioTask = tokio::task::JoinHandle<(u64, Result<Vec<Track>>)>;

impl BlockingStore {
    async fn open_default() -> Result<Self> {
        let (jobs, receiver) = std::sync::mpsc::channel::<StoreJob>();
        let (initialized, initialization) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("cadence-storage".to_owned())
            .spawn(move || {
                let mut store = match Store::open_default() {
                    Ok(store) => store,
                    Err(error) => {
                        let _ = initialized.send(Err(error.to_string()));
                        return;
                    }
                };
                let _ = initialized.send(Ok(()));
                while let Ok(job) = receiver.recv() {
                    job(&mut store);
                }
            })
            .context("could not start storage worker")?;
        initialization
            .await
            .context("storage worker stopped during initialization")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self { jobs })
    }

    #[cfg(test)]
    fn from_store(mut store: Store) -> Self {
        let (jobs, receiver) = std::sync::mpsc::channel::<StoreJob>();
        std::thread::spawn(move || {
            while let Ok(job) = receiver.recv() {
                job(&mut store);
            }
        });
        Self { jobs }
    }

    async fn call<T>(
        &self,
        operation: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Box::new(move |store| {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(store)))
                        .map_err(|_| anyhow!("storage operation panicked"))
                        .and_then(|result| result);
                let _ = sender.send(result);
            }))
            .map_err(|_| anyhow!("storage worker is unavailable"))?;
        receiver
            .await
            .context("storage operation did not complete")?
    }

    async fn playback_state(&self) -> Result<Option<PlaybackSnapshot>> {
        self.call(|store| store.playback_state()).await
    }

    async fn local_state(&self) -> Result<(Vec<Track>, Vec<Playlist>, Vec<Track>)> {
        self.call(|store| {
            Ok((
                store.favorites()?,
                store.pinned_playlists()?,
                store.recent_tracks(100)?,
            ))
        })
        .await
    }

    async fn cached_library(&self) -> Result<CachedLibrary> {
        self.call(|store| store.cached_library()).await
    }

    async fn favorites(&self) -> Result<Vec<Track>> {
        self.call(|store| store.favorites()).await
    }

    async fn remove_spotify_client_id(&self) -> Result<()> {
        self.call(|store| store.remove_spotify_client_id()).await
    }

    async fn configure_spotify(&self, client_id: String) -> Result<()> {
        self.call(move |store| store.configure_spotify(&client_id))
            .await
    }

    async fn reset_spotify_configuration(&self) -> Result<()> {
        self.call(|store| store.reset_spotify_configuration()).await
    }

    async fn set_oauth_credentials_invalidated(&self, invalidated: bool) -> Result<()> {
        self.call(move |store| store.set_spotify_oauth_credentials_invalidated(invalidated))
            .await
    }

    async fn set_playback_credentials_invalidated(&self, invalidated: bool) -> Result<()> {
        self.call(move |store| store.set_spotify_playback_credentials_invalidated(invalidated))
            .await
    }

    async fn clear_library_cache(&self) -> Result<()> {
        self.call(|store| store.clear_library_cache()).await
    }

    async fn replace_library_cache_if_current(
        &self,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
        fingerprint: LibraryFingerprint,
        current_generation: Arc<AtomicU64>,
        generation: u64,
    ) -> Result<Option<(Vec<Track>, Vec<Playlist>)>> {
        self.call(move |store| {
            if current_generation.load(Ordering::Acquire) != generation {
                return Ok(None);
            }
            store.replace_library_cache(&liked_tracks, &playlists, Some(&fingerprint))?;
            Ok(Some((liked_tracks, playlists)))
        })
        .await
    }

    async fn clear_playback_state(&self) -> Result<()> {
        self.call(|store| store.clear_playback_state()).await
    }

    async fn set_playback_state(
        &self,
        tracks: Vec<Track>,
        index: usize,
        position_ms: u32,
    ) -> Result<()> {
        self.call(move |store| store.set_playback_state(&tracks, index, position_ms))
            .await
    }

    async fn update_playback_position(&self, position_ms: u32) -> Result<()> {
        self.call(move |store| store.update_playback_position(position_ms))
            .await
    }

    async fn set_favorite(&self, track: Track, favorite: bool) -> Result<()> {
        self.call(move |store| store.set_favorite(&track, favorite))
            .await
    }

    async fn set_playlist_pinned(&self, playlist: Playlist, pinned: bool) -> Result<()> {
        self.call(move |store| store.set_playlist_pinned(&playlist, pinned))
            .await
    }

    async fn add_history(&self, track: Track) -> Result<()> {
        self.call(move |store| store.add_history(&track)).await
    }
}

/// Where a catalog request sends its answer. Dropping the receiving half
/// cancels the request: the reply simply goes nowhere.
pub type Reply<T> = tokio::sync::oneshot::Sender<Result<T>>;

/// Tracks and playlists, as returned by both search and a library load.
pub type TrackAndPlaylistResults = (Vec<Track>, Vec<Playlist>);

/// A library reload's answer: fresh contents, or proof nothing changed for
/// the price of the two head requests.
#[derive(Debug)]
pub enum LibraryReload {
    Unchanged,
    Fresh(TrackAndPlaylistResults),
}

impl LibraryFingerprint {
    fn new(liked: &(Vec<Track>, u32), playlists: &(Vec<(Playlist, String)>, u32)) -> Self {
        Self {
            liked_head: liked
                .0
                .iter()
                .map(|track| track.source_id.clone())
                .collect(),
            liked_total: liked.1,
            playlist_head: playlists
                .0
                .iter()
                .map(|(playlist, snapshot)| {
                    (
                        playlist.source_id.clone(),
                        playlist.name.to_string(),
                        snapshot.clone(),
                    )
                })
                .collect(),
            playlist_total: playlists.1,
        }
    }
}

type SharedFingerprint = Arc<std::sync::Mutex<Option<LibraryFingerprint>>>;

fn commit_fingerprint(fingerprint: &SharedFingerprint, value: LibraryFingerprint) {
    set_fingerprint(fingerprint, Some(value));
}

fn set_fingerprint(fingerprint: &SharedFingerprint, value: Option<LibraryFingerprint>) {
    *fingerprint.lock().expect("library fingerprint lock") = value;
}
pub type ArtistDetails = (Artist, Vec<Track>, Vec<Album>);
pub type AlbumDetails = (Album, Vec<Track>);

#[derive(Debug)]
pub enum BackendCommand {
    Authenticate {
        generation: u64,
    },
    Logout {
        generation: u64,
    },
    /// Runs the playback browser sign-in for the account already signed in.
    SignInToPlayback,
    ConfigureSpotify {
        generation: u64,
        client_id: String,
    },
    ResetSpotifyConfiguration {
        generation: u64,
    },
    ReloadLibrary {
        respond: Reply<LibraryReload>,
    },
    SearchCatalog {
        query: String,
        respond: Reply<TrackAndPlaylistResults>,
    },
    LoadPlaylist {
        playlist: Playlist,
        respond: Reply<Vec<Track>>,
    },
    LoadArtist {
        source_id: String,
        respond: Reply<ArtistDetails>,
    },
    LoadAlbum {
        source_id: String,
        respond: Reply<AlbumDetails>,
    },
    StartRadio {
        request_id: u64,
        seed: Track,
    },
    PlayContext {
        tracks: Vec<Track>,
        index: usize,
    },
    PlayNext(Track),
    AppendToQueue(Track),
    /// The track started playing, so it belongs in the listening history.
    MarkPlayed(Track),
    RestorePlayback {
        position_ms: u32,
        playing: bool,
    },
    SetFavorite {
        track: Track,
        favorite: bool,
    },
    SetPlaylistPinned {
        playlist: Playlist,
        pinned: bool,
    },
    Resume,
    Pause,
    Next,
    Previous,
    Seek(u32),
    SavePlaybackPosition {
        spotify_uri: String,
        position_ms: u32,
    },
    SetVolume(f32),
    Shutdown {
        acknowledged: StdSender<()>,
    },
}

#[derive(Debug)]
pub enum BackendEvent {
    SetupRequired,
    SpotifyConfigured {
        generation: u64,
        client_id: String,
        source: ClientIdSource,
    },
    SpotifyConfigurationFailed {
        generation: u64,
        error: String,
    },
    SpotifyConfigurationResetFailed(String),
    AuthorizationRequired,
    LoggedOut,
    CatalogReady {
        generation: u64,
    },
    PlaybackReady,
    PlaybackReconnecting,
    PlaybackReconnected,
    PlaybackRestored {
        position_ms: u32,
        playing: bool,
    },
    PlaybackSettled,
    /// Nothing is left to play. The last track stays current, parked at
    /// `position_ms`.
    QueueEnded {
        position_ms: u32,
    },
    LibraryLoaded {
        generation: u64,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
    },
    ProfileLoaded {
        generation: u64,
        profile: UserProfile,
    },
    /// The library as the last launch left it, served before Spotify answers.
    CachedLibrary {
        generation: u64,
        liked_tracks: Vec<Track>,
        playlists: Vec<Playlist>,
    },
    /// The boot revalidation matched the cached library; nothing to replace.
    LibraryUnchanged {
        generation: u64,
    },
    LocalStateLoaded {
        favorites: Vec<Track>,
        pinned_playlists: Vec<Playlist>,
        recently_played: Vec<Track>,
    },
    Playing {
        spotify_uri: String,
    },
    Loading {
        spotify_uri: String,
    },
    Paused {
        spotify_uri: String,
    },
    EndOfTrack {
        spotify_uri: String,
    },
    PositionChanged {
        spotify_uri: String,
        position_ms: u32,
    },
    PlaybackContext {
        current: Track,
        next: Vec<Track>,
    },
    PlaybackSnapshotLoaded {
        current: Track,
        next: Vec<Track>,
        position_ms: u32,
    },
    AuthorizationFailed(String),
    CatalogFailed {
        generation: u64,
        error: String,
    },
    PlaybackFailed(String),
    /// The saved playback credentials no longer work. The account stays
    /// signed in; only playback waits for `SignInToPlayback`.
    PlaybackSignInRequired,
    TrackFailed {
        spotify_uri: String,
        error: String,
    },
    /// The track stopped short of its end. The backend resumes it at
    /// `position_ms` unless the listener acts first.
    TrackInterrupted {
        spotify_uri: String,
        position_ms: u32,
    },
    RadioFailed {
        request_id: u64,
        error: String,
    },
    RadioStarted {
        request_id: u64,
    },
    RadioCancelled {
        request_id: u64,
    },
    FatalError(String),
    Error(String),
}

struct Senders {
    commands: Sender<BackendCommand>,
    controls: Sender<BackendCommand>,
    volume: tokio::sync::watch::Sender<f32>,
}

/// The sending half of the backend. Holders keep it for the life of the process:
/// restarting the worker redirects the senders in place, so a handle taken
/// before a restart still reaches the worker running after it.
#[derive(Clone)]
pub struct BackendHandle {
    senders: Arc<std::sync::Mutex<Senders>>,
}

impl BackendHandle {
    pub fn send(&self, command: BackendCommand) -> bool {
        let senders = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        send_command(
            &senders.commands,
            &senders.controls,
            &senders.volume,
            command,
        )
    }

    fn redirect(&self, senders: Senders) {
        *self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = senders;
    }
}

/// Owns the backend worker thread. Dropping this stops playback, so it is held
/// by a process-wide service rather than by a window.
pub struct Backend {
    handle: BackendHandle,
    /// This worker's own command channel, kept separate from `handle` because a
    /// restart redirects the handle at the replacement worker. Shutting down
    /// through the handle would stop the new worker instead of this one.
    commands: Sender<BackendCommand>,
    shutdown: tokio::sync::watch::Sender<bool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Backend {
    #[cfg(test)]
    pub(crate) fn isolated() -> (
        Self,
        tokio::sync::mpsc::Receiver<BackendCommand>,
        tokio::sync::watch::Receiver<f32>,
    ) {
        let (commands, receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let (volume, volume_receiver) = tokio::sync::watch::channel(0.72);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let handle = BackendHandle {
            senders: Arc::new(std::sync::Mutex::new(Senders {
                commands: commands.clone(),
                controls: commands.clone(),
                volume,
            })),
        };
        (
            Self {
                handle,
                commands,
                shutdown,
                thread: None,
            },
            receiver,
            volume_receiver,
        )
    }

    pub fn start() -> (Self, UnboundedReceiver<BackendEvent>) {
        let (senders, shutdown, thread, events) = Self::spawn_worker();
        let commands = senders.commands.clone();
        (
            Self {
                handle: BackendHandle {
                    senders: Arc::new(std::sync::Mutex::new(senders)),
                },
                commands,
                shutdown,
                thread: Some(thread),
            },
            events,
        )
    }

    /// Starts a replacement worker and points `handle`, and every clone of it
    /// already handed out, at the new one.
    pub fn restart(handle: &BackendHandle) -> (Self, UnboundedReceiver<BackendEvent>) {
        let (senders, shutdown, thread, events) = Self::spawn_worker();
        let commands = senders.commands.clone();
        handle.redirect(senders);
        (
            Self {
                handle: handle.clone(),
                commands,
                shutdown,
                thread: Some(thread),
            },
            events,
        )
    }

    fn spawn_worker() -> (
        Senders,
        tokio::sync::watch::Sender<bool>,
        thread::JoinHandle<()>,
        UnboundedReceiver<BackendEvent>,
    ) {
        let (commands, command_receiver) = tokio::sync::mpsc::channel(COMMAND_CAPACITY);
        let (controls, control_receiver) = tokio::sync::mpsc::channel(CONTROL_CAPACITY);
        let (event_sender, events) = tokio::sync::mpsc::unbounded_channel();
        let (volume, volume_receiver) = tokio::sync::watch::channel(0.72);
        let (shutdown, shutdown_receiver) = tokio::sync::watch::channel(false);
        let thread = thread::Builder::new()
            .name("cadence-backend".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Runtime::new().expect("could not start Tokio");
                let acknowledged = runtime.block_on(run(
                    command_receiver,
                    control_receiver,
                    event_sender,
                    volume_receiver,
                    shutdown_receiver,
                ));
                runtime.shutdown_timeout(Duration::from_secs(1));
                if let Some(acknowledged) = acknowledged {
                    let _ = acknowledged.send(());
                }
            })
            .expect("could not start the Cadence backend");
        (
            Senders {
                commands,
                controls,
                volume,
            },
            shutdown,
            thread,
            events,
        )
    }

    pub fn handle(&self) -> BackendHandle {
        self.handle.clone()
    }
}

fn send_command(
    commands: &Sender<BackendCommand>,
    controls: &Sender<BackendCommand>,
    volume_sender: &tokio::sync::watch::Sender<f32>,
    command: BackendCommand,
) -> bool {
    if matches!(
        &command,
        BackendCommand::Authenticate { .. } | BackendCommand::Logout { .. }
    ) {
        return controls.try_send(command).is_ok();
    }
    match command {
        BackendCommand::SetVolume(volume) => volume_sender.send(volume).is_ok(),
        command => commands.try_send(command).is_ok(),
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        let (acknowledged, acknowledgment) = mpsc::channel();
        let _ = self.shutdown.send(true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut command = BackendCommand::Shutdown { acknowledged };
        let sent = loop {
            match self.commands.try_send(command) {
                Ok(()) => break true,
                Err(tokio::sync::mpsc::error::TrySendError::Full(returned))
                    if Instant::now() < deadline =>
                {
                    command = returned;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break false,
            }
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let stopped = sent && acknowledgment.recv_timeout(remaining).is_ok();
        if stopped && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Everything `run` needs once Spotify is usable.
struct Startup {
    store: BlockingStore,
    spotify: Spotify,
    configuration: Option<SpotifyConfiguration>,
    playback_snapshot: Option<PlaybackSnapshot>,
    playback_credentials_invalidated: bool,
}

/// The error carries the shutdown acknowledgment when the app quit before
/// setup finished, so the caller can hand it back to whoever asked to stop.
async fn start(
    commands: &mut Receiver<BackendCommand>,
    events: &UnboundedSender<BackendEvent>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Startup, Option<StdSender<()>>> {
    let store = match BlockingStore::open_default().await {
        Ok(store) => store,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    log::info!("startup: store opened");
    send_local_state(&store, events).await;
    let playback_snapshot = match store.playback_state().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            send_error(events, error);
            None
        }
    };
    if let Some(snapshot) = &playback_snapshot
        && let Some(current) = snapshot.tracks.get(snapshot.index)
    {
        let _ = events.send(BackendEvent::PlaybackSnapshotLoaded {
            current: current.clone(),
            next: snapshot
                .tracks
                .get(snapshot.index + 1..)
                .unwrap_or_default()
                .to_vec(),
            position_ms: snapshot.position_ms,
        });
    }
    let environment_client_id = std::env::var("SPOTIFY_CLIENT_ID").ok();
    let saved_client_id = match store.call(|store| store.spotify_client_id()).await {
        Ok(client_id) => client_id,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    let oauth_credentials_invalidated = match store
        .call(|store| store.spotify_oauth_credentials_invalidated())
        .await
    {
        Ok(invalidated) => invalidated,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    let mut playback_credentials_invalidated = match store
        .call(|store| store.spotify_playback_credentials_invalidated())
        .await
    {
        Ok(invalidated) => invalidated,
        Err(error) => {
            send_fatal_error(events, error);
            return Err(None);
        }
    };
    let mut configuration =
        resolve_configuration(environment_client_id.as_deref(), saved_client_id.as_deref());
    let mut configuration_generation = 0;
    if let Some(configured) = configuration.clone()
        && !valid_client_id(&configured.client_id)
    {
        if configured.source == ClientIdSource::Environment {
            let _ = events.send(BackendEvent::SpotifyConfigured {
                generation: 0,
                client_id: configured.client_id,
                source: ClientIdSource::Environment,
            });
            let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                generation: 0,
                error: "SPOTIFY_CLIENT_ID must contain 32 hexadecimal characters".to_owned(),
            });
            while let Some(command) = commands.recv().await {
                if let BackendCommand::Shutdown { acknowledged } = command {
                    return Err(Some(acknowledged));
                }
            }
            return Err(None);
        }
        if let Err(error) = store.call(|store| store.remove_spotify_client_id()).await {
            send_fatal_error(events, error);
            return Err(None);
        }
        configuration = None;
    }
    let spotify = loop {
        if let Some(configured) = &configuration {
            let spotify = tokio::select! {
                result = Spotify::from_client_id(
                    &configured.client_id,
                    !oauth_credentials_invalidated,
                ) => result,
                _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
            };
            match spotify {
                Ok(spotify) => {
                    log::info!("startup: Spotify client configured");
                    break spotify;
                }
                Err(error) => {
                    let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                        generation: configuration_generation,
                        error: error.to_string(),
                    });
                    if configured.source == ClientIdSource::Saved {
                        let _ = store.remove_spotify_client_id().await;
                        configuration = None;
                        continue;
                    }
                    return Err(None);
                }
            }
        }

        let _ = events.send(BackendEvent::SetupRequired);
        let command = tokio::select! {
            command = commands.recv() => command.ok_or(None)?,
            _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
        };
        match command {
            BackendCommand::ConfigureSpotify {
                generation,
                client_id,
            } if valid_client_id(&client_id) => {
                let client_id = client_id.trim().to_owned();
                let candidate = tokio::select! {
                    result = Spotify::from_client_id(&client_id, false) => result,
                    _ = wait_for_shutdown(shutdown) => return Err(receive_shutdown_acknowledgment(commands).await),
                };
                let candidate = match candidate {
                    Ok(candidate) => candidate,
                    Err(error) => {
                        let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                            generation,
                            error: error.to_string(),
                        });
                        continue;
                    }
                };
                if let Err(error) = store.configure_spotify(client_id.clone()).await {
                    let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                        generation,
                        error: error.to_string(),
                    });
                    continue;
                }
                configuration = Some(SpotifyConfiguration {
                    client_id,
                    source: ClientIdSource::Saved,
                });
                configuration_generation = generation;
                playback_credentials_invalidated = true;
                break candidate;
            }
            BackendCommand::ConfigureSpotify { generation, .. } => {
                let _ = events.send(BackendEvent::SpotifyConfigurationFailed {
                    generation,
                    error: "Spotify Client ID must contain 32 hexadecimal characters".to_owned(),
                });
            }
            BackendCommand::Shutdown { acknowledged } => return Err(Some(acknowledged)),
            _ => {}
        }
    };
    let configured = configuration
        .as_ref()
        .expect("Spotify configuration must exist after setup");
    let _ = events.send(BackendEvent::SpotifyConfigured {
        generation: configuration_generation,
        client_id: configured.client_id.clone(),
        source: configured.source,
    });
    Ok(Startup {
        store,
        spotify,
        configuration,
        playback_snapshot,
        playback_credentials_invalidated,
    })
}

async fn run(
    mut commands: Receiver<BackendCommand>,
    controls: Receiver<BackendCommand>,
    events: UnboundedSender<BackendEvent>,
    volume: tokio::sync::watch::Receiver<f32>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<StdSender<()>> {
    let startup = match start(&mut commands, &events, &mut shutdown).await {
        Ok(startup) => startup,
        Err(acknowledged) => return acknowledged,
    };
    let mut worker = Worker::new(startup, events);
    if let Err(acknowledged) = worker.boot(&mut commands, &mut shutdown).await {
        return acknowledged;
    }
    serve(worker, commands, controls, volume, shutdown).await
}

/// Runs the booted worker until the app shuts down or its senders go away.
async fn serve(
    mut worker: Worker,
    mut commands: Receiver<BackendCommand>,
    mut controls: Receiver<BackendCommand>,
    mut volume: tokio::sync::watch::Receiver<f32>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Option<StdSender<()>> {
    let mut playback_health = tokio::time::interval(std::time::Duration::from_secs(5));
    playback_health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let resume_at = worker.pending_resume();
        let command = tokio::select! {
            command = controls.recv() => command?,
            command = commands.recv() => command?,
            _ = wait_for_shutdown(&mut shutdown) => {
                worker.session.finish_pending_logout().await;
                return receive_shutdown_acknowledgment(&mut commands).await;
            }
            changed = volume.changed() => {
                if changed.is_ok() && let Some(player) = &worker.connection.player {
                    player.set_volume(*volume.borrow_and_update());
                }
                continue;
            }
            _ = playback_health.tick() => {
                worker.connection.reconnect_if_dead(&worker.events);
                continue;
            }
            reconnected = finished(&mut worker.connection.reconnect) => {
                worker.finish_reconnect(reconnected).await;
                continue;
            }
            connected = finished(&mut worker.connection.connect) => {
                worker.finish_connect(connected).await;
                continue;
            }
            refreshed = finished(&mut worker.favorites.task) => {
                worker.finish_favorite_refresh(refreshed).await;
                continue;
            }
            extended = finished(&mut worker.autoplay.task) => {
                worker.finish_autoplay(extended).await;
                continue;
            }
            radio = finished(&mut worker.radio.task) => {
                worker.finish_radio(radio).await;
                continue;
            }
            authorization = finished(&mut worker.session.authorization) => {
                worker.finish_authorization(authorization).await;
                continue;
            }
            logout = finished(&mut worker.session.logout) => {
                worker.finish_logout(logout);
                continue;
            }
            report = worker.reports.recv() => {
                if let Some(report) = report {
                    worker.handle_player_report(report).await;
                }
                continue;
            }
            () = sleep_until_due(resume_at) => {
                worker.resume_interrupted_track();
                continue;
            }
        };
        if let Some(acknowledged) = worker.handle_command(command, &mut shutdown).await {
            return Some(acknowledged);
        }
    }
}

/// What a polled task slot produced: `None` when the slot was empty, otherwise
/// the task's output or its cancellation/panic error.
type Finished<T> = Option<Result<T, tokio::task::JoinError>>;

/// The running backend once Spotify is configured: the session state plus the
/// services that own the in-flight work.
struct Worker {
    events: UnboundedSender<BackendEvent>,
    store: BlockingStore,
    spotify: Spotify,
    configuration: Option<SpotifyConfiguration>,
    playback_credentials_invalidated: bool,
    account_generation: u64,
    catalog_generation: Arc<AtomicU64>,
    queue: PlayQueue,
    connection: PlaybackConnection,
    catalog: CatalogFetches,
    favorites: FavoriteRefresh,
    radio: Radio,
    autoplay: Autoplay,
    session: SessionTasks,
    report_sender: UnboundedSender<PlayerReport>,
    reports: UnboundedReceiver<PlayerReport>,
    /// Whether the listener last asked for music or for silence. The
    /// interface reads paused while an interrupted track waits, so this,
    /// not the interface, decides how the track comes back.
    wants_playing: bool,
}

impl Worker {
    fn new(startup: Startup, events: UnboundedSender<BackendEvent>) -> Self {
        let (report_sender, reports) = tokio::sync::mpsc::unbounded_channel();
        Self {
            events,
            store: startup.store,
            spotify: startup.spotify,
            configuration: startup.configuration,
            playback_credentials_invalidated: startup.playback_credentials_invalidated,
            account_generation: 0,
            catalog_generation: Arc::new(AtomicU64::new(0)),
            queue: PlayQueue::from_snapshot(startup.playback_snapshot),
            connection: PlaybackConnection::default(),
            catalog: CatalogFetches::default(),
            favorites: FavoriteRefresh::default(),
            radio: Radio::default(),
            autoplay: Autoplay::default(),
            session: SessionTasks::default(),
            report_sender,
            reports,
            wants_playing: false,
        }
    }

    /// Kicks off the signed-in account's loads and the playback connection.
    /// The error carries the shutdown acknowledgment when the app quit first.
    async fn boot(
        &mut self,
        commands: &mut Receiver<BackendCommand>,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), Option<StdSender<()>>> {
        let is_authorized = tokio::select! {
            authorized = self.spotify.is_authorized() => match authorized {
                Ok(authorized) => authorized,
                Err(error) => {
                    send_fatal_error(&self.events, error);
                    return Err(None);
                }
            },
            _ = wait_for_shutdown(shutdown) => {
                return Err(receive_shutdown_acknowledgment(commands).await);
            }
        };
        if !is_authorized {
            let _ = self.events.send(BackendEvent::AuthorizationRequired);
            return Ok(());
        }
        log::info!("startup: account authorized");
        self.serve_cached_library().await;
        self.start_account_loads().await;
        self.connection.begin_connect(PlaybackConnectionRequest {
            load_saved_token: true,
            authorization: None,
        });
        Ok(())
    }

    /// Makes the session usable from the last launch's library before any
    /// request goes out. The fingerprint persisted beside it lets the boot
    /// revalidation answer Unchanged from the head probes alone; without a
    /// cache the load must deliver contents, so the fingerprint is forgotten.
    async fn serve_cached_library(&mut self) {
        let cached = match self.store.cached_library().await {
            Ok(cached) => cached,
            Err(error) => {
                send_error(&self.events, error);
                CachedLibrary::default()
            }
        };
        if cached.is_empty() {
            self.catalog.seed_fingerprint(None);
            return;
        }
        log::info!(
            "startup: serving {} liked tracks and {} playlists from the cache",
            cached.liked_tracks.len(),
            cached.playlists.len()
        );
        self.catalog.seed_fingerprint(cached.fingerprint);
        let generation = self.account_generation;
        let _ = self.events.send(BackendEvent::CachedLibrary {
            generation,
            liked_tracks: cached.liked_tracks,
            playlists: cached.playlists,
        });
        let _ = self.events.send(BackendEvent::CatalogReady { generation });
    }

    /// Returns the shutdown acknowledgment once a `Shutdown` command arrives;
    /// every other command is handled in place.
    async fn handle_command(
        &mut self,
        command: BackendCommand,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<StdSender<()>> {
        if self.session.logout.is_some()
            && !matches!(
                &command,
                BackendCommand::Logout { .. } | BackendCommand::Shutdown { .. }
            )
        {
            send_error(&self.events, "Spotify logout is still finishing");
            return None;
        }
        if overrides_track_recovery(&command) {
            self.queue.state.cancel_resume();
        }
        let result = match command {
            BackendCommand::ResetSpotifyConfiguration { generation } => {
                self.reset_spotify_configuration(generation).await
            }
            BackendCommand::ConfigureSpotify {
                generation,
                client_id,
            } => {
                self.configure_spotify(generation, client_id, shutdown)
                    .await
            }
            BackendCommand::Authenticate { generation } => {
                self.authenticate(generation);
                Ok(())
            }
            BackendCommand::Logout { generation } => {
                self.logout(generation);
                Ok(())
            }
            BackendCommand::SignInToPlayback => self.sign_in_to_playback().await,
            BackendCommand::ReloadLibrary { respond } => {
                self.reload_library(respond);
                Ok(())
            }
            BackendCommand::SearchCatalog { query, respond } => {
                self.catalog.search(self.spotify.clone(), query, respond);
                Ok(())
            }
            BackendCommand::LoadPlaylist { playlist, respond } => {
                self.catalog
                    .playlist(self.spotify.clone(), playlist, respond);
                Ok(())
            }
            BackendCommand::LoadArtist { source_id, respond } => {
                self.catalog
                    .artist(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::LoadAlbum { source_id, respond } => {
                self.catalog.album(self.spotify.clone(), source_id, respond);
                Ok(())
            }
            BackendCommand::StartRadio { request_id, seed } => {
                self.radio.start(
                    request_id,
                    seed,
                    self.connection.player.clone(),
                    self.spotify.clone(),
                    &self.events,
                );
                Ok(())
            }
            BackendCommand::PlayContext { tracks, index } => self.play_context(tracks, index).await,
            BackendCommand::PlayNext(track) => self.play_next(track).await,
            BackendCommand::AppendToQueue(track) => self.append_to_queue(track).await,
            BackendCommand::RestorePlayback {
                position_ms,
                playing,
            } => self.restore_playback(position_ms, playing).await,
            BackendCommand::SetFavorite { track, favorite } => {
                self.set_favorite(track, favorite).await
            }
            BackendCommand::SetPlaylistPinned { playlist, pinned } => {
                self.set_playlist_pinned(playlist, pinned).await
            }
            BackendCommand::Resume => self.resume(),
            BackendCommand::Pause => self.pause(),
            BackendCommand::MarkPlayed(track) => self.mark_played(track).await,
            BackendCommand::Next => self.next_track().await,
            BackendCommand::Previous => self.previous_track().await,
            BackendCommand::Seek(position_ms) => self.seek(position_ms).await,
            BackendCommand::SavePlaybackPosition {
                spotify_uri,
                position_ms,
            } => self.save_playback_position(spotify_uri, position_ms).await,
            // Unreachable in practice: send_command diverts SetVolume into the
            // volume watch, which the select loop applies directly.
            BackendCommand::SetVolume(volume) => self
                .connected_player()
                .map(|player| player.set_volume(volume)),
            BackendCommand::Shutdown { acknowledged } => {
                self.shutdown().await;
                return Some(acknowledged);
            }
        };
        if let Err(error) = result {
            self.report_error(error);
        }
        None
    }

    fn report_error(&self, error: anyhow::Error) {
        match error.downcast_ref::<PlaybackSignInRequired>() {
            Some(PlaybackSignInRequired) => self.prompt_for_playback_sign_in(),
            None => send_error(&self.events, error),
        }
    }

    /// Follows the current track's position, and decides what follows once
    /// the player stops it: the next track after a natural finish, the same
    /// track resumed after an interruption.
    async fn handle_player_report(&mut self, report: PlayerReport) {
        match report.event {
            _ if report.session != self.connection.session => {}
            TrackEvent::RequestStarted => self.connection.start_request(report.play_request_id),
            _ if !self.is_about_current_track(&report) => {}
            TrackEvent::Duration { duration_ms, .. } => {
                self.queue.decoded_duration_ms = Some(duration_ms);
            }
            TrackEvent::Position {
                spotify_uri,
                position_ms,
                advancing,
            } => self.note_playhead(spotify_uri, position_ms, advancing),
            // A track already stopped only moves on through a fresh load,
            // so a repeated stop changes nothing.
            TrackEvent::Ended { .. } | TrackEvent::Unavailable { .. }
                if self.queue.state.is_parked() => {}
            TrackEvent::Ended { spotify_uri } if self.current_track_finished() => {
                self.finish_track(spotify_uri).await;
            }
            // librespot reports a download or decryption timeout the same
            // way as a finished or unplayable track, so a stop before the
            // end is resumed rather than trusted.
            TrackEvent::Ended { spotify_uri } | TrackEvent::Unavailable { spotify_uri } => {
                self.interrupt_track(spotify_uri).await;
            }
        }
    }

    /// `advancing` marks a report librespot only sends while it decodes, which
    /// is what proves the track is producing audio.
    fn note_playhead(&mut self, spotify_uri: String, position_ms: u32, advancing: bool) {
        self.queue.playhead_ms = position_ms;
        if !advancing {
            return;
        }
        self.queue.has_played = true;
        match self.queue.state {
            TrackState::Resumed { from_ms, .. }
                if position_ms >= from_ms.saturating_add(RECOVERED_PROGRESS_MS) =>
            {
                self.queue.state = TrackState::Live;
            }
            // librespot keeps retrying a stalled read after reporting it as
            // EndOfTrack, and the read can succeed on its own.
            TrackState::Interrupted { .. } => {
                log::info!("playback: interrupted track recovered at {position_ms} ms");
                self.queue.state = TrackState::Live;
                let _ = self.events.send(BackendEvent::Playing { spotify_uri });
            }
            _ => {}
        }
    }

    /// True when the playhead reached the end of the current track, or the
    /// track's length is unknown and only librespot can tell.
    fn current_track_finished(&self) -> bool {
        let Some(track) = self.queue.current_track() else {
            return true;
        };
        let duration_ms = self.queue.decoded_duration_ms.unwrap_or(track.duration_ms);
        self.queue.playhead_ms.saturating_add(FINISH_TOLERANCE_MS) >= duration_ms
    }

    async fn finish_track(&mut self, spotify_uri: String) {
        let _ = self.events.send(BackendEvent::EndOfTrack { spotify_uri });
        if let Err(error) = self.next_track().await {
            self.report_error(error);
        }
    }

    /// Parks the track where it stopped. While the listener wants music a
    /// resume is scheduled there, until every attempt has failed. Otherwise
    /// it waits for Play.
    async fn interrupt_track(&mut self, spotify_uri: String) {
        let attempts = self.queue.state.resume_attempts();
        let position_ms = self.queue.playhead_ms;
        self.park_at(position_ms).await;
        if !self.wants_playing {
            self.queue.state = TrackState::Interrupted {
                attempts,
                resume_at: None,
            };
            return;
        }
        let Some(delay) = RESUME_DELAYS.get(attempts) else {
            self.give_up_on_track(spotify_uri).await;
            return;
        };
        log::warn!(
            "playback: track stopped at {position_ms} ms, resuming in {} s",
            delay.as_secs()
        );
        self.queue.state = TrackState::Interrupted {
            attempts: attempts + 1,
            resume_at: Some(tokio::time::Instant::now() + *delay),
        };
        let _ = self.events.send(BackendEvent::TrackInterrupted {
            spotify_uri,
            position_ms,
        });
    }

    /// Keeps `position_ms` as where Play and the next launch pick up.
    async fn park_at(&mut self, position_ms: u32) {
        if position_ms == self.queue.position_ms {
            return;
        }
        self.queue.position_ms = position_ms;
        if let Err(error) = self.store.update_playback_position(position_ms).await {
            send_error(&self.events, error);
        }
    }

    /// A track that played before it stalled stays current, paused where it
    /// stopped, since skipping would only walk the queue through the outage.
    /// One that never produced audio is skipped as unplayable.
    async fn give_up_on_track(&mut self, spotify_uri: String) {
        self.wants_playing = false;
        if self.queue.has_played {
            log::warn!("playback: track could not be resumed, holding it");
            self.queue.state = TrackState::Interrupted {
                attempts: 0,
                resume_at: None,
            };
            let _ = self.events.send(BackendEvent::TrackFailed {
                spotify_uri,
                error: TRACK_STALLED.to_owned(),
            });
            return;
        }
        log::warn!("playback: track never started, skipping it");
        let _ = self.events.send(BackendEvent::TrackFailed {
            spotify_uri,
            error: TRACK_UNPLAYABLE.to_owned(),
        });
        // librespot parks on a track it cannot open rather than
        // skipping it, so move on the way a finished track does and
        // keep the queue the backend still holds.
        if let Err(error) = self.advance_queue(self.queue.position_ms).await {
            self.report_error(error);
        }
    }

    /// When the scheduled resume is due, unless a reconnect is about to
    /// restore the track itself.
    fn pending_resume(&self) -> Option<tokio::time::Instant> {
        if self.connection.awaiting_restore || self.connection.player.is_none() {
            return None;
        }
        self.queue.state.resume_at()
    }

    fn resume_interrupted_track(&mut self) {
        let TrackState::Interrupted {
            attempts,
            resume_at: Some(_),
        } = self.queue.state
        else {
            return;
        };
        let position_ms = self.queue.position_ms;
        log::info!("playback: resuming the interrupted track at {position_ms} ms");
        match self.reload_current_track(position_ms, true) {
            Ok(()) => {
                self.queue.state = TrackState::Resumed {
                    attempts,
                    from_ms: position_ms,
                };
            }
            Err(error) => {
                self.queue.state = TrackState::Interrupted {
                    attempts,
                    resume_at: None,
                };
                let _ = self.events.send(BackendEvent::PlaybackSettled);
                self.report_error(error);
            }
        }
    }

    /// Loads the current track afresh at `position_ms`, which also leaves
    /// any parked state behind.
    fn reload_current_track(&mut self, position_ms: u32, playing: bool) -> Result<()> {
        restore_context_track(
            &mut self.connection,
            &self.queue.tracks,
            self.queue.index,
            position_ms,
            playing,
            &self.events,
        )?;
        // The restore performed a fresh load; the ended special-casing must
        // not survive it, or seeks would be swallowed against a live player.
        self.queue.state = TrackState::Live;
        self.queue.playhead_ms = position_ms;
        self.wants_playing = playing;
        Ok(())
    }

    /// Reports from an earlier session or an earlier load, or seen before a
    /// reconnect has put the listener's position back, say nothing about the
    /// queue.
    fn is_about_current_track(&self, report: &PlayerReport) -> bool {
        self.connection.is_current_request(report.play_request_id)
            && !self.connection.awaiting_restore
            && self.queue.current_spotify_uri() == report.event.spotify_uri()
    }

    async fn reset_spotify_configuration(&mut self, generation: u64) -> Result<()> {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        self.catalog_generation.store(generation, Ordering::Release);
        if self.configuration_is_from_environment() {
            let _ = self.events.send(BackendEvent::SpotifyConfigurationResetFailed(
                "SPOTIFY_CLIENT_ID is configured by the environment and cannot be changed in Cadence".to_owned(),
            ));
            return Ok(());
        }
        if let Err(error) = self.store.reset_spotify_configuration().await {
            let _ = self
                .events
                .send(BackendEvent::SpotifyConfigurationResetFailed(
                    error.to_string(),
                ));
            return Ok(());
        }
        self.abort_account_work();
        self.stop_playback_session();
        self.playback_credentials_invalidated = true;
        self.configuration = None;
        if let Err(error) = self.spotify.logout().await {
            send_error(&self.events, error);
        }
        if let Err(error) = delete_playback_refresh_token().await {
            send_error(&self.events, error);
        }
        if let Err(error) = self.store.clear_library_cache().await {
            send_error(&self.events, error);
        }
        if let Err(error) = self.store.clear_playback_state().await {
            send_error(&self.events, error);
        }
        let _ = self.events.send(BackendEvent::LoggedOut);
        let _ = self.events.send(BackendEvent::SetupRequired);
        Ok(())
    }

    async fn configure_spotify(
        &mut self,
        generation: u64,
        client_id: String,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        if self.configuration_is_from_environment() {
            self.send_configuration_failed(
                generation,
                "SPOTIFY_CLIENT_ID is configured by the environment and cannot be changed in Cadence",
            );
            return Ok(());
        }
        if self.configuration.is_some() {
            self.send_configuration_failed(
                generation,
                "Remove the current Spotify configuration before replacing it.",
            );
            return Ok(());
        }
        if !valid_client_id(&client_id) {
            self.send_configuration_failed(
                generation,
                "Spotify Client ID must contain 32 hexadecimal characters",
            );
            return Ok(());
        }
        let client_id = client_id.trim().to_owned();
        let candidate = tokio::select! {
            result = Spotify::from_client_id(&client_id, false) => result,
            _ = wait_for_shutdown(shutdown) => return Ok(()),
        };
        let candidate = match candidate {
            Ok(candidate) => candidate,
            Err(error) => {
                self.send_configuration_failed(generation, error);
                return Ok(());
            }
        };
        if let Err(error) = self.store.configure_spotify(client_id.clone()).await {
            self.send_configuration_failed(generation, error);
            return Ok(());
        }
        self.spotify = candidate;
        self.playback_credentials_invalidated = true;
        self.configuration = Some(SpotifyConfiguration {
            client_id: client_id.clone(),
            source: ClientIdSource::Saved,
        });
        let _ = self.events.send(BackendEvent::SpotifyConfigured {
            generation,
            client_id,
            source: ClientIdSource::Saved,
        });
        let _ = self.events.send(BackendEvent::AuthorizationRequired);
        Ok(())
    }

    fn authenticate(&mut self, generation: u64) {
        abort_task(&mut self.connection.connect);
        let needs_playback = self
            .connection
            .player
            .as_ref()
            .is_none_or(|player| !player.is_connected());
        self.session.begin_authorization(
            generation,
            self.spotify.clone(),
            needs_playback,
            self.playback_credentials_invalidated,
        );
    }

    fn logout(&mut self, generation: u64) {
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        self.catalog_generation.store(generation, Ordering::Release);
        self.abort_account_work();
        self.stop_playback_session();
        self.playback_credentials_invalidated = true;
        self.session
            .begin_logout(self.store.clone(), self.spotify.clone());
    }

    fn reload_library(&mut self, respond: Reply<LibraryReload>) {
        // The boot load owns the first fetch; racing it would walk the whole
        // library twice. Answering Unchanged leaves the boot result standing.
        if self
            .catalog
            .library
            .as_ref()
            .is_some_and(|boot| !boot.is_finished())
        {
            let _ = respond.send(Ok(LibraryReload::Unchanged));
            return;
        }
        let spotify = self.spotify.clone();
        let store = self.store.clone();
        let generation = self.account_generation;
        let current_generation = self.catalog_generation.clone();
        let fingerprint = self.catalog.library_fingerprint.clone();
        abort_task(&mut self.catalog.reload);
        self.catalog.reload = Some(tokio::spawn(async move {
            let loaded =
                run_with_timeout(LIBRARY_TIMEOUT_SECONDS, "Spotify library request", async {
                    probe_and_load_library(&spotify, &fingerprint).await
                })
                .await;
            // Keep the on-disk copy in step so the next launch paints
            // the refreshed list before the network answers.
            let loaded = match loaded {
                Ok(ProbedLibrary::Unchanged) => Ok(LibraryReload::Unchanged),
                Ok(ProbedLibrary::Changed {
                    contents: (liked_tracks, playlists),
                    fingerprint: probed,
                }) => match persist_library_cache(
                    &store,
                    liked_tracks,
                    playlists,
                    probed.clone(),
                    current_generation,
                    generation,
                )
                .await
                {
                    Ok(Some(contents)) => {
                        commit_fingerprint(&fingerprint, probed);
                        Ok(LibraryReload::Fresh(contents))
                    }
                    Ok(None) => Err(anyhow!("Spotify account changed while loading")),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let _ = respond.send(loaded);
        }));
    }

    async fn play_context(&mut self, tracks: Vec<Track>, index: usize) -> Result<()> {
        self.radio.cancel(&self.events);
        if self.connection.is_connecting() {
            self.connection.hold_play(tracks, index);
            return Ok(());
        }
        if self.needs_playback_sign_in() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
            return Err(PlaybackSignInRequired.into());
        }
        let spotify_uri = tracks
            .get(index)
            .and_then(|track| track.spotify_uri.clone())
            .unwrap_or_default();
        match load_context_track(&mut self.connection, &tracks, index, &self.events).await {
            Ok(()) => {
                self.queue.tracks = tracks;
                self.commit_loaded_queue(index).await;
            }
            Err(error) => {
                let _ = self.events.send(BackendEvent::TrackFailed {
                    spotify_uri,
                    error: error.to_string(),
                });
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
        }
        Ok(())
    }

    async fn play_next(&mut self, track: Track) -> Result<()> {
        let index = self.queue.index.context("Nothing is currently playing")?;
        let mut updated_tracks = self.queue.tracks.clone();
        updated_tracks.insert(index + 1, track);
        self.replace_queue(updated_tracks, index).await
    }

    async fn append_to_queue(&mut self, track: Track) -> Result<()> {
        let index = self.queue.index.context("Nothing is currently playing")?;
        let mut updated_tracks = self.queue.tracks.clone();
        updated_tracks.push(track);
        self.replace_queue(updated_tracks, index).await
    }

    async fn replace_queue(&mut self, tracks: Vec<Track>, index: usize) -> Result<()> {
        self.store
            .set_playback_state(tracks.clone(), index, self.queue.position_ms)
            .await?;
        self.queue.tracks = tracks;
        send_playback_context(&self.queue.tracks, index, &self.events);
        Ok(())
    }

    async fn restore_playback(&mut self, position_ms: u32, playing: bool) -> Result<()> {
        self.connection.awaiting_restore = false;
        let playing = playing || self.wants_playing;
        let result = self.reload_current_track(position_ms, playing);
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
            return result;
        }
        let _ = self.events.send(BackendEvent::PlaybackRestored {
            position_ms,
            playing,
        });
        self.queue.position_ms = position_ms;
        if let Err(error) = self.store.update_playback_position(position_ms).await {
            send_error(&self.events, error);
        }
        if playing {
            self.maybe_prefetch_autoplay();
        }
        result
    }

    async fn mark_played(&mut self, track: Track) -> Result<()> {
        self.store.add_history(track).await?;
        send_local_state(&self.store, &self.events).await;
        Ok(())
    }

    async fn set_favorite(&mut self, track: Track, favorite: bool) -> Result<()> {
        self.store.set_favorite(track, favorite).await?;
        send_local_state(&self.store, &self.events).await;
        Ok(())
    }

    async fn set_playlist_pinned(&mut self, playlist: Playlist, pinned: bool) -> Result<()> {
        self.store.set_playlist_pinned(playlist, pinned).await?;
        send_local_state(&self.store, &self.events).await;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        if self.queue.state.is_parked() {
            // play() is a no-op in librespot's EndOfTrack state: reload the
            // current track at the seeker's position instead.
            let result = self.reload_current_track(self.queue.position_ms, true);
            match &result {
                Ok(()) => {
                    // Replaying the still-last track re-arms the prefetch a
                    // failed earlier fetch may have left unarmed.
                    self.maybe_prefetch_autoplay();
                }
                Err(_) => {
                    let _ = self.events.send(BackendEvent::PlaybackSettled);
                }
            }
            return result;
        }
        let result = self.connected_player().map(|player| player.play());
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
        } else {
            self.wants_playing = true;
            self.maybe_prefetch_autoplay();
        }
        result
    }

    fn pause(&mut self) -> Result<()> {
        self.wants_playing = false;
        let result = self.connected_player().map(|player| player.pause());
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
        }
        result
    }

    async fn next_track(&mut self) -> Result<()> {
        self.advance_queue(0).await
    }

    /// Loads the queue's next track. With nothing left it parks on the last
    /// one at `parked_position_ms`.
    async fn advance_queue(&mut self, parked_position_ms: u32) -> Result<()> {
        self.radio.cancel(&self.events);
        let Some(current) = self.queue.index else {
            let _ = self
                .events
                .send(BackendEvent::QueueEnded { position_ms: 0 });
            return Ok(());
        };
        let next = current
            .checked_add(1)
            .filter(|index| *index < self.queue.tracks.len());
        let Some(index) = next else {
            // Nothing left to play: keep the last track current, parked at
            // `parked_position_ms`. After a finish or a Next that is 0, which
            // rewinds the seeker so Play visibly means "from the start". Skipping
            // forward mid-song lands here too, so silence the player rather
            // than showing a stopped UI over audio that keeps going.
            if let Ok(player) = self.connected_player() {
                player.stop();
            }
            self.queue.state = TrackState::Ended;
            self.wants_playing = false;
            self.queue.position_ms = parked_position_ms;
            if let Err(error) = self
                .store
                .update_playback_position(parked_position_ms)
                .await
            {
                send_error(&self.events, error);
            }
            let _ = self.events.send(BackendEvent::QueueEnded {
                position_ms: parked_position_ms,
            });
            // Late fallback: if the song outran the autoplay prefetch (or
            // none ran), this fetch resumes playback on arrival.
            self.maybe_prefetch_autoplay();
            return Ok(());
        };
        self.load_queue_track(index).await
    }

    async fn previous_track(&mut self) -> Result<()> {
        self.radio.cancel(&self.events);
        if let Some(index) = self.queue.index.and_then(|index| index.checked_sub(1)) {
            return self.load_queue_track(index).await;
        }
        let result = if self.queue.state.is_parked() && self.wants_playing {
            // seek() cannot reach a parked track, so it restarts with a
            // fresh load.
            self.reload_current_track(0, true)
        } else {
            self.connected_player().map(|player| player.seek(0))
        };
        let _ = self.events.send(BackendEvent::PlaybackSettled);
        if result.is_ok() {
            self.queue.position_ms = 0;
            self.queue.playhead_ms = 0;
            if let Err(error) = self.store.update_playback_position(0).await {
                send_error(&self.events, error);
            }
        }
        result
    }

    /// Loads the queue entry at `index` and persists it as the playing track.
    async fn load_queue_track(&mut self, index: usize) -> Result<()> {
        let result = load_context_track(
            &mut self.connection,
            &self.queue.tracks,
            index,
            &self.events,
        )
        .await;
        if result.is_err() {
            let _ = self.events.send(BackendEvent::PlaybackSettled);
            return result;
        }
        self.commit_loaded_queue(index).await;
        result
    }

    /// The invariant after any successful queue-track load: current index,
    /// rewound position, a live (not ended) queue, a persisted snapshot,
    /// and an armed autoplay prefetch when the track is the queue's last.
    async fn commit_loaded_queue(&mut self, index: usize) {
        self.connection.awaiting_restore = false;
        self.queue.load_track(index);
        self.wants_playing = true;
        if let Err(error) = self
            .store
            .set_playback_state(self.queue.tracks.clone(), index, 0)
            .await
        {
            send_error(&self.events, error);
        }
        self.maybe_prefetch_autoplay();
    }

    async fn seek(&mut self, position_ms: u32) -> Result<()> {
        // While ended, seek() would be a no-op too; remember the position for
        // the reload that Resume performs.
        if !self.queue.state.is_parked() {
            self.connected_player()
                .map(|player| player.seek(position_ms))?;
        }
        self.queue.position_ms = position_ms;
        self.queue.playhead_ms = position_ms;
        if let Err(error) = self.store.update_playback_position(position_ms).await {
            send_error(&self.events, error);
        }
        Ok(())
    }

    async fn save_playback_position(
        &mut self,
        spotify_uri: String,
        position_ms: u32,
    ) -> Result<()> {
        if self.queue.current_spotify_uri() != Some(spotify_uri.as_str()) {
            return Ok(());
        }
        self.queue.position_ms = position_ms;
        self.store.update_playback_position(position_ms).await
    }

    async fn shutdown(&mut self) {
        self.abort_account_work();
        abort_task(&mut self.session.authorization);
        abort_task(&mut self.connection.connect);
        if let Some(task) = self.session.logout.take()
            && let Err(error) = task.await
        {
            send_error(&self.events, error);
        }
        self.connection.abort_attempts();
        self.connection.disconnect();
    }

    async fn finish_connect(&mut self, connected: Finished<Result<Playback>>) {
        self.connection.connect = None;
        self.connection.authorization_url = None;
        match connected {
            Some(Ok(Ok(player))) => {
                log::info!("playback: connected");
                self.connection
                    .adopt(player, &self.events, &self.report_sender);
                self.playback_credentials_invalidated = false;
                if let Err(error) = self.store.set_playback_credentials_invalidated(false).await {
                    send_error(&self.events, error);
                }
                let _ = self.events.send(BackendEvent::PlaybackReady);
                if let Some((tracks, index)) = self.connection.pending_play.take() {
                    if let Err(error) = self.play_context(tracks, index).await {
                        send_error(&self.events, error);
                    }
                } else if self.connection.connect_restoring {
                    let _ = self.events.send(BackendEvent::PlaybackReconnected);
                } else {
                    // A fresh session starts the saved track paused, which
                    // supersedes any resume the old session had scheduled.
                    self.queue.restart_current(self.queue.position_ms);
                    self.wants_playing = false;
                    if let Err(error) = restore_saved_playback(
                        &mut self.connection,
                        &self.queue.tracks,
                        self.queue.index,
                        self.queue.position_ms,
                        &self.events,
                    ) {
                        send_error(&self.events, error);
                    }
                }
            }
            Some(Ok(Err(error))) => match error.downcast_ref::<PlaybackSignInRequired>() {
                // A held play stays held for the session the sign-in brings.
                Some(PlaybackSignInRequired) => self.require_playback_sign_in().await,
                None => {
                    self.connection.fail_pending_play(&error, &self.events);
                    let _ = self
                        .events
                        .send(BackendEvent::PlaybackFailed(error.to_string()));
                }
            },
            Some(Err(error)) => {
                self.connection.fail_pending_play(&error, &self.events);
                send_error(&self.events, error);
            }
            None => {}
        }
        self.connection.connect_restoring = false;
    }

    async fn finish_reconnect(&mut self, reconnected: Finished<Result<Playback>>) {
        if self
            .connection
            .finish_reconnect(reconnected, &self.events, &self.report_sender)
        {
            // A held play stays held for the session the sign-in brings.
            self.require_playback_sign_in().await;
            return;
        }
        if let Some((tracks, index)) = self.connection.pending_play.take()
            && let Err(error) = self.play_context(tracks, index).await
        {
            send_error(&self.events, error);
        }
    }

    /// Playback waits for a browser sign-in while the account, library and
    /// search keep working.
    async fn require_playback_sign_in(&mut self) {
        self.playback_credentials_invalidated = true;
        if let Err(error) = self.store.set_playback_credentials_invalidated(true).await {
            send_error(&self.events, error);
        }
        self.prompt_for_playback_sign_in();
    }

    fn prompt_for_playback_sign_in(&self) {
        let _ = self.events.send(BackendEvent::PlaybackSignInRequired);
    }

    /// Runs the playback browser sign-in for the signed-in account. The Web
    /// API token is left alone.
    async fn sign_in_to_playback(&mut self) -> Result<()> {
        let authorized = self.spotify.is_authorized().await?;
        let pending_authorization_url = self.connection.pending_authorization_url();
        let started = match playback_sign_in_step(authorized, pending_authorization_url) {
            PlaybackSignInStep::Ignore => Ok(()),
            PlaybackSignInStep::ReopenBrowser(url) => open_in_browser(&url).await,
            PlaybackSignInStep::Start => self.start_playback_sign_in().await,
        };
        if let Err(error) = started {
            let _ = self
                .events
                .send(BackendEvent::PlaybackFailed(error.to_string()));
        }
        Ok(())
    }

    async fn start_playback_sign_in(&mut self) -> Result<()> {
        let authorization = Playback::prepare_authorization(false).await?;
        open_in_browser(authorization.url())
            .await
            .context("could not open the Spotify playback authorization page")?;
        self.connection.begin_connect(PlaybackConnectionRequest {
            load_saved_token: false,
            authorization: Some(authorization),
        });
        Ok(())
    }

    async fn finish_favorite_refresh(&mut self, refreshed: Finished<Result<Vec<Track>>>) {
        self.favorites.task = None;
        match refreshed {
            Some(Ok(Ok(tracks))) => {
                let mut changed = false;
                for track in tracks {
                    match self.store.set_favorite(track, true).await {
                        Ok(()) => changed = true,
                        Err(error) => send_error(&self.events, error),
                    }
                }
                if changed {
                    send_local_state(&self.store, &self.events).await;
                }
            }
            Some(Ok(Err(error))) => send_error(&self.events, error),
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    async fn finish_radio(&mut self, radio: Finished<(u64, Result<Vec<Track>>)>) {
        self.radio.task = None;
        self.radio.request_id = None;
        match radio {
            Some(Ok((request_id, Ok(tracks)))) => {
                match load_context_track(&mut self.connection, &tracks, 0, &self.events).await {
                    Ok(()) => {
                        self.queue.tracks = tracks;
                        self.commit_loaded_queue(0).await;
                        let _ = self.events.send(BackendEvent::RadioStarted { request_id });
                    }
                    Err(error) => {
                        let _ = self.events.send(BackendEvent::RadioFailed {
                            request_id,
                            error: error.to_string(),
                        });
                        let _ = self.events.send(BackendEvent::PlaybackSettled);
                    }
                }
            }
            Some(Ok((request_id, Err(error)))) => {
                let _ = self.events.send(BackendEvent::RadioFailed {
                    request_id,
                    error: error.to_string(),
                });
                let _ = self.events.send(BackendEvent::PlaybackSettled);
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    async fn finish_authorization(
        &mut self,
        authorization: Finished<(u64, Result<AuthorizationSuccess>)>,
    ) {
        self.session.authorization = None;
        match authorization {
            Some(Ok((generation, Ok(success)))) => {
                if let Err(error) = self.store.set_oauth_credentials_invalidated(false).await {
                    send_error(&self.events, error);
                }
                self.account_generation = generation;
                self.catalog_generation.store(generation, Ordering::Release);
                self.abort_account_work();
                self.catalog.seed_fingerprint(None);
                self.start_account_loads().await;
                if let Some(request) = success.playback {
                    self.connection.begin_connect(request);
                }
            }
            Some(Ok((_, Err(error)))) => {
                let _ = self
                    .events
                    .send(BackendEvent::AuthorizationFailed(error.to_string()));
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    fn finish_logout(&mut self, logout: Finished<Result<()>>) {
        self.session.logout = None;
        match logout {
            Some(Ok(Ok(()))) => {
                let _ = self.events.send(BackendEvent::LoggedOut);
            }
            Some(Ok(Err(error))) => {
                let _ = self.events.send(BackendEvent::LoggedOut);
                send_error(&self.events, error);
            }
            Some(Err(error)) => send_error(&self.events, error),
            None => {}
        }
    }

    /// Starts the library load and favorite refresh for the signed-in account.
    async fn start_account_loads(&mut self) {
        self.catalog.load_library(
            self.spotify.clone(),
            self.store.clone(),
            self.account_generation,
            self.catalog_generation.clone(),
            self.events.clone(),
        );
        self.favorites
            .start(&self.store, self.spotify.clone(), &self.events)
            .await;
    }

    /// Stops every task tied to the signed-in account: catalog loads, the
    /// favorite refresh, and radio.
    fn abort_account_work(&mut self) {
        self.catalog.abort_all();
        self.favorites.abort();
        self.radio.cancel(&self.events);
        abort_task(&mut self.autoplay.task);
    }

    /// Drops the live playback session and forgets the queue.
    fn stop_playback_session(&mut self) {
        self.connection.pending_play = None;
        self.connection.disconnect();
        abort_task(&mut self.connection.reconnect);
        self.connection.reconnect_pending = false;
        self.connection.awaiting_restore = false;
        self.queue.tracks.clear();
        self.queue.index = None;
        // A fresh session must not inherit the ended special-casing.
        self.queue.restart_current(0);
        self.wants_playing = false;
    }

    /// Starts a radio prefetch when the playing track is the queue's last,
    /// so autoplay can extend the queue before it runs out. The preference
    /// is read inside the task and re-checked when the result lands, so a
    /// toggle takes effect without replumbing.
    fn maybe_prefetch_autoplay(&mut self) {
        let Some(index) = self.queue.index else {
            return;
        };
        if index + 1 < self.queue.tracks.len() {
            return;
        }
        let Some(seed) = self.queue.tracks.get(index).cloned() else {
            return;
        };
        if self.autoplay.fruitless_seed.as_deref() == Some(seed.source_id.as_str()) {
            return;
        }
        if self.autoplay.task.is_some()
            && self.autoplay.seed_id.as_deref() == Some(seed.source_id.as_str())
        {
            return;
        }
        // Any pending fetch at this point is seeded on music the listener
        // has moved away from; its result must never touch this queue.
        abort_task(&mut self.autoplay.task);
        self.autoplay.seed_id = Some(seed.source_id.clone());
        let player = self.connection.player.clone();
        let spotify = self.spotify.clone();
        let store = self.store.clone();
        self.autoplay.task = Some(tokio::spawn(async move {
            if !store.call(|store| store.preferences()).await?.autoplay {
                return Ok(None);
            }
            run_with_timeout(60, "Spotify autoplay radio", async {
                let player = player.context("Spotify playback is not connected")?;
                let seed_uri = seed
                    .spotify_uri
                    .as_deref()
                    .context("autoplay seed has no Spotify track URI")?;
                let uris = player.radio_track_uris(seed_uri).await?;
                spotify.resolve_playable_track_uris(&uris).await.map(Some)
            })
            .await
        }));
    }

    /// Extends the queue with a finished autoplay prefetch, and picks the
    /// music back up when the song outran the fetch.
    async fn finish_autoplay(&mut self, extended: Finished<Result<Option<Vec<Track>>>>) {
        self.autoplay.task = None;
        let seed_id = self.autoplay.seed_id.take();
        let tracks = match extended {
            Some(Ok(Ok(Some(tracks)))) => tracks,
            // The preference was off when the task looked: not a dry seed.
            Some(Ok(Ok(None))) => return,
            Some(Ok(Err(error))) => {
                log::warn!("autoplay: radio prefetch failed: {error:#}");
                self.autoplay.fruitless_seed = seed_id;
                return;
            }
            Some(Err(error)) => {
                send_error(&self.events, error);
                return;
            }
            None => return,
        };
        // The queue may have moved on while the prefetch ran; a result for
        // any other seed than the still-playing last track is stale.
        let Some(index) = self.queue.index else {
            return;
        };
        if index + 1 < self.queue.tracks.len() {
            return;
        }
        let current_seed = self
            .queue
            .tracks
            .get(index)
            .map(|track| track.source_id.as_str());
        if seed_id.as_deref() != current_seed {
            return;
        }
        // The listener may have switched autoplay off while this ran.
        match self.store.call(|store| store.preferences()).await {
            Ok(preferences) if !preferences.autoplay => return,
            Ok(_) => {}
            Err(error) => {
                send_error(&self.events, error);
                return;
            }
        }
        let additions: Vec<Track> = {
            let known: HashSet<&str> = self
                .queue
                .tracks
                .iter()
                .map(|track| track.source_id.as_str())
                .collect();
            tracks
                .into_iter()
                .filter(|track| !known.contains(track.source_id.as_str()))
                .collect()
        };
        if additions.is_empty() {
            // Radio had nothing new for this seed; autoplay rests here the
            // way Spotify's does when its well runs dry.
            self.autoplay.fruitless_seed = seed_id;
            return;
        }
        let mut updated = self.queue.tracks.clone();
        updated.extend(additions);
        let ended = matches!(self.queue.state, TrackState::Ended);
        if let Err(error) = self.replace_queue(updated, index).await {
            send_error(&self.events, error);
            return;
        }
        if ended {
            // The song outran the fetch: continue into the extension rather
            // than leaving playback parked on the ended state.
            if let Err(error) = self.load_queue_track(index + 1).await {
                send_error(&self.events, error);
            }
        }
    }

    fn connected_player(&self) -> Result<&Playback> {
        if let Some(player) = &self.connection.player {
            return Ok(player);
        }
        if self.needs_playback_sign_in() {
            return Err(PlaybackSignInRequired.into());
        }
        Err(anyhow!("Spotify playback is not connected"))
    }

    /// True while no session exists and none is on its way, because only a
    /// browser sign-in can start one.
    fn needs_playback_sign_in(&self) -> bool {
        self.connection.player.is_none()
            && !self.connection.is_connecting()
            && self.playback_credentials_invalidated
    }

    fn configuration_is_from_environment(&self) -> bool {
        self.configuration
            .as_ref()
            .is_some_and(|configuration| configuration.source == ClientIdSource::Environment)
    }

    fn send_configuration_failed(&self, generation: u64, error: impl std::fmt::Display) {
        let _ = self.events.send(BackendEvent::SpotifyConfigurationFailed {
            generation,
            error: error.to_string(),
        });
    }
}

/// The queue as last handed to the player and saved to disk.
#[derive(Default)]
struct PlayQueue {
    tracks: Vec<Track>,
    index: Option<usize>,
    position_ms: u32,
    /// Where the player last reported the current track. Fresher than
    /// `position_ms`, which follows the listener's periodic saves.
    playhead_ms: u32,
    /// The current track's length as librespot decoded it, once known.
    decoded_duration_ms: Option<u32>,
    /// The current track produced audio since it became current.
    has_played: bool,
    state: TrackState,
}

impl PlayQueue {
    fn from_snapshot(snapshot: Option<PlaybackSnapshot>) -> Self {
        match snapshot {
            Some(snapshot) => Self {
                tracks: snapshot.tracks,
                index: Some(snapshot.index),
                position_ms: snapshot.position_ms,
                playhead_ms: snapshot.position_ms,
                ..Self::default()
            },
            None => Self::default(),
        }
    }

    /// Makes the entry at `index` current, freshly loaded from its start.
    fn load_track(&mut self, index: usize) {
        self.index = Some(index);
        self.position_ms = 0;
        self.decoded_duration_ms = None;
        self.restart_current(0);
    }

    /// Forgets how the current track got where it is, for a fresh load of it.
    fn restart_current(&mut self, position_ms: u32) {
        self.playhead_ms = position_ms;
        self.has_played = false;
        self.state = TrackState::Live;
    }

    fn current_track(&self) -> Option<&Track> {
        self.index.and_then(|index| self.tracks.get(index))
    }

    fn current_spotify_uri(&self) -> Option<&str> {
        self.current_track()
            .and_then(|track| track.spotify_uri.as_deref())
    }
}

/// How the player holds the current track.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TrackState {
    /// The player has the track, and play() and seek() reach it.
    #[default]
    Live,
    /// Live again after a scheduled resume. A stop still counts against
    /// `attempts` until the track has played on from `from_ms` for a while.
    Resumed { attempts: usize, from_ms: u32 },
    /// The last track finished with nothing after it. librespot sits in
    /// EndOfTrack, where play() and seek() are no-ops; only a fresh load
    /// leaves it, so Resume and Seek take different paths while this is set.
    Ended,
    /// The track stopped short of its end. librespot either gave up on it or
    /// keeps retrying a stalled read, so only a fresh load at the queue's
    /// position is trusted to bring it back: the resume due at `resume_at`,
    /// or Play.
    Interrupted {
        attempts: usize,
        resume_at: Option<tokio::time::Instant>,
    },
}

impl TrackState {
    /// True while only a fresh load can start the player again.
    fn is_parked(self) -> bool {
        matches!(self, Self::Ended | Self::Interrupted { .. })
    }

    /// Resume attempts already spent on the current stretch of trouble.
    fn resume_attempts(self) -> usize {
        match self {
            Self::Resumed { attempts, .. } | Self::Interrupted { attempts, .. } => attempts,
            Self::Live | Self::Ended => 0,
        }
    }

    fn resume_at(self) -> Option<tokio::time::Instant> {
        match self {
            Self::Interrupted { resume_at, .. } => resume_at,
            _ => None,
        }
    }

    fn cancel_resume(&mut self) {
        if let Self::Interrupted { resume_at, .. } = self {
            *resume_at = None;
        }
    }
}

/// A listener's playback command replaces whatever resume was scheduled. A
/// seek only moves where the resume picks up.
fn overrides_track_recovery(command: &BackendCommand) -> bool {
    matches!(
        command,
        BackendCommand::PlayContext { .. }
            | BackendCommand::Resume
            | BackendCommand::Pause
            | BackendCommand::Next
            | BackendCommand::Previous
    )
}

/// The sign-in and sign-out flows, at most one of each in flight.
#[derive(Default)]
struct SessionTasks {
    authorization: Option<tokio::task::JoinHandle<(u64, Result<AuthorizationSuccess>)>>,
    logout: Option<tokio::task::JoinHandle<Result<()>>>,
}

impl SessionTasks {
    fn begin_authorization(
        &mut self,
        generation: u64,
        spotify: Spotify,
        needs_playback: bool,
        playback_credentials_invalidated: bool,
    ) {
        abort_task(&mut self.authorization);
        self.authorization = Some(tokio::spawn(async move {
            let result =
                authorize_account(spotify, needs_playback, playback_credentials_invalidated).await;
            (generation, result)
        }));
    }

    fn begin_logout(&mut self, store: BlockingStore, spotify: Spotify) {
        abort_task(&mut self.logout);
        self.logout = Some(tokio::spawn(logout_account(store, spotify)));
    }

    async fn finish_pending_logout(&mut self) {
        if let Some(task) = self.logout.take() {
            let _ = task.await;
        }
    }
}

/// Favorites saved before tracks carried full catalog references get their
/// missing artist and album ids re-resolved once per sign-in.
#[derive(Default)]
struct FavoriteRefresh {
    task: Option<tokio::task::JoinHandle<Result<Vec<Track>>>>,
}

impl FavoriteRefresh {
    async fn start(
        &mut self,
        store: &BlockingStore,
        spotify: Spotify,
        events: &UnboundedSender<BackendEvent>,
    ) {
        self.abort();
        let favorites = match store.favorites().await {
            Ok(favorites) => favorites,
            Err(error) => {
                send_error(events, error);
                return;
            }
        };
        let uris = favorites
            .into_iter()
            .filter(favorite_needs_catalog_refresh)
            .map(|track| {
                track
                    .spotify_uri
                    .unwrap_or_else(|| format!("spotify:track:{}", track.source_id))
            })
            .collect::<Vec<_>>();
        if uris.is_empty() {
            return;
        }
        self.task = Some(tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(60), spotify.resolve_track_uris(&uris))
                .await
                .context("Spotify favorite refresh timed out")?
        }));
    }

    fn abort(&mut self) {
        abort_task(&mut self.task);
    }
}

/// The in-flight track-radio request. Starting another cancels the previous.
#[derive(Default)]
struct Radio {
    task: Option<RadioTask>,
    request_id: Option<u64>,
}

/// Prefetches a radio continuation while the queue's last track plays, so
/// autoplay can extend the queue before it runs out.
#[derive(Default)]
struct Autoplay {
    /// Resolves to None when the preference is off, so an opt-out fetch is
    /// never mistaken for a dry radio.
    task: Option<tokio::task::JoinHandle<Result<Option<Vec<Track>>>>>,
    /// The source id the in-flight (or last) fetch was seeded with.
    seed_id: Option<String>,
    /// A seed whose fetch came back dry or failed; skipped until the queue
    /// moves to a different last track, so pause/play cannot spam radio.
    fruitless_seed: Option<String>,
}

impl Radio {
    fn start(
        &mut self,
        request_id: u64,
        seed: Track,
        player: Option<Playback>,
        spotify: Spotify,
        events: &UnboundedSender<BackendEvent>,
    ) {
        self.cancel(events);
        self.request_id = Some(request_id);
        self.task = Some(tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(20), async {
                let player = player.context("Spotify playback is not connected")?;
                let seed_uri = seed
                    .spotify_uri
                    .as_deref()
                    .context("radio seed has no Spotify track URI")?;
                let uris = player.radio_track_uris(seed_uri).await?;
                let recommendations = spotify.resolve_playable_track_uris(&uris).await?;
                build_radio_context(seed, recommendations)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Spotify track radio timed out")));
            (request_id, result)
        }));
    }

    fn cancel(&mut self, events: &UnboundedSender<BackendEvent>) {
        abort_task(&mut self.task);
        if let Some(request_id) = self.request_id.take() {
            let _ = events.send(BackendEvent::RadioCancelled { request_id });
        }
    }
}
async fn wait_for_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.wait_for(|shutdown| *shutdown).await;
}

/// The in-flight catalog work. Each kind keeps only its newest request:
/// starting another aborts the previous.
#[derive(Default)]
struct CatalogFetches {
    library: Option<tokio::task::JoinHandle<()>>,
    reload: Option<tokio::task::JoinHandle<()>>,
    search: Option<tokio::task::JoinHandle<()>>,
    playlist: Option<tokio::task::JoinHandle<()>>,
    artist: Option<tokio::task::JoinHandle<()>>,
    album: Option<tokio::task::JoinHandle<()>>,
    /// Seeded by the first full reload; lets later reloads answer Unchanged
    /// from the head probes alone.
    library_fingerprint: SharedFingerprint,
}

impl CatalogFetches {
    /// Sets what the next probe compares against: the persisted fingerprint
    /// when the cache is being served, `None` when a load must deliver contents.
    fn seed_fingerprint(&mut self, fingerprint: Option<LibraryFingerprint>) {
        set_fingerprint(&self.library_fingerprint, fingerprint);
    }

    fn load_library(
        &mut self,
        spotify: Spotify,
        store: BlockingStore,
        generation: u64,
        current_generation: Arc<AtomicU64>,
        events: UnboundedSender<BackendEvent>,
    ) {
        abort_task(&mut self.library);
        self.library = Some(spawn_library_load(
            spotify,
            store,
            generation,
            current_generation,
            events,
            self.library_fingerprint.clone(),
        ));
    }

    fn search(&mut self, spotify: Spotify, query: String, respond: Reply<TrackAndPlaylistResults>) {
        Self::start(&mut self.search, respond, "Spotify search", async move {
            tokio::try_join!(
                spotify.search_tracks(&query),
                spotify.search_playlists(&query)
            )
        });
    }

    fn playlist(&mut self, spotify: Spotify, playlist: Playlist, respond: Reply<Vec<Track>>) {
        Self::start(
            &mut self.playlist,
            respond,
            "Spotify playlist request",
            async move { spotify.playlist_tracks(&playlist.source_id).await },
        );
    }

    fn artist(&mut self, spotify: Spotify, source_id: String, respond: Reply<ArtistDetails>) {
        Self::start(
            &mut self.artist,
            respond,
            "Spotify artist request",
            async move { spotify.artist(&source_id).await },
        );
    }

    fn album(&mut self, spotify: Spotify, source_id: String, respond: Reply<AlbumDetails>) {
        Self::start(
            &mut self.album,
            respond,
            "Spotify album request",
            async move { spotify.album(&source_id).await },
        );
    }

    fn start<T: Send + 'static>(
        slot: &mut Option<tokio::task::JoinHandle<()>>,
        respond: Reply<T>,
        operation: &'static str,
        request: impl Future<Output = Result<T>> + Send + 'static,
    ) {
        abort_task(slot);
        *slot = Some(tokio::spawn(async move {
            let _ =
                respond.send(run_with_timeout(CATALOG_TIMEOUT_SECONDS, operation, request).await);
        }));
    }

    fn abort_all(&mut self) {
        abort_task(&mut self.library);
        abort_task(&mut self.reload);
        abort_task(&mut self.search);
        abort_task(&mut self.playlist);
        abort_task(&mut self.artist);
        abort_task(&mut self.album);
        // The next account's library must not compare equal to this one's.
        self.seed_fingerprint(None);
    }
}

/// The live Spotify playback session and the tasks that keep it alive.
#[derive(Default)]
struct PlaybackConnection {
    player: Option<Playback>,
    observer: Option<tokio::task::JoinHandle<()>>,
    reconnect: Option<tokio::task::JoinHandle<Result<Playback>>>,
    connect: Option<tokio::task::JoinHandle<Result<Playback>>>,
    reconnect_pending: bool,
    /// The connect in flight is replacing a dropped session rather than starting
    /// a fresh one, so playback must not be restored on top of it.
    connect_restoring: bool,
    /// A play requested while the session was still connecting, started as
    /// soon as it is up so the first click after launch is not lost.
    pending_play: Option<(Vec<Track>, usize)>,
    /// The page the connect in flight waits on the listener to approve.
    authorization_url: Option<String>,
    /// Counts adopted sessions, so reports from an earlier one are told apart.
    session: u64,
    /// The session dropped and the listener's position has not been put back
    /// yet. Track stops seen meanwhile belong to the reconnect, not the queue.
    awaiting_restore: bool,
    /// Loads sent to the player that it has not started yet. Until it has,
    /// every report still describes an earlier load.
    loads_in_flight: usize,
    /// The play request librespot is reporting on.
    play_request_id: Option<u64>,
}

/// What a request to sign in to playback should do.
#[derive(Debug, Eq, PartialEq)]
enum PlaybackSignInStep {
    Ignore,
    /// A sign-in is already waiting on the browser. Starting another would
    /// invalidate the page the listener has open.
    ReopenBrowser(String),
    Start,
}

fn playback_sign_in_step(
    authorized: bool,
    pending_authorization_url: Option<&str>,
) -> PlaybackSignInStep {
    match pending_authorization_url {
        _ if !authorized => PlaybackSignInStep::Ignore,
        Some(url) => PlaybackSignInStep::ReopenBrowser(url.to_owned()),
        None => PlaybackSignInStep::Start,
    }
}

impl PlaybackConnection {
    fn pending_authorization_url(&self) -> Option<&str> {
        self.connect.as_ref().and(self.authorization_url.as_deref())
    }

    fn disconnect(&mut self) {
        if let Some(player) = self.player.take() {
            player.stop();
        }
        abort_task(&mut self.observer);
    }

    fn is_connecting(&self) -> bool {
        self.player.is_none() && (self.connect.is_some() || self.reconnect.is_some())
    }

    /// Holds a play until the in-flight connection finishes, replacing any
    /// play held before it.
    fn hold_play(&mut self, tracks: Vec<Track>, index: usize) {
        log::info!("playback: holding play until the session connects");
        self.pending_play = Some((tracks, index));
    }

    /// Reports a held play as failed once the connection it waited on did.
    fn fail_pending_play(
        &mut self,
        error: &dyn std::fmt::Display,
        events: &UnboundedSender<BackendEvent>,
    ) {
        let Some((tracks, index)) = self.pending_play.take() else {
            return;
        };
        let spotify_uri = tracks
            .get(index)
            .and_then(|track| track.spotify_uri.clone())
            .unwrap_or_default();
        let _ = events.send(BackendEvent::TrackFailed {
            spotify_uri,
            error: format!("Spotify playback is not connected: {error}"),
        });
        let _ = events.send(BackendEvent::PlaybackSettled);
    }

    fn adopt(
        &mut self,
        player: Playback,
        events: &UnboundedSender<BackendEvent>,
        reports: &UnboundedSender<PlayerReport>,
    ) {
        self.session += 1;
        self.loads_in_flight = 0;
        self.play_request_id = None;
        self.observer = Some(observe_playback(&player, events, reports, self.session));
        self.player = Some(player);
    }

    fn connected(&self) -> Result<&Playback> {
        self.player
            .as_ref()
            .context("Spotify playback is not connected")
    }

    fn load(&mut self, spotify_uri: SpotifyUri, playing: bool, position_ms: u32) {
        if let Some(player) = &self.player {
            player.load(spotify_uri, playing, position_ms);
            self.loads_in_flight += 1;
        }
    }

    /// librespot announces each load it starts, in the order they were sent.
    fn start_request(&mut self, play_request_id: u64) {
        self.loads_in_flight = self.loads_in_flight.saturating_sub(1);
        self.play_request_id = Some(play_request_id);
    }

    fn is_current_request(&self, play_request_id: u64) -> bool {
        self.loads_in_flight == 0 && self.play_request_id == Some(play_request_id)
    }

    fn abort_attempts(&mut self) {
        abort_task(&mut self.reconnect);
        abort_task(&mut self.connect);
    }

    /// Replaces the current session with a fresh connection attempt.
    fn begin_connect(&mut self, request: PlaybackConnectionRequest) {
        self.connect_restoring = self.reconnect_pending;
        self.abort_attempts();
        self.reconnect_pending = false;
        self.disconnect();
        self.authorization_url = request
            .authorization
            .as_ref()
            .map(|authorization| authorization.url().to_owned());
        self.connect = Some(tokio::spawn(Playback::connect(
            request.load_saved_token,
            request.authorization,
        )));
    }

    /// Starts a reconnect attempt when the session dropped, unless one is
    /// already in flight.
    fn reconnect_if_dead(&mut self, events: &UnboundedSender<BackendEvent>) {
        let session_dropped = self.reconnect_pending
            || self
                .player
                .as_ref()
                .is_some_and(|player| !player.is_connected());
        if !session_dropped {
            return;
        }
        self.reconnect_pending = true;
        if self.reconnect.is_none() {
            log::info!("playback: connection lost, reconnecting");
            self.disconnect();
            self.awaiting_restore = true;
            let _ = events.send(BackendEvent::PlaybackReconnecting);
            self.reconnect = Some(tokio::spawn(async {
                tokio::time::timeout(Duration::from_secs(15), Playback::reconnect())
                    .await
                    .context("Spotify playback reconnection timed out")?
            }));
        }
    }

    /// Returns true when Spotify rejected the saved credentials: retrying
    /// cannot help, so reconnecting stops until the listener signs in.
    fn finish_reconnect(
        &mut self,
        reconnected: Finished<Result<Playback>>,
        events: &UnboundedSender<BackendEvent>,
        reports: &UnboundedSender<PlayerReport>,
    ) -> bool {
        self.reconnect = None;
        match reconnected {
            Some(Ok(Err(error))) if error.is::<PlaybackSignInRequired>() => {
                log::warn!("playback: reconnect needs sign-in");
                self.disconnect();
                self.reconnect_pending = false;
                return true;
            }
            Some(Ok(Ok(player))) => {
                log::info!("playback: reconnected");
                self.adopt(player, events, reports);
                self.reconnect_pending = false;
                let _ = events.send(BackendEvent::PlaybackReconnected);
            }
            Some(Ok(Err(error))) => {
                log::warn!("playback: reconnect attempt failed: {error}");
                self.fail_pending_play(&error, events);
                let _ = events.send(BackendEvent::PlaybackFailed(format!(
                    "Spotify playback disconnected; reconnecting: {error}"
                )));
            }
            Some(Err(error)) => send_error(events, error),
            None => {}
        }
        false
    }
}

/// Never resolves when the slot is empty, so a `select!` arm can wait on a
/// task that may not exist.
async fn finished<T>(
    task: &mut Option<tokio::task::JoinHandle<T>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    match task.as_mut() {
        Some(task) => Some(task.await),
        None => std::future::pending().await,
    }
}

/// Runs `request`, turning a timeout into an error the caller can show.
async fn run_with_timeout<T>(
    seconds: u64,
    operation: &str,
    request: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(Duration::from_secs(seconds), request).await {
        Ok(result) => result,
        // Keep `Elapsed` in the chain so the error classifies as transient.
        Err(elapsed) => Err(anyhow::Error::new(elapsed).context(format!("{operation} timed out"))),
    }
}

/// Never resolves without a deadline, so a `select!` arm can wait on a timer
/// that may not be set.
async fn sleep_until_due(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn abort_task<T>(task: &mut Option<tokio::task::JoinHandle<T>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

async fn receive_shutdown_acknowledgment(
    commands: &mut Receiver<BackendCommand>,
) -> Option<StdSender<()>> {
    while let Some(command) = commands.recv().await {
        if let BackendCommand::Shutdown { acknowledged } = command {
            return Some(acknowledged);
        }
    }
    None
}

async fn load_library(spotify: &Spotify) -> Result<(Vec<Track>, Vec<Playlist>)> {
    tokio::try_join!(spotify.liked_tracks(), spotify.playlists())
}

/// What a probed load found. `Changed` hands the caller the fingerprint to
/// commit, which must only happen once the contents are safely persisted: a
/// committed fingerprint over unpersisted contents would answer Unchanged
/// over stale data forever after.
enum ProbedLibrary {
    Unchanged,
    Changed {
        contents: (Vec<Track>, Vec<Playlist>),
        fingerprint: LibraryFingerprint,
    },
}

/// Probes the first pages first: when they and the totals match the last
/// reload, the answer is two requests instead of a full paginated walk.
async fn probe_and_load_library(
    spotify: &Spotify,
    fingerprint: &SharedFingerprint,
) -> Result<ProbedLibrary> {
    let (liked, playlists) =
        tokio::try_join!(spotify.liked_tracks_head(), spotify.playlists_head())?;
    let current = LibraryFingerprint::new(&liked, &playlists);
    let unchanged = fingerprint
        .lock()
        .expect("library fingerprint lock")
        .as_ref()
        == Some(&current);
    if unchanged {
        return Ok(ProbedLibrary::Unchanged);
    }
    let contents = load_library(spotify).await?;
    Ok(ProbedLibrary::Changed {
        contents,
        fingerprint: current,
    })
}

fn spawn_library_load(
    spotify: Spotify,
    store: BlockingStore,
    generation: u64,
    current_generation: Arc<AtomicU64>,
    events: UnboundedSender<BackendEvent>,
    fingerprint: SharedFingerprint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let profile_load = async {
            let profile = run_with_timeout(30, "Spotify profile request", spotify.profile()).await;
            if current_generation.load(Ordering::Acquire) != generation {
                return;
            }
            match profile {
                Ok(profile) => {
                    let _ = events.send(BackendEvent::ProfileLoaded {
                        generation,
                        profile,
                    });
                }
                Err(error) => {
                    log::warn!("profile: load failed: {error:#}");
                    send_error(
                        &events,
                        format!("Unable to load your Spotify profile: {error:#}"),
                    );
                }
            }
        };
        let library_load = async {
            let library = tokio::time::timeout(
                Duration::from_secs(60),
                probe_and_load_library(&spotify, &fingerprint),
            )
            .await;
            if current_generation.load(Ordering::Acquire) != generation {
                return;
            }
            match library {
                // Only reachable with a persisted fingerprint seeded from the
                // cache that is already on screen.
                Ok(Ok(ProbedLibrary::Unchanged)) => {
                    log::info!("library: cache matches Spotify");
                    let _ = events.send(BackendEvent::LibraryUnchanged { generation });
                }
                Ok(Ok(ProbedLibrary::Changed {
                    contents: (liked_tracks, playlists),
                    fingerprint: probed,
                })) => {
                    match persist_library_cache(
                        &store,
                        liked_tracks,
                        playlists,
                        probed.clone(),
                        current_generation.clone(),
                        generation,
                    )
                    .await
                    {
                        Ok(Some((liked_tracks, playlists))) => {
                            log::info!(
                                "library: loaded {} liked tracks and {} playlists from Spotify",
                                liked_tracks.len(),
                                playlists.len()
                            );
                            commit_fingerprint(&fingerprint, probed);
                            let _ = events.send(BackendEvent::LibraryLoaded {
                                generation,
                                liked_tracks,
                                playlists,
                            });
                            let _ = events.send(BackendEvent::CatalogReady { generation });
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let _ = events.send(BackendEvent::CatalogFailed {
                                generation,
                                error: error.to_string(),
                            });
                        }
                    }
                }
                Ok(Err(error)) => {
                    let _ = events.send(BackendEvent::CatalogFailed {
                        generation,
                        error: error.to_string(),
                    });
                }
                Err(_) => {
                    let _ = events.send(BackendEvent::CatalogFailed {
                        generation,
                        error: "Spotify library request timed out".to_owned(),
                    });
                }
            }
        };
        tokio::join!(profile_load, library_load);
    })
}

async fn persist_library_cache(
    store: &BlockingStore,
    liked_tracks: Vec<Track>,
    playlists: Vec<Playlist>,
    fingerprint: LibraryFingerprint,
    current_generation: Arc<AtomicU64>,
    generation: u64,
) -> Result<Option<(Vec<Track>, Vec<Playlist>)>> {
    store
        .replace_library_cache_if_current(
            liked_tracks,
            playlists,
            fingerprint,
            current_generation,
            generation,
        )
        .await
}

async fn authorize_account(
    mut spotify: Spotify,
    needs_playback: bool,
    playback_credentials_invalidated: bool,
) -> Result<AuthorizationSuccess> {
    let playback_authorization = if needs_playback && playback_credentials_invalidated {
        let after_library = !spotify.is_authorized().await?;
        Some(Playback::prepare_authorization(after_library).await?)
    } else {
        None
    };
    let playback_authorization_url = playback_authorization
        .as_ref()
        .map(|authorization| authorization.url().to_owned());
    spotify
        .authorize(playback_authorization_url.as_deref())
        .await?;
    let playback = if needs_playback {
        Some(PlaybackConnectionRequest {
            load_saved_token: !playback_credentials_invalidated,
            authorization: playback_authorization,
        })
    } else {
        None
    };
    Ok(AuthorizationSuccess { playback })
}

async fn logout_account(store: BlockingStore, spotify: Spotify) -> Result<()> {
    let mut errors = Vec::new();
    for result in [
        store.set_oauth_credentials_invalidated(true).await,
        store.set_playback_credentials_invalidated(true).await,
        spotify.logout().await,
        delete_playback_refresh_token().await,
        store.clear_library_cache().await,
        store.clear_playback_state().await,
    ] {
        if let Err(error) = result {
            errors.push(error.to_string());
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("logout cleanup failed: {}", errors.join("; ")))
    }
}

/// A track event the observer hands the worker, tagged with the session and
/// play request that produced it so a report still queued from a dropped
/// session or an earlier load reads as stale.
struct PlayerReport {
    session: u64,
    play_request_id: u64,
    event: TrackEvent,
}

enum TrackEvent {
    /// librespot started on a load, and reports from here on describe it.
    RequestStarted,
    Duration {
        spotify_uri: String,
        duration_ms: u32,
    },
    /// `advancing` is set on the reports librespot only sends while decoding.
    Position {
        spotify_uri: String,
        position_ms: u32,
        advancing: bool,
    },
    Ended {
        spotify_uri: String,
    },
    Unavailable {
        spotify_uri: String,
    },
}

impl TrackEvent {
    fn from_player_event(event: &PlayerEvent) -> Option<Self> {
        let position = |track_id: &SpotifyUri, position_ms: u32, advancing: bool| Self::Position {
            spotify_uri: track_id.to_string(),
            position_ms,
            advancing,
        };
        Some(match event {
            PlayerEvent::PlayRequestIdChanged { .. } => Self::RequestStarted,
            PlayerEvent::TrackChanged { audio_item } => Self::Duration {
                spotify_uri: audio_item.track_id.to_string(),
                duration_ms: audio_item.duration_ms,
            },
            PlayerEvent::Playing {
                track_id,
                position_ms,
                ..
            }
            | PlayerEvent::Paused {
                track_id,
                position_ms,
                ..
            }
            | PlayerEvent::Seeked {
                track_id,
                position_ms,
                ..
            } => position(track_id, *position_ms, false),
            PlayerEvent::PositionChanged {
                track_id,
                position_ms,
                ..
            }
            | PlayerEvent::PositionCorrection {
                track_id,
                position_ms,
                ..
            } => position(track_id, *position_ms, true),
            PlayerEvent::EndOfTrack { track_id, .. } => Self::Ended {
                spotify_uri: track_id.to_string(),
            },
            PlayerEvent::Unavailable { track_id, .. } => Self::Unavailable {
                spotify_uri: track_id.to_string(),
            },
            _ => return None,
        })
    }

    fn spotify_uri(&self) -> Option<&str> {
        match self {
            Self::RequestStarted => None,
            Self::Duration { spotify_uri, .. }
            | Self::Position { spotify_uri, .. }
            | Self::Ended { spotify_uri }
            | Self::Unavailable { spotify_uri } => Some(spotify_uri),
        }
    }
}

fn observe_playback(
    player: &Playback,
    events: &UnboundedSender<BackendEvent>,
    reports: &UnboundedSender<PlayerReport>,
    session: u64,
) -> tokio::task::JoinHandle<()> {
    let mut player_events = player.events();
    let event_sender = events.clone();
    let report_sender = reports.clone();
    tokio::spawn(async move {
        // librespot reports in order, so every event belongs to the latest
        // request it announced.
        let mut play_request_id = 0;
        while let Some(event) = player_events.recv().await {
            if let PlayerEvent::PlayRequestIdChanged {
                play_request_id: started,
            } = event
            {
                play_request_id = started;
            }
            if let Some(track_event) = TrackEvent::from_player_event(&event) {
                let _ = report_sender.send(PlayerReport {
                    session,
                    play_request_id,
                    event: track_event,
                });
            }
            let event = match event {
                PlayerEvent::Loading { track_id, .. } => Some(BackendEvent::Loading {
                    spotify_uri: track_id.to_string(),
                }),
                PlayerEvent::Playing {
                    track_id,
                    position_ms,
                    ..
                } => {
                    let _ = event_sender.send(BackendEvent::PositionChanged {
                        spotify_uri: track_id.to_string(),
                        position_ms,
                    });
                    Some(BackendEvent::Playing {
                        spotify_uri: track_id.to_string(),
                    })
                }
                PlayerEvent::Paused {
                    track_id,
                    position_ms,
                    ..
                } => {
                    let _ = event_sender.send(BackendEvent::PositionChanged {
                        spotify_uri: track_id.to_string(),
                        position_ms,
                    });
                    Some(BackendEvent::Paused {
                        spotify_uri: track_id.to_string(),
                    })
                }
                PlayerEvent::PositionChanged {
                    track_id,
                    position_ms,
                    ..
                }
                | PlayerEvent::PositionCorrection {
                    track_id,
                    position_ms,
                    ..
                }
                | PlayerEvent::Seeked {
                    track_id,
                    position_ms,
                    ..
                } => Some(BackendEvent::PositionChanged {
                    spotify_uri: track_id.to_string(),
                    position_ms,
                }),
                // EndOfTrack and Unavailable only reach the worker. The worker
                // tells the interface how the track stopped once it has
                // decided whether it finished.
                _ => None,
            };
            if let Some(event) = event {
                let _ = event_sender.send(event);
            }
        }
    })
}

async fn load_context_track(
    connection: &mut PlaybackConnection,
    tracks: &[Track],
    index: usize,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    let track = tracks
        .get(index)
        .context("playback track index is out of bounds")?;
    let spotify_uri = track
        .spotify_uri
        .as_deref()
        .context("track has no Spotify playback URI")?;
    let spotify_uri = SpotifyUri::from_uri(spotify_uri).context("invalid Spotify track URI")?;
    connection.connected()?;
    send_playback_context(tracks, index, events);
    connection.load(spotify_uri, true, 0);
    Ok(())
}

fn restore_context_track(
    connection: &mut PlaybackConnection,
    tracks: &[Track],
    index: Option<usize>,
    position_ms: u32,
    playing: bool,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    let index = index.context("playback context is not available")?;
    let track = tracks
        .get(index)
        .context("playback track index is out of bounds")?;
    let spotify_uri = track
        .spotify_uri
        .as_deref()
        .context("track has no Spotify playback URI")?;
    let spotify_uri = SpotifyUri::from_uri(spotify_uri).context("invalid Spotify track URI")?;
    connection.connected()?;
    send_playback_context(tracks, index, events);
    connection.load(spotify_uri, playing, position_ms);
    Ok(())
}

fn restore_saved_playback(
    connection: &mut PlaybackConnection,
    tracks: &[Track],
    index: Option<usize>,
    position_ms: u32,
    events: &UnboundedSender<BackendEvent>,
) -> Result<()> {
    if index.is_none() {
        return Ok(());
    }
    restore_context_track(connection, tracks, index, position_ms, false, events)
}

fn send_playback_context(tracks: &[Track], index: usize, events: &UnboundedSender<BackendEvent>) {
    if let Some(current) = tracks.get(index) {
        let _ = events.send(BackendEvent::PlaybackContext {
            current: current.clone(),
            next: tracks.get(index + 1..).unwrap_or_default().to_vec(),
        });
    }
}

fn send_error(events: &UnboundedSender<BackendEvent>, error: impl std::fmt::Display) {
    let _ = events.send(BackendEvent::Error(error.to_string()));
}

fn send_fatal_error(events: &UnboundedSender<BackendEvent>, error: impl std::fmt::Display) {
    let _ = events.send(BackendEvent::FatalError(error.to_string()));
}

fn favorite_needs_catalog_refresh(track: &Track) -> bool {
    track.provider == crate::model::Provider::Spotify
        && (!track
            .artists
            .iter()
            .any(|artist| artist.source_id.is_some())
            || track
                .album_ref
                .as_ref()
                .and_then(|album| album.source_id.as_ref())
                .is_none())
}

fn build_radio_context(seed: Track, recommendations: Vec<Track>) -> Result<Vec<Track>> {
    let mut seen = HashSet::from([seed.source_id.clone()]);
    let recommendations = recommendations
        .into_iter()
        .filter(|track| {
            track.spotify_uri.as_deref() != seed.spotify_uri.as_deref()
                && track.is_displayable()
                && seen.insert(track.source_id.clone())
        })
        .collect::<Vec<_>>();
    if recommendations.is_empty() {
        return Err(anyhow!("Spotify track radio returned no playable tracks"));
    }
    let mut tracks = Vec::with_capacity(recommendations.len() + 1);
    tracks.push(seed);
    tracks.extend(recommendations);
    Ok(tracks)
}

async fn send_local_state(store: &BlockingStore, events: &UnboundedSender<BackendEvent>) {
    match store.local_state().await {
        Ok((favorites, pinned_playlists, recently_played)) => {
            let _ = events.send(BackendEvent::LocalStateLoaded {
                favorites,
                pinned_playlists,
                recently_played,
            });
        }
        Err(error) => send_error(events, error),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, AtomicU64, BackendCommand, BackendEvent, BlockingStore, PlaybackConnection,
        PlaybackSignInRequired, PlaybackSignInStep, PlayerReport, SharedFingerprint, Spotify,
        Startup, TRACK_STALLED, TRACK_UNPLAYABLE, TrackEvent, TrackState, Worker,
        build_radio_context, favorite_needs_catalog_refresh, playback_sign_in_step, send_command,
        serve, spawn_library_load,
    };
    use crate::model::{AlbumRef, ArtistRef, Provider, Track};
    use crate::playback::{FakePlayer, Playback, PlayerCall};
    use crate::storage::Store;
    use librespot::{core::SpotifyUri, playback::player::PlayerEvent};
    use std::time::Duration;

    fn favorite() -> Track {
        Track {
            provider: Provider::Spotify,
            source_id: "track-id".to_owned(),
            spotify_uri: Some("spotify:track:track-id".to_owned()),
            isrc: None,
            title: "Track".into(),
            artist: "Artist".into(),
            artists: Vec::new(),
            album: "Album".into(),
            album_ref: None,
            duration_ms: 180_000,
            artwork_url: None,
        }
    }

    #[test]
    fn command_ingress_is_bounded_and_volume_is_coalesced() {
        let (commands, mut command_receiver) = tokio::sync::mpsc::channel(1);
        let (controls, mut control_receiver) = tokio::sync::mpsc::channel(1);
        let (volume, mut volume_receiver) = tokio::sync::watch::channel(0.5);

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::SetVolume(0.2)
        ));
        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::SetVolume(0.8)
        ));
        assert_eq!(*volume_receiver.borrow_and_update(), 0.8);
        assert!(command_receiver.try_recv().is_err());

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Pause
        ));
        assert!(!send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Resume
        ));
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(BackendCommand::Pause)
        ));

        assert!(send_command(
            &commands,
            &controls,
            &volume,
            BackendCommand::Logout { generation: 1 }
        ));
        assert!(matches!(
            control_receiver.try_recv(),
            Ok(BackendCommand::Logout { generation: 1 })
        ));
    }

    #[tokio::test]
    async fn a_failed_profile_load_is_reported() {
        let spotify = Spotify::from_client_id("0123456789abcdef0123456789abcdef", false)
            .await
            .unwrap();
        let store = BlockingStore::from_store(Store::in_memory().unwrap());
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();

        spawn_library_load(
            spotify,
            store,
            0,
            Arc::new(AtomicU64::new(0)),
            events,
            SharedFingerprint::default(),
        )
        .await
        .unwrap();

        let mut errors = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let BackendEvent::Error(error) = event {
                errors.push(error);
            }
        }
        assert_eq!(
            errors,
            ["Unable to load your Spotify profile: Spotify is not authorized"]
        );
    }

    #[tokio::test]
    async fn a_reconnect_spotify_rejects_asks_for_sign_in_instead_of_retrying() {
        let (mut worker, store, mut received) = signed_out_worker().await;
        worker.connection.reconnect_pending = true;

        worker
            .finish_reconnect(Some(Ok(Err(PlaybackSignInRequired.into()))))
            .await;

        assert!(!worker.connection.reconnect_pending);
        assert!(worker.playback_credentials_invalidated);
        assert!(
            store
                .call(|store| store.spotify_playback_credentials_invalidated())
                .await
                .unwrap()
        );
        let mut sent = Vec::new();
        while let Ok(event) = received.try_recv() {
            sent.push(event);
        }
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(is_playback_sign_in_prompt(&sent[0]));
    }

    async fn worker_needing_playback_sign_in() -> (
        Worker,
        BlockingStore,
        tokio::sync::mpsc::UnboundedReceiver<BackendEvent>,
    ) {
        let (mut worker, store, received) = signed_out_worker().await;
        worker
            .finish_connect(Some(Ok(Err(PlaybackSignInRequired.into()))))
            .await;
        (worker, store, received)
    }

    fn is_playback_sign_in_prompt(event: &BackendEvent) -> bool {
        matches!(event, BackendEvent::PlaybackSignInRequired)
    }

    #[tokio::test]
    async fn a_connect_that_needs_sign_in_prompts_for_playback_only() {
        let (worker, store, mut received) = worker_needing_playback_sign_in().await;

        assert!(worker.playback_credentials_invalidated);
        assert!(
            store
                .call(|store| store.spotify_playback_credentials_invalidated())
                .await
                .unwrap()
        );
        assert!(is_playback_sign_in_prompt(&received.try_recv().unwrap()));
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_held_play_waits_for_the_playback_sign_in() {
        let (mut worker, _, mut received) = signed_out_worker().await;
        worker.connection.pending_play = Some((vec![favorite()], 0));

        worker
            .finish_connect(Some(Ok(Err(PlaybackSignInRequired.into()))))
            .await;

        assert!(worker.connection.pending_play.is_some());
        assert!(is_playback_sign_in_prompt(&received.try_recv().unwrap()));
        assert!(received.try_recv().is_err());
    }

    async fn signed_out_worker() -> (
        Worker,
        BlockingStore,
        tokio::sync::mpsc::UnboundedReceiver<BackendEvent>,
    ) {
        let store = BlockingStore::from_store(Store::in_memory().unwrap());
        let spotify = Spotify::from_client_id("0123456789abcdef0123456789abcdef", false)
            .await
            .unwrap();
        let (events, received) = tokio::sync::mpsc::unbounded_channel();
        let worker = Worker::new(
            Startup {
                store: store.clone(),
                spotify,
                configuration: None,
                playback_snapshot: None,
                playback_credentials_invalidated: false,
            },
            events,
        );
        (worker, store, received)
    }

    #[tokio::test]
    async fn a_transient_connect_failure_does_not_prompt_for_sign_in() {
        let (mut worker, store, mut received) = signed_out_worker().await;
        let offline = anyhow::anyhow!("could not refresh Spotify playback credentials");

        worker.finish_connect(Some(Ok(Err(offline)))).await;

        assert!(!worker.playback_credentials_invalidated);
        assert!(
            !store
                .call(|store| store.spotify_playback_credentials_invalidated())
                .await
                .unwrap()
        );
        assert!(matches!(
            received.try_recv().unwrap(),
            BackendEvent::PlaybackFailed(_)
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_playback_sign_in_request_starts_reopens_or_is_ignored() {
        let url = "https://accounts.spotify.com/authorize?state=first";

        assert_eq!(playback_sign_in_step(true, None), PlaybackSignInStep::Start);
        assert_eq!(
            playback_sign_in_step(true, Some(url)),
            PlaybackSignInStep::ReopenBrowser(url.to_owned())
        );
        assert_eq!(
            playback_sign_in_step(false, None),
            PlaybackSignInStep::Ignore
        );
        assert_eq!(
            playback_sign_in_step(false, Some(url)),
            PlaybackSignInStep::Ignore
        );
    }

    #[tokio::test]
    async fn only_a_connect_in_flight_has_a_pending_authorization_url() {
        let mut connection = PlaybackConnection {
            authorization_url: Some("https://accounts.spotify.com/authorize".to_owned()),
            ..PlaybackConnection::default()
        };
        assert_eq!(connection.pending_authorization_url(), None);

        connection.connect = Some(tokio::spawn(std::future::pending()));
        assert_eq!(
            connection.pending_authorization_url(),
            Some("https://accounts.spotify.com/authorize")
        );
    }

    #[tokio::test]
    async fn a_playback_sign_in_request_is_ignored_once_signed_out() {
        let (mut worker, _, mut received) = signed_out_worker().await;
        let (_, mut shutdown) = tokio::sync::watch::channel(false);

        worker
            .handle_command(BackendCommand::SignInToPlayback, &mut shutdown)
            .await;

        assert!(worker.connection.connect.is_none());
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn playback_commands_prompt_for_sign_in_while_it_is_required() {
        let (mut worker, _, mut received) = worker_needing_playback_sign_in().await;
        let (_, mut shutdown) = tokio::sync::watch::channel(false);
        let play_a_track = BackendCommand::PlayContext {
            tracks: vec![favorite()],
            index: 0,
        };

        for command in [BackendCommand::Pause, play_a_track] {
            while received.try_recv().is_ok() {}

            worker.handle_command(command, &mut shutdown).await;

            let mut prompts = 0;
            while let Ok(event) = received.try_recv() {
                match event {
                    BackendEvent::Error(error) | BackendEvent::TrackFailed { error, .. } => {
                        panic!("unexpected error: {error}")
                    }
                    event if is_playback_sign_in_prompt(&event) => prompts += 1,
                    _ => {}
                }
            }
            assert_eq!(prompts, 1);
        }
    }

    #[tokio::test]
    async fn blocking_store_runs_operations_off_the_async_thread() {
        let caller = std::thread::current().id();
        let store = BlockingStore::from_store(Store::in_memory().unwrap());

        let worker = store
            .call(|_| Ok(std::thread::current().id()))
            .await
            .unwrap();

        assert_ne!(worker, caller);
    }

    #[tokio::test]
    async fn cancelling_a_store_call_does_not_lose_or_reorder_the_store() {
        let store = BlockingStore::from_store(Store::in_memory().unwrap());
        let first_store = store.clone();
        let first = tokio::spawn(async move {
            first_store
                .call(|store| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    store.set_spotify_client_id("first")
                })
                .await
        });
        tokio::task::yield_now().await;
        first.abort();

        store
            .call(|store| store.set_spotify_client_id("second"))
            .await
            .unwrap();
        let client_id = store.call(|store| store.spotify_client_id()).await.unwrap();

        assert_eq!(client_id.as_deref(), Some("second"));
    }

    #[test]
    fn only_incomplete_spotify_favorites_need_catalog_refresh() {
        let legacy = favorite();
        assert!(favorite_needs_catalog_refresh(&legacy));

        let mut complete = legacy.clone();
        complete.artists.push(ArtistRef {
            name: "Artist".into(),
            source_id: Some("artist-id".to_owned()),
            spotify_uri: Some("spotify:artist:artist-id".to_owned()),
        });
        complete.album_ref = Some(AlbumRef {
            name: "Album".into(),
            source_id: Some("album-id".to_owned()),
            spotify_uri: Some("spotify:album:album-id".to_owned()),
            artwork_url: None,
        });
        assert!(!favorite_needs_catalog_refresh(&complete));

        let mut non_spotify = legacy;
        non_spotify.provider = Provider::Tidal;
        assert!(!favorite_needs_catalog_refresh(&non_spotify));
    }

    #[test]
    fn radio_context_starts_with_seed_and_deduplicates_recommendations() {
        let seed = favorite();
        let mut recommendation = favorite();
        recommendation.source_id = "recommendation".to_owned();
        recommendation.spotify_uri = Some("spotify:track:recommendation".to_owned());
        recommendation.title = "Recommendation".into();

        let tracks = build_radio_context(
            seed.clone(),
            vec![seed.clone(), recommendation.clone(), recommendation.clone()],
        )
        .unwrap();

        assert_eq!(tracks, vec![seed, recommendation]);
    }

    #[test]
    fn radio_context_rejects_an_empty_recommendation_set() {
        let seed = favorite();

        assert!(build_radio_context(seed.clone(), vec![seed]).is_err());
    }

    fn queue_track(number: u32) -> Track {
        Track {
            source_id: format!("track-{number}"),
            spotify_uri: Some(format!("spotify:track:{number:0>22}")),
            title: format!("Track {number}").into(),
            duration_ms: 178_835,
            ..favorite()
        }
    }

    fn uri_of(track: &Track) -> String {
        track.spotify_uri.clone().unwrap()
    }

    fn track_id(track: &Track) -> SpotifyUri {
        SpotifyUri::from_uri(&uri_of(track)).unwrap()
    }

    fn loaded(track: &Track, position_ms: u32) -> PlayerCall {
        PlayerCall::Load {
            spotify_uri: uri_of(track),
            playing: true,
            position_ms,
        }
    }

    type Events = tokio::sync::mpsc::UnboundedReceiver<BackendEvent>;

    /// A connected worker whose fake player has just started the first of `tracks`.
    async fn worker_playing(tracks: &[Track]) -> (Worker, Arc<FakePlayer>, BlockingStore, Events) {
        let (mut worker, store, mut received) = signed_out_worker().await;
        let (player, fake) = Playback::fake();
        worker
            .connection
            .adopt(player, &worker.events, &worker.report_sender);
        worker.play_context(tracks.to_vec(), 0).await.unwrap();
        settle_reports(&mut worker).await;
        fake.take_calls();
        drain(&mut received);
        (worker, fake, store, received)
    }

    /// Hands the worker every report its observer has produced so far.
    async fn settle_reports(worker: &mut Worker) {
        loop {
            tokio::task::yield_now().await;
            let Ok(report) = worker.reports.try_recv() else {
                return;
            };
            worker.handle_player_report(report).await;
        }
    }

    /// Emits `event` from the fake player and lets the worker act on it.
    async fn play_out(worker: &mut Worker, fake: &FakePlayer, event: PlayerEvent) {
        fake.emit(event);
        settle_reports(worker).await;
    }

    async fn command(worker: &mut Worker, command: BackendCommand) {
        let (_, mut shutdown) = tokio::sync::watch::channel(false);
        worker.handle_command(command, &mut shutdown).await;
        settle_reports(worker).await;
    }

    /// Waits out the scheduled resume and runs it, returning how long it waited.
    async fn run_scheduled_resume(worker: &mut Worker) -> Duration {
        let due = worker.pending_resume().expect("a resume is scheduled");
        let waited = due - tokio::time::Instant::now();
        tokio::time::sleep_until(due).await;
        worker.resume_interrupted_track();
        settle_reports(worker).await;
        waited
    }

    fn end_of(fake: &FakePlayer, track: &Track) -> PlayerEvent {
        PlayerEvent::EndOfTrack {
            play_request_id: fake.play_request_id(),
            track_id: track_id(track),
        }
    }

    fn unavailable(fake: &FakePlayer, track: &Track) -> PlayerEvent {
        PlayerEvent::Unavailable {
            play_request_id: fake.play_request_id(),
            track_id: track_id(track),
        }
    }

    /// A periodic report, which librespot only sends while it decodes.
    fn decoded_up_to(fake: &FakePlayer, track: &Track, position_ms: u32) -> PlayerEvent {
        PlayerEvent::PositionChanged {
            play_request_id: fake.play_request_id(),
            track_id: track_id(track),
            position_ms,
        }
    }

    async fn saved_position(store: &BlockingStore) -> u32 {
        store.playback_state().await.unwrap().unwrap().position_ms
    }

    fn drain(received: &mut Events) -> Vec<BackendEvent> {
        std::iter::from_fn(|| received.try_recv().ok()).collect()
    }

    fn interrupted_at(events: &[BackendEvent]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|event| match event {
                BackendEvent::TrackInterrupted { position_ms, .. } => Some(*position_ms),
                _ => None,
            })
            .collect()
    }

    fn reports_a_stop(event: &BackendEvent) -> bool {
        matches!(
            event,
            BackendEvent::EndOfTrack { .. }
                | BackendEvent::QueueEnded { .. }
                | BackendEvent::TrackFailed { .. }
        )
    }

    fn failure_of(events: &[BackendEvent]) -> Option<&str> {
        events.iter().find_map(|event| match event {
            BackendEvent::TrackFailed { error, .. } => Some(error.as_str()),
            _ => None,
        })
    }

    /// Plays the first track to 3 s, where the player stops it.
    async fn interrupted_at_three_seconds(
        tracks: &[Track],
    ) -> (Worker, Arc<FakePlayer>, BlockingStore, Events) {
        let (mut worker, fake, store, received) = worker_playing(tracks).await;
        play_out(&mut worker, &fake, decoded_up_to(&fake, &tracks[0], 3_000)).await;
        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;
        (worker, fake, store, received)
    }

    #[tokio::test]
    async fn a_finished_track_advances_the_queue_in_the_backend() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = worker_playing(&tracks).await;

        play_out(
            &mut worker,
            &fake,
            decoded_up_to(&fake, &tracks[0], 178_600),
        )
        .await;
        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;

        assert_eq!(fake.take_calls(), [loaded(&tracks[1], 0)]);
        assert_eq!(worker.queue.index, Some(1));
        assert!(drain(&mut received).iter().any(|event| matches!(
            event,
            BackendEvent::EndOfTrack { spotify_uri } if *spotify_uri == uri_of(&tracks[0])
        )));
    }

    #[tokio::test]
    async fn a_stop_of_another_track_does_not_advance_the_queue() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = worker_playing(&tracks).await;

        play_out(&mut worker, &fake, end_of(&fake, &queue_track(9))).await;

        assert_eq!(fake.take_calls(), []);
        assert_eq!(worker.queue.index, Some(0));
        assert_eq!(worker.queue.state, TrackState::Live);
    }

    #[tokio::test]
    async fn a_stop_from_an_earlier_session_does_not_advance_the_queue() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = worker_playing(&tracks).await;

        worker
            .handle_player_report(PlayerReport {
                session: worker.connection.session - 1,
                play_request_id: fake.play_request_id(),
                event: TrackEvent::Ended {
                    spotify_uri: uri_of(&tracks[0]),
                },
            })
            .await;

        assert_eq!(fake.take_calls(), []);
        assert_eq!(worker.queue.state, TrackState::Live);
    }

    #[tokio::test]
    async fn a_stop_while_a_reconnect_restore_is_pending_does_not_advance_the_queue() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = worker_playing(&tracks).await;
        worker.connection.awaiting_restore = true;

        play_out(&mut worker, &fake, unavailable(&fake, &tracks[0])).await;

        assert_eq!(fake.take_calls(), []);
        assert_eq!(worker.queue.state, TrackState::Live);
    }

    /// librespot reports a stalled download as EndOfTrack. It must not move
    /// the queue, rewind it, or save position 0.
    #[tokio::test(start_paused = true)]
    async fn an_early_end_of_track_resumes_where_it_stopped_instead_of_skipping() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, store, mut received) = interrupted_at_three_seconds(&tracks).await;

        assert_eq!(fake.take_calls(), []);
        assert_eq!(worker.queue.index, Some(0));
        assert_eq!(saved_position(&store).await, 3_000);
        let events = drain(&mut received);
        assert_eq!(interrupted_at(&events), [3_000]);
        assert!(!events.iter().any(reports_a_stop), "{events:?}");

        assert_eq!(
            run_scheduled_resume(&mut worker).await,
            Duration::from_secs(1)
        );
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
        assert_eq!(worker.queue.index, Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_that_fails_after_a_resume_waits_longer_before_the_next() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, store, _) = interrupted_at_three_seconds(&tracks).await;
        run_scheduled_resume(&mut worker).await;
        fake.take_calls();

        play_out(&mut worker, &fake, unavailable(&fake, &tracks[0])).await;

        assert_eq!(
            run_scheduled_resume(&mut worker).await,
            Duration::from_secs(2)
        );
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
        assert_eq!(saved_position(&store).await, 3_000);
    }

    /// Finding: a paused track that failed to load used to come back playing.
    #[tokio::test(start_paused = true)]
    async fn a_paused_track_that_fails_to_load_waits_for_play() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = worker_playing(&tracks).await;
        play_out(&mut worker, &fake, decoded_up_to(&fake, &tracks[0], 3_000)).await;
        command(&mut worker, BackendCommand::Pause).await;
        fake.take_calls();

        play_out(&mut worker, &fake, unavailable(&fake, &tracks[0])).await;

        assert_eq!(worker.pending_resume(), None);
        assert!(interrupted_at(&drain(&mut received)).is_empty());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(fake.take_calls(), []);

        command(&mut worker, BackendCommand::Resume).await;
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
    }

    /// librespot keeps retrying a stalled read and reports EndOfTrack again
    /// each time it times out.
    #[tokio::test(start_paused = true)]
    async fn a_repeated_stop_does_not_spend_another_attempt() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = interrupted_at_three_seconds(&tracks).await;
        let first_due = worker.pending_resume();

        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;

        assert_eq!(worker.pending_resume(), first_due);
        assert_eq!(interrupted_at(&drain(&mut received)), [3_000]);
        assert_eq!(
            run_scheduled_resume(&mut worker).await,
            Duration::from_secs(1)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_from_before_the_resume_is_ignored() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;
        let stalled_request = fake.play_request_id();
        tokio::time::sleep_until(worker.pending_resume().unwrap()).await;
        worker.resume_interrupted_track();

        // The stalled read times out again before librespot gets to the load.
        worker
            .handle_player_report(PlayerReport {
                session: worker.connection.session,
                play_request_id: stalled_request,
                event: TrackEvent::Ended {
                    spotify_uri: uri_of(&tracks[0]),
                },
            })
            .await;
        settle_reports(&mut worker).await;

        assert_eq!(worker.pending_resume(), None);
        assert_eq!(
            worker.queue.state,
            TrackState::Resumed {
                attempts: 1,
                from_ms: 3_000
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_after_the_listener_paused_does_not_start_the_music() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;
        command(&mut worker, BackendCommand::Pause).await;
        fake.take_calls();

        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;
        tokio::time::sleep(Duration::from_secs(10)).await;

        assert_eq!(worker.pending_resume(), None);
        assert_eq!(fake.take_calls(), []);
    }

    /// Finding: once the resume had fired the interface still read paused,
    /// and a reconnect restored that.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_after_a_resume_fired_keeps_playing() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;
        run_scheduled_resume(&mut worker).await;
        fake.take_calls();
        worker.connection.awaiting_restore = true;

        worker.restore_playback(3_000, false).await.unwrap();

        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_resumes_an_interrupted_track_only_once() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = interrupted_at_three_seconds(&tracks).await;
        worker.connection.awaiting_restore = true;
        assert_eq!(worker.pending_resume(), None);
        drain(&mut received);

        worker.restore_playback(3_000, false).await.unwrap();

        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
        assert_eq!(worker.pending_resume(), None);
        assert!(
            drain(&mut received)
                .iter()
                .any(|event| matches!(event, BackendEvent::PlaybackRestored { playing: true, .. }))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn seeking_an_interrupted_track_moves_where_it_resumes() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;

        command(&mut worker, BackendCommand::Seek(60_000)).await;

        run_scheduled_resume(&mut worker).await;
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 60_000)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_track_that_recovers_by_itself_is_playing_again() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = interrupted_at_three_seconds(&tracks).await;
        drain(&mut received);

        play_out(&mut worker, &fake, decoded_up_to(&fake, &tracks[0], 3_250)).await;

        assert_eq!(worker.queue.state, TrackState::Live);
        assert_eq!(worker.pending_resume(), None);
        assert!(drain(&mut received).iter().any(|event| matches!(
            event,
            BackendEvent::Playing { spotify_uri } if *spotify_uri == uri_of(&tracks[0])
        )));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(fake.take_calls(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn playing_on_after_a_resume_earns_fresh_attempts() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;
        run_scheduled_resume(&mut worker).await;
        let before_recovery = worker.queue.state;

        play_out(&mut worker, &fake, decoded_up_to(&fake, &tracks[0], 8_000)).await;
        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;

        assert!(matches!(before_recovery, TrackState::Resumed { .. }));
        assert_eq!(
            run_scheduled_resume(&mut worker).await,
            Duration::from_secs(1)
        );
        assert_eq!(
            fake.take_calls(),
            [loaded(&tracks[0], 3_000), loaded(&tracks[0], 8_000)]
        );
    }

    /// Fails the current track `times` times, resuming after each failure
    /// that leaves an attempt.
    async fn fail_repeatedly(worker: &mut Worker, fake: &FakePlayer, track: &Track, times: usize) {
        for _ in 0..times {
            play_out(worker, fake, unavailable(fake, track)).await;
            if worker.pending_resume().is_some() {
                run_scheduled_resume(worker).await;
            }
        }
    }

    /// Finding: skipping after the retries walked the whole queue through a
    /// long outage, a track every few seconds.
    #[tokio::test(start_paused = true)]
    async fn a_track_that_played_is_held_where_it_stopped_once_retries_run_out() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, store, mut received) = worker_playing(&tracks).await;
        play_out(&mut worker, &fake, decoded_up_to(&fake, &tracks[0], 42_000)).await;

        fail_repeatedly(&mut worker, &fake, &tracks[0], 4).await;

        assert_eq!(
            fake.take_calls(),
            [
                loaded(&tracks[0], 42_000),
                loaded(&tracks[0], 42_000),
                loaded(&tracks[0], 42_000)
            ]
        );
        assert_eq!(worker.pending_resume(), None);
        assert_eq!(worker.queue.index, Some(0));
        assert_eq!(saved_position(&store).await, 42_000);
        assert_eq!(failure_of(&drain(&mut received)), Some(TRACK_STALLED));

        command(&mut worker, BackendCommand::Resume).await;
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 42_000)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_track_that_never_played_is_skipped_once_retries_run_out() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, mut received) = worker_playing(&tracks).await;

        fail_repeatedly(&mut worker, &fake, &tracks[0], 4).await;

        assert_eq!(fake.take_calls().last(), Some(&loaded(&tracks[1], 0)));
        assert_eq!(worker.queue.index, Some(1));
        assert_eq!(failure_of(&drain(&mut received)), Some(TRACK_UNPLAYABLE));
    }

    #[tokio::test(start_paused = true)]
    async fn the_decoded_length_decides_whether_a_track_finished() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = worker_playing(&tracks).await;
        worker
            .handle_player_report(PlayerReport {
                session: worker.connection.session,
                play_request_id: fake.play_request_id(),
                event: TrackEvent::Duration {
                    spotify_uri: uri_of(&tracks[0]),
                    duration_ms: 120_000,
                },
            })
            .await;

        play_out(
            &mut worker,
            &fake,
            decoded_up_to(&fake, &tracks[0], 119_800),
        )
        .await;
        play_out(&mut worker, &fake, end_of(&fake, &tracks[0])).await;

        assert_eq!(fake.take_calls(), [loaded(&tracks[1], 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn previous_on_an_interrupted_first_track_restarts_it() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, store, _) = interrupted_at_three_seconds(&tracks).await;

        command(&mut worker, BackendCommand::Previous).await;

        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 0)]);
        assert_eq!(worker.queue.state, TrackState::Live);
        assert_eq!(worker.pending_resume(), None);
        assert_eq!(saved_position(&store).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn skipping_ahead_cancels_a_scheduled_resume() {
        let tracks = [queue_track(1), queue_track(2)];
        let (mut worker, fake, _, _) = interrupted_at_three_seconds(&tracks).await;

        command(&mut worker, BackendCommand::Next).await;

        assert_eq!(worker.pending_resume(), None);
        assert_eq!(fake.take_calls(), [loaded(&tracks[1], 0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_worker_loop_resumes_an_interrupted_track_on_its_timer() {
        let tracks = [queue_track(1), queue_track(2)];
        let (worker, fake, _, _received) = interrupted_at_three_seconds(&tracks).await;
        let (_commands, command_receiver) = tokio::sync::mpsc::channel(1);
        let (_controls, control_receiver) = tokio::sync::mpsc::channel(1);
        let (_volume, volume) = tokio::sync::watch::channel(0.5);
        let (_shutdown, shutdown) = tokio::sync::watch::channel(false);
        let serving = tokio::spawn(serve(
            worker,
            command_receiver,
            control_receiver,
            volume,
            shutdown,
        ));

        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(fake.take_calls(), []);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fake.take_calls(), [loaded(&tracks[0], 3_000)]);
        serving.abort();
    }

    #[tokio::test]
    async fn play_is_held_only_while_the_session_is_connecting() {
        let mut connection = PlaybackConnection::default();
        assert!(!connection.is_connecting());

        connection.connect = Some(tokio::spawn(std::future::pending()));
        assert!(connection.is_connecting());
        connection.hold_play(vec![favorite()], 0);
        assert!(connection.pending_play.is_some());

        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        connection.fail_pending_play(&"no network", &events);
        assert!(connection.pending_play.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(BackendEvent::TrackFailed { spotify_uri, .. }) if spotify_uri == "spotify:track:track-id"
        ));
        assert!(matches!(
            received.try_recv(),
            Ok(BackendEvent::PlaybackSettled)
        ));
        connection.abort_attempts();
    }
}
