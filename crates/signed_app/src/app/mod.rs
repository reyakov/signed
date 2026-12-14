mod placeholder;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
};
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
use crate::relays::RelaysView;
use crate::repo::RepoDetailView;
use crate::shared::log_dropped;
use crate::titlebar::{CreateRepository, REPOSITORY_KEY_CONTEXT, SwitchRepository, TitlebarView};

/// An item of a repository to open from outside its detail panel.
pub enum RepoItem {
    Issue(EventId),
    PullRequest(EventId),
    Patch,
}

pub struct AppRoot {
    panels: Entity<PanelStack>,
    titlebar: Entity<TitlebarView>,
    appearance: AppearanceMode,
    _subscriptions: Vec<Subscription>,
}

impl AppRoot {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        TitlebarView::bind_keys(cx);

        let app = cx.weak_entity();
        let panels = cx.new(|cx| PanelStack::new("signed-panel", cx));
        let titlebar = cx.new(|cx| TitlebarView::new(app.clone(), window, cx));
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

    /// Opens the relays panel in the main stack.
    pub(crate) fn open_relays(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        RelaysView::open(&self.panels, window, cx);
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

impl Render for AppRoot {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo_tabs = PanelStack::main_tabs(self.panels.clone(), cx);
        let repository_switcher = self.titlebar.read(cx).repository_switcher();
        let user_menu = self
            .titlebar
            .update(cx, |titlebar, cx| titlebar.render_user_menu(cx));

        let on_create = self.titlebar.read(cx).on_create();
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
