mod placeholder;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui_updater::{UpdateStatus, Updater};
use nostr::prelude::{EventId, PublicKey};
use settings::{AppearanceMode, SettingsStore};
use signed_core::{Announcement, RepoAddr};
use signed_state::{Backend, BackendEvent, RepoStore};
use ui::button::{Button, ButtonVariant};
use ui::common::{h_flex, v_flex};
use ui::icons::IconRole;
use ui::layout::panel::{PanelSlot, PanelStack};
use ui::layout::root::{Root, RootContext as _};
use ui::layout::titlebar::Titlebar;
#[cfg(not(target_arch = "wasm32"))]
use ui::menu::{Menu, MenuItem};
use ui::theme::{ThemeEngine, ThemeVariant};
use ui::toast::Toast;
use ui::tooltip::Tooltip;

use crate::app::placeholder::PlaceholderView;
use crate::explore::ExploreView;
use crate::identity::import::ImportDialog;
use crate::identity::onboarding::OnboardingDialog;
use crate::identity::passphrase::PassphraseDialog;
use crate::inbox::InboxView;
use crate::issues::detail::IssueDetailView;
use crate::profile::ProfileView;
use crate::pull_requests::PullRequestDetailView;
use crate::repo::RepoDetailView;
use crate::shared::log_dropped;
use crate::titlebar::{CreateRepository, REPOSITORY_KEY_CONTEXT, SwitchRepository, TitlebarView};
#[cfg(not(target_arch = "wasm32"))]
use crate::updater::ReleaseSource;

/// An item of a repository to open from outside its detail panel.
pub enum RepoItem {
    Issue(EventId),
    PullRequest(EventId),
    Patch,
}

pub struct AppRoot {
    panels: Entity<PanelStack>,
    titlebar: Entity<TitlebarView>,
    #[cfg(not(target_arch = "wasm32"))]
    /// `None` where the app must not update itself, such as a development build.
    updater: Option<Entity<Updater>>,
    #[cfg(not(target_arch = "wasm32"))]
    updater_menu_open: bool,
    #[cfg(not(target_arch = "wasm32"))]
    /// Set once the user opens the update menu or asks for a check.
    updater_alerts: bool,
    #[cfg(not(target_arch = "wasm32"))]
    /// Whether the next settled status answers a check the user asked for.
    updater_result_pending: bool,
    appearance: AppearanceMode,
    _subscriptions: Vec<Subscription>,
}

impl AppRoot {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        TitlebarView::bind_keys(cx);

        let app = cx.weak_entity();
        #[cfg(not(target_arch = "wasm32"))]
        let updates = ReleaseSource::new();
        #[cfg(not(target_arch = "wasm32"))]
        let check_updates = updates.is_some();
        #[cfg(target_arch = "wasm32")]
        let check_updates = false;

        let panels = cx.new(|cx| PanelStack::new("signed-panel", cx));
        let titlebar = cx.new(|cx| TitlebarView::new(app.clone(), check_updates, window, cx));
        let empty = cx.new(|_| PlaceholderView::new("Select a repository"));

        panels.update(cx, |panels, cx| {
            panels.set_empty(empty, None, cx);
        });

