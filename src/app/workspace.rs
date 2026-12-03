use super::*;

use chrome::ToolbarEvent;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::FocusTrapElement as _;
use router::Router;

/// The window's root: it owns where the listener is, composes the views around
/// the current page, and carries the failures and notices that outlive any one
/// of them. Everything it shows is a view entity of its own.
pub(super) struct Workspace {
    pub(super) router: Router,
    pub(super) last_error: Option<SharedString>,
    pub(super) action_notice: Option<SharedString>,
    pub(super) radio_request_id: u64,
    pub(super) pending_radio_request: Option<u64>,
    pub(super) player: Entity<player::Player>,
    pub(super) session: Entity<session::Session>,
    pub(super) library: Entity<library::Library>,
    pub(super) liked_songs: Entity<library_pages::LibraryTracksPage>,
    pub(super) favorites: Entity<library_pages::LibraryTracksPage>,
    pub(super) recent: Entity<library_pages::LibraryTracksPage>,
    pub(super) playlists: Entity<library_pages::PlaylistsPage>,
    pub(super) search: Entity<catalog::SearchPage>,
    pub(super) playlist: Entity<catalog::PlaylistPage>,
    pub(super) artist: Entity<catalog::ArtistPage>,
    pub(super) album: Entity<catalog::AlbumPage>,
    pub(super) settings: Entity<settings::Settings>,
    pub(super) sidebar: Entity<sidebar::Sidebar>,
    pub(super) toolbar: Entity<chrome::Toolbar>,
    pub(super) player_bar: Entity<player_bar::PlayerBar>,
    pub(super) queue_drawer: Entity<player_bar::QueueDrawer>,
    pub(super) focus_handle: FocusHandle,
    playback_sign_in_focus: FocusHandle,
    playback_sign_in_action_focus: FocusHandle,
    playback_sign_in_logout_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let preferences = services::AppServices::preferences(cx);
        let focus_handle = cx.focus_handle();
        appearance::Appearance::attach(window, cx);
        let appearance_subscription = cx.observe_window_appearance(window, |this, window, cx| {
            this.update_system_appearance(window, cx);
        });
        // Coming back to the app is when staleness gets noticed. The check
        // costs two head requests behind the staleness window and the
        // rate-limit gate, so it is safe to run on every activation.
        let activation_subscription = cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                services::AppServices::library(cx).update(cx, |library, cx| library.revalidate(cx));
            }
        });
        let mut subscriptions = vec![appearance_subscription, activation_subscription];
        window.focus(&focus_handle, cx);
        let player = services::AppServices::player(cx);
        subscriptions.push(cx.subscribe(
            &player,
            |this, _, _: &player::PlaybackUnavailable, cx| {
                this.last_error = Some(SharedString::new_static(BACKEND_UNAVAILABLE));
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &player,
            window,
            |this, _, _: &player::PlaybackSignInChanged, window, cx| {
                this.focus_playback_sign_in(window, cx);
                cx.notify();
            },
        ));
        let session = services::AppServices::session(cx);
        subscriptions.push(cx.subscribe_in(
            &session,
            window,
            |this, _, event: &session::SessionEvent, window, cx| {
                this.handle_session_event(event, window, cx)
            },
        ));
        let library = services::AppServices::library(cx);
        subscriptions.push(
            cx.subscribe(&library, |this, _, _: &library::LibraryLoaded, cx| {
                this.last_error = None;
                cx.notify();
            }),
        );
        let backend = services::AppServices::backend(cx);
        let library_page = |section, cx: &mut Context<Self>| {
            cx.new(|cx| library_pages::LibraryTracksPage::new(section, cx))
        };
        let liked_songs = library_page(LibrarySection::LikedSongs, cx);
        let favorites = library_page(LibrarySection::Favorites, cx);
        let recent = library_page(LibrarySection::Recent, cx);
        let playlists = cx.new(library_pages::PlaylistsPage::new);
        let search = cx.new(|cx| catalog::SearchPage::new(backend.clone(), cx));
        let playlist = cx.new(|cx| catalog::PlaylistPage::new(backend.clone(), cx));
        let artist = cx.new(|cx| catalog::ArtistPage::new(backend.clone(), cx));
        let album = cx.new(|cx| catalog::AlbumPage::new(backend.clone(), cx));
        subscriptions.extend([
            cx.subscribe(&liked_songs, Workspace::handle_page_event),
            cx.subscribe(&favorites, Workspace::handle_page_event),
            cx.subscribe(&recent, Workspace::handle_page_event),
            cx.subscribe(&playlists, Workspace::handle_page_event),
            cx.subscribe(&search, Workspace::handle_page_event),
            cx.subscribe(&playlist, Workspace::handle_page_event),
            cx.subscribe(&artist, Workspace::handle_page_event),
            cx.subscribe(&album, Workspace::handle_page_event),
        ]);
        let settings = cx.new(|cx| settings::Settings::new(window, cx));
        subscriptions.push(cx.subscribe_in(
            &settings,
            window,
            |this, _, event: &settings::SettingsEvent, window, cx| match event {
                settings::SettingsEvent::RequestAppChange => this.request_spotify_app_change(cx),
                settings::SettingsEvent::SetTheme(preference) => {
                    this.set_theme_preference(*preference, window, cx)
                }
                settings::SettingsEvent::SetAutoplay(autoplay) => {
                    // The backend reads this preference from disk, so a
                    // failed save means the toggle would lie about what
                    // playback will actually do.
                    let result = services::AppServices::set_autoplay(*autoplay, cx);
                    let result = services::require_settings_storage(result);
                    if let Some(error) = services::preference_save_error("autoplay", result) {
                        this.last_error = Some(error);
                    }
                    cx.notify();
                }
                settings::SettingsEvent::SetMascot(mascot) => {
                    let result = services::AppServices::set_mascot(*mascot, cx);
                    let result = services::require_settings_storage(result);
                    if let Some(error) = services::preference_save_error("mascot", result) {
                        this.last_error = Some(error);
                        let mascot = services::AppServices::preferences(cx).mascot;
                        this.settings.update(cx, |settings, cx| {
                            settings.sync_mascot(mascot, window, cx);
                        });
                    }
                    this.player_bar.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            },
        ));
        let sidebar = cx.new(|cx| sidebar::Sidebar::new(preferences.sidebar_collapsed, cx));
        subscriptions.push(
            cx.subscribe(
                &sidebar,
                |this, _, event: &sidebar::SidebarEvent, cx| match event {
                    sidebar::SidebarEvent::Navigate(route) => this.navigate(*route, cx),
                    sidebar::SidebarEvent::OpenPlaylist { playlist, origin } => {
                        this.load_playlist(playlist.clone(), cx);
                        this.open_playlist(*origin, cx);
                    }
                    sidebar::SidebarEvent::Failed(error) => {
                        this.last_error = Some(error.clone());
                        cx.notify();
                    }
                },
            ),
        );
        let toolbar = cx.new(|cx| chrome::Toolbar::new(window, cx));
        subscriptions.push(cx.subscribe(
            &toolbar,
            |this, _, event: &ToolbarEvent, cx| match event {
                ToolbarEvent::QueryChanged(query) => {
                    let query = query.clone();
                    this.search
                        .update(cx, |search, cx| search.set_query(query, cx));
                }
                ToolbarEvent::SubmitSearch => this.submit_search(cx),
                ToolbarEvent::Navigate(route) => this.navigate(*route, cx),
                ToolbarEvent::OpenSettings => this.open_settings(cx),
                ToolbarEvent::Connect => {
                    this.session
                        .update(cx, |session, cx| session.set_connecting(cx));
                    this.authenticate(cx);
                }
                ToolbarEvent::Logout => this.logout(cx),
                ToolbarEvent::MenuOpened => this.close_queue(cx),
            },
        ));
        let player_bar = cx.new(|cx| player_bar::PlayerBar::new(cx));
        subscriptions.push(cx.subscribe(&player_bar, Workspace::handle_page_event));
        subscriptions.push(cx.subscribe(
            &player_bar,
            |this, bar, _: &player_bar::ToggleQueue, cx| {
                if bar.read(cx).queue_open() {
                    this.close_account_menu(cx);
                }
                cx.notify();
            },
        ));
        let queue_drawer = cx.new(|cx| player_bar::QueueDrawer::new(cx));
        subscriptions.push(cx.subscribe(
            &queue_drawer,
            |this, _, _: &player_bar::CloseQueue, cx| {
                this.close_queue(cx);
            },
        ));
        Self {
            router: Router::new(),
            last_error: None,
            action_notice: None,
            radio_request_id: 0,
            pending_radio_request: None,
            player,
            session,
            library,
            liked_songs,
            favorites,
            recent,
            playlists,
            search,
            playlist,
            artist,
            album,
            settings,
            sidebar,
            toolbar,
            player_bar,
            queue_drawer,
            focus_handle,
            playback_sign_in_focus: cx.focus_handle(),
            playback_sign_in_action_focus: cx.focus_handle().tab_stop(true),
            playback_sign_in_logout_focus: cx.focus_handle().tab_stop(true),
            _subscriptions: subscriptions,
        }
    }

    /// Keyboard focus goes to the dialog's main action while it is up, and
    /// back to the workspace once playback no longer needs a sign-in.
    fn focus_playback_sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus = match self.player.read(cx).playback_sign_in_state() {
            player::PlaybackSignIn::NotRequired => &self.focus_handle,
            player::PlaybackSignIn::Required | player::PlaybackSignIn::WaitingForBrowser => {
                &self.playback_sign_in_action_focus
            }
        };
        window.focus(focus, cx);
    }

    /// Blocks the workspace until playback has a session again.
    fn playback_sign_in(
        &self,
        palette: CadencePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let waiting = match self.player.read(cx).playback_sign_in_state() {
            player::PlaybackSignIn::NotRequired => return None,
            player::PlaybackSignIn::Required => false,
            player::PlaybackSignIn::WaitingForBrowser => true,
        };
        let sign_in = cx.listener(|this, _, _, cx| {
            this.player
                .update(cx, |player, cx| player.begin_playback_sign_in(cx));
        });
        let (body, main_action) = if waiting {
            (
                "Finish logging in to Spotify in your browser. Cadence continues as soon as you're done.",
                components::pill(
                    palette,
                    "playback-sign-in-retry",
                    "Open browser again",
                    false,
                ),
            )
        } else {
            (
                "Cadence couldn't renew your Spotify playback login. Logging in opens your browser.",
                components::pill(palette, "playback-sign-in", "Log in with Spotify", true),
            )
        };
        let failure = self.player.read(cx).error().filter(|_| !waiting).cloned();
        // Reversed so the main action is first in the Tab order and still
        // sits bottom right.
        let footer = div()
            .mt_6()
            .flex()
            .flex_row_reverse()
            .items_center()
            .justify_between()
            .child(
                main_action
                    .test_support()
                    .track_focus(&self.playback_sign_in_action_focus)
                    .on_click(sign_in),
            )
            .child(
                components::text_button(palette, "playback-sign-in-logout", "Log out")
                    .test_support()
                    .track_focus(&self.playback_sign_in_logout_focus)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.player
                            .update(cx, |player, cx| player.end_playback_sign_in(cx));
                        this.logout(cx);
                    })),
            );
        let dialog = div()
            .w(tokens::DIALOG_WIDTH)
            .p_6()
            .rounded(tokens::PANEL_RADIUS)
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.surface))
            .shadow_lg()
            .child(
                div()
                    .text_size(tokens::STEP_TITLE_TEXT)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(rgb(palette.text_primary))
                    .child("Log in again to play music"),
            )
            .child(
                div()
                    .mt_2p5()
                    .text_size(tokens::BODY_TEXT)
                    .line_height(relative(1.5))
                    .text_color(rgb(palette.text))
                    .child(body),
            )
            .when_some(failure, |dialog, failure| {
                dialog.child(
                    div()
                        .id("playback-sign-in-error")
                        .test_support()
                        .mt_4()
                        .pl_2()
                        .border_l_1()
                        .border_color(rgb(palette.danger))
                        .text_size(tokens::BODY_TEXT)
                        .text_color(rgb(palette.text_primary))
                        .child(failure),
                )
            })
            .when(waiting, |dialog| {
                dialog.child(
                    div()
                        .id("playback-sign-in-waiting")
                        .test_support()
                        .mt_4()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_size(tokens::BODY_TEXT)
                                .text_color(rgb(palette.text_muted))
                                .child("Waiting for browser…"),
                        ),
                )
            })
            .child(footer)
            .focus_trap("playback-sign-in-trap", &self.playback_sign_in_focus);
        Some(
            div()
                .id("playback-sign-in-dialog")
                .test_support()
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.scrim)
                .child(dialog)
                .into_any_element(),
        )
    }

    fn update_system_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if appearance::Appearance::follow_system(window, cx) {
            cx.notify();
        }
    }

    fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        appearance::Appearance::set_preference(preference, window, cx);
        if let Some(result) = services::AppServices::set_theme_preference(preference, cx)
            && let Some(error) = services::preference_save_error("appearance", result)
        {
            self.last_error = Some(error);
        }
        self.close_account_menu(cx);
        cx.notify();
    }

    /// The page for the route the listener is on.
    fn page(&self) -> AnyElement {
        match self.router.route() {
            Route::LikedSongs => self.liked_songs.clone().into_any_element(),
            Route::Favorites => self.favorites.clone().into_any_element(),
            Route::Recent => self.recent.clone().into_any_element(),
            Route::Search => self.search.clone().into_any_element(),
            Route::Playlists => self.playlists.clone().into_any_element(),
            Route::Playlist => self.playlist.clone().into_any_element(),
            Route::Artist => self.artist.clone().into_any_element(),
            Route::Album => self.album.clone().into_any_element(),
            Route::Settings => self.settings.clone().into_any_element(),
        }
    }

    fn action_notice_banner(
        &self,
        palette: CadencePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message = self.action_notice.clone()?;
        Some(components::action_notice_banner(
            palette,
            message,
            cx.listener(|this, _, _, cx| {
                this.action_notice = None;
                cx.notify();
            }),
        ))
    }

    /// Covers the workspace while there is no signed-in session. The sign-in
    /// window carries the actual flow; this only points at it.
    fn signed_out_scrim(&self, palette: CadencePalette, cx: &mut Context<Self>) -> Option<Div> {
        let state = *self.session.read(cx).state();
        let card = div()
            .p_7()
            .rounded_2xl()
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(palette.surface_raised))
            .shadow_lg()
            .flex()
            .flex_col()
            .items_center()
            .gap_3();
        let card = match state {
            ConnectionState::Ready => return None,
            ConnectionState::Starting | ConnectionState::Connecting => {
                card.child(Spinner::new().large()).child(
                    div()
                        .text_size(tokens::BODY_TEXT)
                        .text_color(rgb(palette.text_muted))
                        .child("Connecting to Spotify…"),
                )
            }
            ConnectionState::SetupRequired
            | ConnectionState::AuthorizationRequired
            | ConnectionState::Failed => card
                .child(
                    div()
                        .text_base()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(rgb(palette.text_primary))
                        .child("Signed out of Spotify"),
                )
                .child(
                    div()
                        .text_size(tokens::BODY_TEXT)
                        .text_color(rgb(palette.text_muted))
                        .child("Finish signing in to keep listening."),
                )
                .child(
                    components::pill(palette, "open-sign-in-window", "Open sign-in", true)
                        .h_10()
                        .mt_2()
                        .on_click(cx.listener(|_, _, _, cx| {
                            windows::ensure_onboarding_window(cx);
                        })),
                ),
        };
        Some(
            div()
                .occlude()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(BLOCKING_SCRIM)
                .child(card),
        )
    }

    fn app_change_confirmation(&self, palette: CadencePalette, cx: &mut Context<Self>) -> Div {
        chrome::spotify_app_change_confirmation(
            palette,
            self.session.read(cx).profile().is_some(),
            cx.listener(|this, _, _, cx| this.cancel_spotify_app_change(cx)),
            cx.listener(|this, _, _, cx| this.confirm_spotify_app_change(cx)),
        )
    }
}