        let backend = Backend::global(cx);
        let settings = SettingsStore::global(cx);

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(
            &backend,
            window,
            |_this, _backend, event, window, cx| {
                match event {
                    BackendEvent::PassphraseRequired => {
                        let dialog = PassphraseDialog::new(cx);
                        cx.open_dialog(dialog);
                    }
                    BackendEvent::Error(message) => {
                        cx.toast(Toast::new(message).icon(IconRole::Warning));
                    }
                    BackendEvent::SignerChanged => {
                        cx.defer_in(window, |this, window, cx| {
                            this.panels.update(cx, |panels, cx| panels.clear(cx));
                            ExploreView::open(&this.panels, cx.weak_entity(), window, cx);
                        });
                    }
                    _ => {}
                };
            },
        ));

        subscriptions.push(cx.observe(&settings, |this, store, cx| {
            let appearance = store.read(cx).settings().appearance;
            if appearance != this.appearance {
                this.appearance = appearance;
                Self::apply_appearance_mode(appearance, cx);
            }
        }));

        #[cfg(not(target_arch = "wasm32"))]
        let updater = updates.map(|(source, config)| {
            let updater = cx.new(|cx| Updater::new(source, config, cx));
            subscriptions.push(cx.observe(&updater, |this, updater, cx| {
                this.report_check(&updater, cx);
            }));
            updater.update(cx, |updater, cx| {
                updater.check(cx);
            });
            updater
        });

        let backend_deferred = backend.clone();
        cx.defer_in(window, move |this, window, cx| {
            if backend_deferred.read(cx).passphrase_required() {
                let dialog = PassphraseDialog::new(cx);
                cx.open_dialog(dialog);
            }
            this.panels.update(cx, |panels, cx| panels.clear(cx));
            ExploreView::open(&this.panels, cx.weak_entity(), window, cx);
        });

        Self {
            panels,
            titlebar,
            #[cfg(not(target_arch = "wasm32"))]
            updater,
            #[cfg(not(target_arch = "wasm32"))]
            updater_menu_open: false,
            #[cfg(not(target_arch = "wasm32"))]
            updater_alerts: false,
            #[cfg(not(target_arch = "wasm32"))]
            updater_result_pending: false,
            appearance: settings.read(cx).settings().appearance,
            _subscriptions: subscriptions,
        }
    }

    /// Builds the window root with the app shell inside it.
    pub fn mount(window: &mut Window, cx: &mut App) -> Entity<Root> {
        let root = cx.new(|cx| Root::new(window, cx));
        let content = cx.new(|cx| AppRoot::new(window, cx));

        root.update(cx, |root, cx| {
            root.set_content(content, cx);
        });

        root
    }

    /// Applies one appearance mode to the kit theme.
    pub fn apply_appearance_mode(mode: AppearanceMode, cx: &mut App) {
        match mode {
            AppearanceMode::System => ThemeEngine::follow_system(cx),
            AppearanceMode::Light => ThemeEngine::set_mode_override(Some(ThemeVariant::Light), cx),
            AppearanceMode::Dark => ThemeEngine::set_mode_override(Some(ThemeVariant::Dark), cx),
        }
    }

    /// The panel stack: the main stack, the split stack, and the divider between them.
    pub fn panels(&self) -> &Entity<PanelStack> {
        &self.panels
    }

    /// Opens a repository as the main panel, keyed by its address.
    pub(crate) fn open_repo_panel(
        &mut self,
        addr: &RepoAddr,
        hint: Option<&Announcement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = SharedString::from(format!("repo:{addr}"));
        let addr = addr.clone();
        let hint = hint.cloned();
        let workspace = cx.weak_entity();

        self.panels.update(cx, |panels, cx| {
            panels.open(
                PanelSlot::Main,
                id,
                move |window, cx| {
                    let addr = addr.clone();
                    let hint = hint.clone();
                    cx.new(|cx| RepoDetailView::new(workspace.clone(), addr, hint, window, cx))
                },
                window,
                cx,
            );
        });
    }

    /// Opens an issue or pull request using a store built here.
    pub(crate) fn open_repo_item(
        &mut self,
        addr: &RepoAddr,
        hint: Option<&Announcement>,
        item: RepoItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match item {
            RepoItem::Issue(issue_id) => {
                let store = cx.new(|cx| RepoStore::new(addr.clone(), hint.cloned(), cx));
                IssueDetailView::open(&self.panels, store, issue_id, window, cx);
            }
            RepoItem::PullRequest(pr_id) => {
                let store = cx.new(|cx| RepoStore::new(addr.clone(), hint.cloned(), cx));
                PullRequestDetailView::open(
                    &self.panels,
                    &cx.weak_entity(),
                    store,
                    pr_id,
                    window,
                    cx,
                );
            }
            // Opening a patch series directly is not a feature.
            RepoItem::Patch => {}
        }
    }

    /// Opens a user's profile in the main stack, keyed by their public key.
    pub(crate) fn open_profile(
        &mut self,
        public_key: PublicKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        ProfileView::open(&self.panels, cx.weak_entity(), public_key, window, cx);
    }

    /// Opens the dialog that imports an identity from a secret.
    pub(crate) fn open_import_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let dialog = ImportDialog::new(cx);
        cx.open_dialog(dialog);
    }

    /// Opens the dialog that creates an identity.
    pub(crate) fn open_onboarding_dialog(&mut self, cx: &mut Context<Self>) {
        let dialog = OnboardingDialog::new(cx);
        cx.open_dialog(dialog);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Checks for updates on the user's request and reports the outcome as a toast.
    pub(crate) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        let Some(updater) = &self.updater else {
            return;
        };

        let status = updater.read(cx).status().clone();
        if status.is_busy() {
            return;
        }

        self.updater_alerts = true;

        match status {
            UpdateStatus::Staged(version) => {
                // The staged release is already newer than anything a check could find.
                cx.toast(
                    Toast::new(format!(
                        "Version {version} is installed and starts on the next launch"
                    ))
                    .icon(IconRole::Refresh),
                );
            }
            _ => {
                self.updater_result_pending = true;
                updater.update(cx, |updater, cx| {
                    updater.check(cx);
                });
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Toasts the outcome of a check the user asked for.
    fn report_check(&mut self, updater: &Entity<Updater>, cx: &mut Context<Self>) {
        if !self.updater_result_pending {
            return;
        }

        let status = updater.read(cx).status().clone();
        if status.is_busy() {
            return;
        }

        self.updater_result_pending = false;

        let toast = match status {
            UpdateStatus::Available(version) => {
                Toast::new(format!("Version {version} is available")).icon(IconRole::Download)
            }
            UpdateStatus::UpToDate => Toast::new("Signed is up to date").icon(IconRole::Check),
            UpdateStatus::Errored(error) => Toast::new(error.message()).icon(IconRole::Warning),
            _ => return,
        };

        cx.toast(toast);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The titlebar's update control.
    fn render_updater(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let updater = self.updater.as_ref()?;
        let status = updater.read(cx).status().clone();
        let available = updater.read(cx).available().cloned();

        let (asset_url, release_url) = available.as_ref().map_or((None, None), |release| {
            (Some(release.asset.url.clone()), release.release_url.clone())
        });

        let version = available
            .as_ref()
            .map_or_else(String::new, |release| release.version.to_string());

        let updater = updater.downgrade();
        let app = cx.weak_entity();

        let (icon, label, tooltip, items): (IconRole, String, String, Vec<MenuItem>) = match &status
        {
            UpdateStatus::Idle | UpdateStatus::Checking | UpdateStatus::UpToDate => {
                return None;
            }
            UpdateStatus::Errored(_) if !self.updater_alerts => return None,
            UpdateStatus::Available(version) => (
                IconRole::Download,
                "Update available".into(),
                format!("Version {version} is available"),
                vec![
                    MenuItem::new(if cfg!(windows) {
                        "Download update"
                    } else {
                        "Install update"
                    })
                    .icon(IconRole::Download)
                    .handler({
                        let updater = updater.clone();
                        move |_, cx| match asset_url.as_deref() {
                            Some(url) if cfg!(windows) => cx.open_url(url),
                            None if cfg!(windows) => {}
                            _ => log_dropped(updater.update(cx, |updater, cx| {
                                updater.download_and_install(cx);
                            })),
                        }
                    }),
                    MenuItem::separator(),
                ]
                .into_iter()
                .chain(release_url.clone().map(|url| {
                    MenuItem::new("Release notes").handler(move |_, cx| cx.open_url(&url))
                }))
                .collect(),
            ),
            UpdateStatus::Downloading { downloaded, total } => (
                IconRole::Download,
                format!("Downloading {}", download_progress(*downloaded, *total)),
                format!("Downloading version {version}"),
                vec![MenuItem::new("Cancel download").handler({
                    let updater = updater.clone();
                    move |_, cx| {
                        log_dropped(updater.update(cx, |updater, cx| updater.cancel(cx)));
                    }
                })],
            ),
            UpdateStatus::Installing => (
                IconRole::Download,
                "Installing…".into(),
                format!("Installing version {version}"),
                vec![MenuItem::new("Installing the update…").disabled(true)],
            ),
            UpdateStatus::Staged(version) => (
                IconRole::Refresh,
                "Restart to update".into(),
                format!("Version {version} starts on the next launch"),
                vec![
                    MenuItem::new("Restart now")
                        .icon(IconRole::Refresh)
                        .handler({
                            let updater = updater.clone();
                            move |_, cx| {
                                log_dropped(updater.update(cx, |updater, cx| updater.restart(cx)));
                            }
                        }),
                ],
            ),
            UpdateStatus::Errored(error) => (
                IconRole::Warning,
                "Update failed".into(),
                error.message().to_owned(),
                vec![
                    MenuItem::new("Try again").icon(IconRole::Refresh).handler({
                        let app = app.clone();
                        move |_, cx| {
                            log_dropped(app.update(cx, |root, cx| root.check_for_updates(cx)));
                        }
                    }),
                    MenuItem::separator(),
                ]
                .into_iter()
                .chain(asset_url.clone().or(release_url.clone()).map(|url| {
                    MenuItem::new("Download manually").handler(move |_, cx| cx.open_url(&url))
                }))
                .collect(),
            ),
            _ => return None,
        };

        Some(
            Menu::new("updater-menu")
                .open(self.updater_menu_open)
                .on_change(cx.processor(|this, open: bool, _, cx| {
                    this.updater_menu_open = open;
                    this.updater_alerts = true;
                    cx.notify();
                }))
                .trigger(move |_, _| {
                    Button::new("updater-trigger")
                        .icon(icon)
                        .label(label.clone())
                        .variant(ButtonVariant::Ghost)
                        .tooltip(Tooltip::text(tooltip.clone()))
                })
                .items(move |_, _| items.clone())
                .into_any_element(),
        )
    }

    /// The browser cannot update itself.
    #[cfg(target_arch = "wasm32")]
    fn render_updater(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }

    /// The titlebar's create-repository control.
    #[cfg(not(target_arch = "wasm32"))]
    fn render_create_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(
            Button::new("add-repo")
                .icon(IconRole::Plus)
                .variant(ButtonVariant::Ghost)
                .fully_rounded(true)
                .tooltip(Tooltip::text("Create repository"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.titlebar.update(cx, |titlebar, cx| {
                        titlebar.open_create(window, cx);
                    });
                }))
                .into_any_element(),
        )
    }

    /// The browser has no local worktree to create a repository in.
    #[cfg(target_arch = "wasm32")]
    fn render_create_button(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The download's completion as a percentage, or an ellipsis while the size is unknown.
fn download_progress(downloaded: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => format!("{}%", downloaded * 100 / total),
        _ => "...".to_owned(),
    }
}

impl Render for AppRoot {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo_tabs = PanelStack::main_tabs(self.panels.clone(), cx);
        let repository_switcher = self.titlebar.read(cx).repository_switcher();
        let user_menu = self
            .titlebar
            .update(cx, |titlebar, cx| titlebar.render_user_menu(cx));

        let on_create = self.titlebar.read(cx).on_create();
        let updater = self.render_updater(cx);
        let create_button = self.render_create_button(cx);

        div()
            .relative()
            .size_full()
            .key_context(REPOSITORY_KEY_CONTEXT)
            .on_action(cx.listener(|this, action: &SwitchRepository, window, cx| {
                let titlebar = this.titlebar.downgrade();
                let index = action.index;
                window.defer(cx, move |window, cx| {
                    log_dropped(titlebar.update(cx, |titlebar, cx| {
                        titlebar.activate_shortcut(index, window, cx);
                    }));
                });
            }))
            .when_some(on_create, |shell, on_create| {
                shell.on_action(move |_: &CreateRepository, window, cx| on_create(window, cx))
            })
            .child(
                v_flex()
                    .size_full()
                    .overflow_hidden()
                    .child(
                        Titlebar::new("signed-titlebar")
                            .prefix(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("open-explore")
                                            .icon(IconRole::Grid)
                                            .variant(ButtonVariant::Ghost)
                                            .fully_rounded(true)
                                            .tooltip(Tooltip::text("Explore repositories"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                ExploreView::open(
                                                    &this.panels,
                                                    cx.weak_entity(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(repository_switcher),
                            )
                            .tab_bar(
                                h_flex()
                                    .gap_1()
                                    .when_some(repo_tabs, |bar, tabs| bar.child(tabs)),
                            )
                            .suffix(
                                h_flex()
                                    .gap_1()
                                    .when_some(updater, |bar, updater| bar.child(updater))
                                    .when_some(create_button, |bar, button| bar.child(button))
                                    .child(
                                        Button::new("open-inbox")
                                            .icon(IconRole::Bell)
                                            .variant(ButtonVariant::Ghost)
                                            .fully_rounded(true)
                                            .tooltip(Tooltip::text("Inbox"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                InboxView::open_panel(
                                                    &this.panels,
                                                    cx.weak_entity(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .when_some(user_menu, |bar, menu| bar.child(menu)),
                            ),
                    )
                    .child(self.panels.clone()),
            )
    }
}