// Render derives the window from memory; all I/O stays behind the backend or
// the image cache.
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::Appearance::palette(cx);
        let compact_layout = is_compact_content_layout(window);
        // While the session is not ready the sign-in window shows this
        // confirmation; rendering it here too would double the modal.
        let app_change_open = self.session.read(cx).app_change_confirmation_open()
            && self.session.read(cx).is_ready();
        let action_notice = self.action_notice_banner(palette, cx);

        let scrim = self.signed_out_scrim(palette, cx);
        let playback_sign_in = self.playback_sign_in(palette, cx);
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_compact_layout(compact_layout, cx)
        });
        let route = self.router.route();
        let back_target = self.router.back_target();
        let error = self.last_error.clone();
        self.toolbar.update(cx, |toolbar, cx| {
            toolbar.show(route, back_target, error, cx)
        });

        div()
            .id("cadence-root")
            .key_context(WORKSPACE_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .capture_any_mouse_down(cx.listener(Self::focus_on_pointer_press))
            .on_action(cx.listener(Self::open_search))
            .on_action(cx.listener(Self::close_window))
            .on_action(cx.listener(Self::dismiss_overlay))
            .on_action(cx.listener(Self::toggle_playback))
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, window, cx| {
                    this.player.update(cx, |player, cx| {
                        if player.volume_dragging() {
                            player.drag_volume(event.position.x, window, cx);
                        }
                    });
                }),
            )
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(Self::end_volume_drag),
            )
            .on_mouse_up_out(
                gpui_kit::MouseButton::Left,
                cx.listener(Self::end_volume_drag),
            )
            .on_scroll_wheel(cx.listener(|this, _, _, cx| this.close_track_menus(cx)))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(palette.canvas))
            .font_family("Inter")
            .text_color(rgb(palette.text))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.sidebar.clone())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .bg(rgb(palette.surface))
                            .child(self.toolbar.clone())
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(self.page()),
                            ),
                    )
                    .when(self.player_bar.read(cx).queue_open(), |root| {
                        root.child(self.queue_drawer.clone())
                    }),
            )
            .child(self.player_bar.clone())
            .when_some(scrim, |root, scrim| root.child(deferred(scrim)))
            .when_some(action_notice, |root, notice| root.child(notice))
            .when_some(playback_sign_in, |root, dialog| {
                root.child(deferred(dialog))
            })
            .when(app_change_open, |root| {
                root.child(deferred(self.app_change_confirmation(palette, cx)))
            })
            .into_any_element()
    }
}
