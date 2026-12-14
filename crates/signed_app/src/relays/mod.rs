mod helpers;

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, IntoElement, ParentElement as _,
    Render, ScrollHandle, SharedString, Styled as _, Subscription, Task, Window, div, px,
};
use helpers::{
    RelayDirection, StagedList, matches_default_relays, parse_relay_list, relay_row, section_header,
};
use nostr::prelude::{RelayMetadata, RelayUrl};
use settings::{DEFAULT_BOOTSTRAP_RELAYS, DEFAULT_LOOKUP_RELAYS, Settings, SettingsStore};
use signed_state::{Backend, BackendEvent, RelayStatus};
use ui::alert::{Alert, AlertSeverity, AlertStyle};
use ui::badge::{Badge, BadgeVariant};
use ui::button::{Button, ButtonVariant};
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::icons::{Icon, IconRole};
use ui::input::{Input, InputState, InputStateEvent};
use ui::layout::panel::{Panel, PanelSlot, PanelStack};
use ui::layout::root::RootContext as _;
use ui::scroll_area::ScrollArea;
use ui::segmented::Segmented;
use ui::separator::Separator;
use ui::theme::ActiveTheme as _;
use ui::toast::Toast;
use ui::tooltip::Tooltip;

use crate::shared::labels::ServerInputExt as _;
use crate::shared::log_dropped;

type Nip65Entry = (RelayUrl, RelayDirection);

/// Relay configuration panel covering NIP-65, NIP-34 grasp, GRASP-08 private, lookup, and bootstrap relays.
pub struct RelaysView {
    scroll_handle: ScrollHandle,
    nip65: StagedList<Nip65Entry>,
    nip65_input: Entity<InputState>,
    nip65_new_direction: RelayDirection,
    nip65_task: Option<Task<()>>,
    grasp: StagedList<RelayUrl>,
    grasp_input: Entity<InputState>,
    grasp_task: Option<Task<()>>,
    private: StagedList<RelayUrl>,
    private_input: Entity<InputState>,
    private_task: Option<Task<()>>,
    lookup_input: Entity<InputState>,
    lookup_error: Option<SharedString>,
    bootstrap_input: Entity<InputState>,
    bootstrap_error: Option<SharedString>,
    statuses: HashMap<RelayUrl, RelayStatus>,
    status_task: Option<Task<()>>,
    syncing: bool,
    sync_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RelaysView {
    pub(crate) const PANEL_ID: &'static str = "Relays";

    /// Opens the singleton Relays panel in the main stack.
    pub(crate) fn open(panels: &Entity<PanelStack>, window: &mut Window, cx: &mut App) {
        panels.update(cx, |panels, cx| {
            panels.open(
                PanelSlot::Main,
                Self::PANEL_ID,
                |window, cx| cx.new(|cx| Self::new(window, cx)),
                window,
                cx,
            );
        });
    }

    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let backend = Backend::global(cx);
        let settings_store = SettingsStore::global(cx);

        let (nip65_published, nip65_fallback) = Self::nip65_from_backend(backend.read(cx));
        let (grasp_published, grasp_fallback) =
            Self::grasp_from_backend(backend.read(cx), settings_store.read(cx).settings());
        let (private_published, private_fallback) = Self::private_from_backend(backend.read(cx));

        let nip65_input = InputState::new(cx);
        let grasp_input = InputState::new(cx);
        let private_input = InputState::new(cx);
        let lookup_input = InputState::new(cx);
        let bootstrap_input = InputState::new(cx);

        let mut subscriptions = Vec::new();

        subscriptions.push(
            cx.subscribe(&backend, |this, backend, event, cx| match event {
                BackendEvent::SignerChanged => {
                    this.nip65_task = None;
                    this.grasp_task = None;
                    this.private_task = None;
                    let settings_store = SettingsStore::global(cx);
                    let settings = settings_store.read(cx).settings().clone();
                    let backend_ref = backend.read(cx);

                    let (nip65_pub, nip65_fb) = Self::nip65_from_backend(backend_ref);
                    let (grasp_pub, grasp_fb) = Self::grasp_from_backend(backend_ref, &settings);
                    let (private_pub, private_fb) = Self::private_from_backend(backend_ref);

                    this.nip65.reset(nip65_pub, nip65_fb);
                    this.grasp.reset(grasp_pub, grasp_fb);
                    this.private.reset(private_pub, private_fb);
                    this.refresh_statuses(cx);
                    cx.notify();
                }
                BackendEvent::RelaysChanged => {
                    let settings_store = SettingsStore::global(cx);
                    let settings = settings_store.read(cx).settings().clone();
                    let backend_ref = backend.read(cx);

                    let (nip65_pub, nip65_fb) = Self::nip65_from_backend(backend_ref);
                    let (grasp_pub, grasp_fb) = Self::grasp_from_backend(backend_ref, &settings);

                    this.nip65.sync_from_backend(nip65_pub, nip65_fb);
                    this.grasp.sync_from_backend(grasp_pub, grasp_fb);
                    this.refresh_statuses(cx);
                    cx.notify();
                }
                BackendEvent::PrivateRelaysChanged => {
                    let (private_pub, private_fb) = Self::private_from_backend(backend.read(cx));
                    this.private.sync_from_backend(private_pub, private_fb);
                    this.refresh_statuses(cx);
                    cx.notify();
                }
                BackendEvent::Synced => {
                    this.refresh_statuses(cx);
                }
                _ => {}
            }),
        );

        subscriptions.push(cx.observe(&settings_store, |this, store, cx| {
            let backend = Backend::global(cx);
            let settings = store.read(cx).settings().clone();
            let (grasp_pub, grasp_fb) = Self::grasp_from_backend(backend.read(cx), &settings);
            this.grasp.sync_from_backend(grasp_pub, grasp_fb);
            this.refresh_statuses(cx);
            cx.notify();
        }));

        subscriptions.push(cx.subscribe_in(
            &nip65_input,
            window,
            |this, _, event: &InputStateEvent, window, cx| {
                if matches!(event, InputStateEvent::Submitted) {
                    this.add_nip65_relay(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &grasp_input,
            window,
            |this, _, event: &InputStateEvent, window, cx| {
                if matches!(event, InputStateEvent::Submitted) {
                    this.add_grasp_server(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &private_input,
            window,
            |this, _, event: &InputStateEvent, window, cx| {
                if matches!(event, InputStateEvent::Submitted) {
                    this.add_private_relay(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &lookup_input,
            window,
            |this, _, event: &InputStateEvent, window, cx| {
                if matches!(event, InputStateEvent::Submitted) {
                    this.add_lookup_relay(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &bootstrap_input,
            window,
            |this, _, event: &InputStateEvent, window, cx| {
                if matches!(event, InputStateEvent::Submitted) {
                    this.add_bootstrap_relay(window, cx);
                }
            },
        ));

        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            log_dropped(weak.update(cx, |this, cx| {
                this.refresh(cx);
            }));
        });

        Self {
            scroll_handle: ScrollHandle::new(),
            nip65: StagedList::new(nip65_published, nip65_fallback),
            nip65_input,
            nip65_new_direction: RelayDirection::Both,
            nip65_task: None,
            grasp: StagedList::new(grasp_published, grasp_fallback),
            grasp_input,
            grasp_task: None,
            private: StagedList::new(private_published, private_fallback),
            private_input,
            private_task: None,
            lookup_input,
            lookup_error: None,
            bootstrap_input,
            bootstrap_error: None,
            statuses: HashMap::new(),
            status_task: None,
            syncing: false,
            sync_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn nip65_from_backend(backend: &Backend) -> (Option<Vec<Nip65Entry>>, Vec<Nip65Entry>) {
        let published = backend.has_published_relay_list().then(|| {
            backend
                .relay_list()
                .iter()
                .map(|(url, metadata)| (url.clone(), RelayDirection::from_metadata(*metadata)))
                .collect()
        });
        (published, Vec::new())
    }

    fn grasp_from_backend(
        backend: &Backend,
        settings: &Settings,
    ) -> (Option<Vec<RelayUrl>>, Vec<RelayUrl>) {
        let published = backend
            .has_published_grasp_list()
            .then(|| backend.grasp_servers().to_vec());
        let fallback = parse_relay_list(&settings.grasp_servers.servers());
        (published, fallback)
    }

    fn private_from_backend(backend: &Backend) -> (Option<Vec<RelayUrl>>, Vec<RelayUrl>) {
        (Some(backend.private_git_relays().to_vec()), Vec::new())
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.syncing = true;
        cx.notify();

        let backend = Backend::global(cx);
        let sync = backend.update(cx, |backend, cx| backend.sync_user_relays(cx));

        self.sync_task = Some(cx.spawn(async move |this, cx| {
            if let Err(error) = sync.await {
                log::warn!("failed to sync user relays: {error}");
            }
            log_dropped(this.update(cx, |this, cx| {
                this.syncing = false;
                this.refresh_statuses(cx);
                cx.notify();
            }));
        }));
    }

    fn refresh_statuses(&mut self, cx: &mut Context<Self>) {
        let backend = Backend::global(cx);
        let fetch = backend.read(cx).relay_statuses(cx);

        self.status_task = Some(cx.spawn(async move |this, cx| {
            let statuses = fetch.await;
            log_dropped(this.update(cx, |this, cx| {
                this.statuses = statuses;
                cx.notify();
            }));
        }));
    }

    fn add_nip65_relay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.nip65.saving {
            return;
        }

        let value = self.nip65_input.read(cx).value().trim().to_owned();
        if value.is_empty() {
            return;
        }

        let Some((_, relay)) = value.normalize_server() else {
            self.nip65.error = Some(format!("Invalid relay URL: {value}").into());
            cx.notify();
            return;
        };

        self.nip65_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.nip65.error = None;

        if let Some((_, direction)) = self
            .nip65
            .draft
            .iter_mut()
            .find(|(existing, _)| *existing == relay)
        {
            *direction = self.nip65_new_direction;
        } else {
            self.nip65.draft.push((relay, self.nip65_new_direction));
        }

        cx.notify();
    }

    fn set_nip65_direction(
        &mut self,
        relay: &RelayUrl,
        direction: RelayDirection,
        cx: &mut Context<Self>,
    ) {
        if self.nip65.saving {
            return;
        }

        if let Some((_, existing)) = self.nip65.draft.iter_mut().find(|(url, _)| url == relay) {
            *existing = direction;
            self.nip65.error = None;
            cx.notify();
        }
    }

    fn remove_nip65_relay(&mut self, relay: &RelayUrl, cx: &mut Context<Self>) {
        if self.nip65.saving {
            return;
        }
        self.nip65.draft.retain(|(url, _)| url != relay);
        self.nip65.error = None;
        cx.notify();
    }

    fn discard_nip65(&mut self, cx: &mut Context<Self>) {
        if self.nip65.saving {
            return;
        }
        self.nip65.discard();
        cx.notify();
    }

    fn publish_nip65(&mut self, cx: &mut Context<Self>) {
        if self.nip65.saving || !self.nip65.can_publish() {
            return;
        }

        self.nip65.saving = true;
        self.nip65.error = None;
        cx.notify();

        let entries: Vec<(RelayUrl, Option<RelayMetadata>)> = self
            .nip65
            .draft
            .iter()
            .map(|(url, direction)| (url.clone(), direction.to_metadata()))
            .collect();

        let backend = Backend::global(cx);
        let save = backend.update(cx, |backend, cx| backend.save_relay_list(entries, cx));

        self.nip65_task = Some(cx.spawn(async move |this, cx| {
            let result = save.await;
            log_dropped(this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        let items = saved
                            .into_iter()
                            .map(|(url, metadata)| (url, RelayDirection::from_metadata(metadata)))
                            .collect();
                        this.nip65.mark_published(items);
                        this.refresh_statuses(cx);
                        cx.toast(
                            Toast::new("Published outbox and inbox relays").icon(IconRole::Check),
                        );
                    }
                    Err(error) => {
                        this.nip65.saving = false;
                        this.nip65.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            }));
        }));
    }

    fn add_grasp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.grasp.saving {
            return;
        }
        let value = self.grasp_input.read(cx).value().trim().to_owned();
        if value.is_empty() {
            return;
        }

        let Some((_, relay)) = value.normalize_server() else {
            self.grasp.error = Some(format!("Invalid grasp server URL: {value}").into());
            cx.notify();
            return;
        };

        self.grasp_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.grasp.error = None;

        if !self.grasp.draft.contains(&relay) {
            self.grasp.draft.push(relay);
        }
        cx.notify();
    }

    fn remove_grasp_server(&mut self, relay: &RelayUrl, cx: &mut Context<Self>) {
        if self.grasp.saving {
            return;
        }
        self.grasp.draft.retain(|existing| existing != relay);
        self.grasp.error = None;
        cx.notify();
    }

    fn discard_grasp(&mut self, cx: &mut Context<Self>) {
        if self.grasp.saving {
            return;
        }
        self.grasp.discard();
        cx.notify();
    }

    fn publish_grasp(&mut self, cx: &mut Context<Self>) {
        if self.grasp.saving || !self.grasp.can_publish() {
            return;
        }

        self.grasp.saving = true;
        self.grasp.error = None;
        cx.notify();

        let servers = self.grasp.draft.clone();
        let backend = Backend::global(cx);
        let save = backend.update(cx, |backend, cx| backend.save_grasp_servers(servers, cx));

        self.grasp_task = Some(cx.spawn(async move |this, cx| {
            let result = save.await;
            log_dropped(this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.grasp.mark_published(saved);
                        this.refresh_statuses(cx);
                        cx.toast(Toast::new("Published grasp servers").icon(IconRole::Check));
                    }
                    Err(error) => {
                        this.grasp.saving = false;
                        this.grasp.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            }));
        }));
    }

    fn add_private_relay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.private.saving {
            return;
        }

        let value = self.private_input.read(cx).value().trim().to_owned();
        if value.is_empty() {
            return;
        }

        let Some((_, relay)) = value.normalize_server() else {
            self.private.error = Some(format!("Invalid private Git relay URL: {value}").into());
            cx.notify();
            return;
        };

        self.private_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.private.error = None;

        if !self.private.draft.contains(&relay) {
            self.private.draft.push(relay);
        }

        cx.notify();
    }

    fn remove_private_relay(&mut self, relay: &RelayUrl, cx: &mut Context<Self>) {
        if self.private.saving {
            return;
        }
        self.private.draft.retain(|existing| existing != relay);
        self.private.error = None;
        cx.notify();
    }

    fn discard_private(&mut self, cx: &mut Context<Self>) {
        if self.private.saving {
            return;
        }
        self.private.discard();
        cx.notify();
    }

    fn publish_private(&mut self, cx: &mut Context<Self>) {
        if self.private.saving || !self.private.can_publish() {
            return;
        }

        self.private.saving = true;
        self.private.error = None;
        cx.notify();

        let relays = self.private.draft.clone();
        let backend = Backend::global(cx);
        let save = backend.update(cx, |backend, cx| {
            backend.save_private_git_relays(relays, cx)
        });

        self.private_task = Some(cx.spawn(async move |this, cx| {
            let result = save.await;
            log_dropped(this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.private.mark_published(saved);
                        this.refresh_statuses(cx);
                        cx.toast(Toast::new("Published private Git relays").icon(IconRole::Check));
                    }
                    Err(error) => {
                        this.private.saving = false;
                        this.private.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            }));
        }));
    }

    fn add_lookup_relay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.lookup_input.read(cx).value().trim().to_owned();
        if value.is_empty() {
            return;
        }

        let Some((_, relay)) = value.normalize_server() else {
            self.lookup_error = Some(format!("Invalid lookup relay URL: {value}").into());
            cx.notify();
            return;
        };

        self.lookup_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.lookup_error = None;

        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    let exists = settings.relays.lookup_relays.iter().any(|existing| {
                        existing
                            .trim()
                            .normalize_server()
                            .is_some_and(|(_, parsed)| parsed == relay)
                    });
                    if !exists {
                        settings.relays.lookup_relays.push(relay.to_string());
                    }
                },
                cx,
            );
        });
    }

    fn remove_lookup_relay(&mut self, relay: &RelayUrl, cx: &mut Context<Self>) {
        self.lookup_error = None;
        let target = relay.clone();
        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    settings.relays.lookup_relays.retain(|existing| {
                        existing
                            .trim()
                            .normalize_server()
                            .map_or(existing != target.as_str(), |(_, parsed)| parsed != target)
                    });
                },
                cx,
            );
        });
    }

    fn reset_lookup_relays(&mut self, cx: &mut Context<Self>) {
        self.lookup_error = None;
        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    settings.relays.lookup_relays = DEFAULT_LOOKUP_RELAYS
                        .iter()
                        .map(|relay| (*relay).to_owned())
                        .collect();
                },
                cx,
            );
        });
    }

    fn add_bootstrap_relay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.bootstrap_input.read(cx).value().trim().to_owned();
        if value.is_empty() {
            return;
        }

        let Some((_, relay)) = value.normalize_server() else {
            self.bootstrap_error = Some(format!("Invalid bootstrap relay URL: {value}").into());
            cx.notify();
            return;
        };

        self.bootstrap_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.bootstrap_error = None;

        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    let exists = settings.relays.bootstrap_relays.iter().any(|existing| {
                        existing
                            .trim()
                            .normalize_server()
                            .is_some_and(|(_, parsed)| parsed == relay)
                    });
                    if !exists {
                        settings.relays.bootstrap_relays.push(relay.to_string());
                    }
                },
                cx,
            );
        });
    }

    fn remove_bootstrap_relay(&mut self, relay: &RelayUrl, cx: &mut Context<Self>) {
        self.bootstrap_error = None;
        let target = relay.clone();
        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    settings.relays.bootstrap_relays.retain(|existing| {
                        existing
                            .trim()
                            .normalize_server()
                            .map_or(existing != target.as_str(), |(_, parsed)| parsed != target)
                    });
                },
                cx,
            );
        });
    }

    fn reset_bootstrap_relays(&mut self, cx: &mut Context<Self>) {
        self.bootstrap_error = None;
        let store = SettingsStore::global(cx);
        store.update(cx, |store, cx| {
            store.edit(
                |settings| {
                    settings.relays.bootstrap_relays = DEFAULT_BOOTSTRAP_RELAYS
                        .iter()
                        .map(|relay| (*relay).to_owned())
                        .collect();
                },
                cx,
            );
        });
    }

    #[expect(clippy::too_many_arguments, reason = "staged section footer controls")]
    fn render_staged_footer(
        &self,
        section: &'static str,
        error: Option<SharedString>,
        saving: bool,
        can_discard: bool,
        can_publish: bool,
        on_discard: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        on_publish: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_2()
            .when_some(error, |footer, error| {
                footer.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().ramps.destructive.base)
                        .child(error),
                )
            })
            .when(can_publish || can_discard, |footer| {
                footer.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().when(can_discard, |slot| {
                            slot.child(
                                Badge::new(format!("relays-dirty-{section}"), "Unsaved changes")
                                    .variant(BadgeVariant::Warning)
                                    .xsmall(),
                            )
                        }))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(format!("relays-discard-{section}"))
                                        .label("Discard")
                                        .variant(ButtonVariant::Ghost)
                                        .xsmall()
                                        .disabled(saving || !can_discard)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_discard(this, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(format!("relays-publish-{section}"))
                                        .label("Publish")
                                        .variant(ButtonVariant::Primary)
                                        .xsmall()
                                        .loading(saving)
                                        .disabled(saving || !can_publish)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_publish(this, window, cx);
                                        })),
                                ),
                        ),
                )
            })
    }

    fn render_nip65_section(&self, signed_in: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.nip65.saving;
        let can_discard = self.nip65.can_discard();
        let can_publish = self.nip65.can_publish();

        v_flex()
            .w_full()
            .gap_3()
            .child(section_header(
                "Outbox & Inbox Relays",
                "NIP-65 relay list (kind 10002) advertising where you publish and receive events.",
                None,
                cx,
            ))
            .when(!signed_in, |section| {
                section.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child("Sign in to manage your NIP-65 outbox and inbox relays."),
                )
            })
            .when(signed_in, |section| {
                section
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .children(self.nip65.draft.iter().map(|(relay, direction)| {
                                let status = self.statuses.get(relay).copied();
                                let relay_for_dir = relay.clone();
                                let relay_for_remove = relay.clone();
                                let direction_id = (
                                    ElementId::from("relays-nip65-direction"),
                                    SharedString::from(relay.to_string()),
                                );
                                let segmented = Segmented::new(direction_id, *direction)
                                    .xsmall()
                                    .options([
                                        (RelayDirection::Both, "Both"),
                                        (RelayDirection::Inbox, "Inbox"),
                                        (RelayDirection::Outbox, "Outbox"),
                                    ])
                                    .on_change(cx.processor(move |this, next, _, cx| {
                                        this.set_nip65_direction(&relay_for_dir, next, cx);
                                    }))
                                    .into_any_element();

                                relay_row(
                                    "nip65",
                                    relay,
                                    status,
                                    Some(segmented),
                                    saving,
                                    cx.listener(move |this, _, _, cx| {
                                        this.remove_nip65_relay(&relay_for_remove, cx);
                                    }),
                                    cx,
                                )
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(
                                                "relays-nip65-input",
                                                self.nip65_input.clone(),
                                            )
                                            .placeholder("wss://relay.example.com"),
                                        ),
                                    )
                                    .child(
                                        Segmented::new(
                                            "relays-nip65-new-direction",
                                            self.nip65_new_direction,
                                        )
                                        .xsmall()
                                        .options([
                                            (RelayDirection::Both, "Both"),
                                            (RelayDirection::Inbox, "Inbox"),
                                            (RelayDirection::Outbox, "Outbox"),
                                        ])
                                        .on_change(
                                            cx.processor(|this, next, _, cx| {
                                                this.nip65_new_direction = next;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("relays-nip65-add")
                                            .icon(Icon::named(IconRole::Plus))
                                            .variant(ButtonVariant::Ghost)
                                            .xsmall()
                                            .disabled(saving)
                                            .tooltip(Tooltip::text("Add relay"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add_nip65_relay(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(self.render_staged_footer(
                        "nip65",
                        self.nip65.error.clone(),
                        saving,
                        can_discard,
                        can_publish,
                        |this, _, cx| this.discard_nip65(cx),
                        |this, _, cx| this.publish_nip65(cx),
                        cx,
                    ))
            })
    }

    fn render_grasp_section(&self, signed_in: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.grasp.saving;
        let can_discard = self.grasp.can_discard();
        let can_publish = self.grasp.can_publish();
        let show_defaults_badge = signed_in && self.grasp.published.is_none();

        let badge = show_defaults_badge.then(|| {
            Badge::new("relays-grasp-defaults", "Unpublished defaults")
                .variant(BadgeVariant::Neutral)
                .xsmall()
                .into_any_element()
        });

        v_flex()
            .w_full()
            .gap_3()
            .child(section_header(
                "Grasp Servers",
                "NIP-34 grasp servers (kind 10317) used to host and sync your public Git repositories.",
                badge,
                cx,
            ))
            .when(!signed_in, |section| {
                section.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child("Sign in to manage your published grasp servers."),
                )
            })
            .when(signed_in, |section| {
                section
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .children(self.grasp.draft.iter().map(|relay| {
                                let status = self.statuses.get(relay).copied();
                                let relay_for_remove = relay.clone();
                                relay_row(
                                    "grasp",
                                    relay,
                                    status,
                                    None,
                                    saving,
                                    cx.listener(move |this, _, _, cx| {
                                        this.remove_grasp_server(&relay_for_remove, cx);
                                    }),
                                    cx,
                                )
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(
                                                "relays-grasp-input",
                                                self.grasp_input.clone(),
                                            )
                                            .placeholder("wss://relay.ngit.dev"),
                                        ),
                                    )
                                    .child(
                                        Button::new("relays-grasp-add")
                                            .icon(Icon::named(IconRole::Plus))
                                            .variant(ButtonVariant::Ghost)
                                            .xsmall()
                                            .disabled(saving)
                                            .tooltip(Tooltip::text("Add grasp server"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add_grasp_server(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(self.render_staged_footer(
                        "grasp",
                        self.grasp.error.clone(),
                        saving,
                        can_discard,
                        can_publish,
                        |this, _, cx| this.discard_grasp(cx),
                        |this, _, cx| this.publish_grasp(cx),
                        cx,
                    ))
            })
    }

    fn render_private_section(&self, signed_in: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.private.saving;
        let can_discard = self.private.can_discard();
        let can_publish = self.private.can_publish();

        let backend = Backend::global(cx);
        let backend_error = backend
            .read(cx)
            .private_relays_error()
            .map(SharedString::from);
        let error = self.private.error.clone().or(backend_error);

        v_flex()
            .w_full()
            .gap_3()
            .child(section_header(
                "Private Git Relays",
                "Encrypted relay list (kind 10318) used to discover and sync private GRASP-08 repositories.",
                None,
                cx,
            ))
            .when(!signed_in, |section| {
                section.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child("Sign in to manage your encrypted private Git relays."),
                )
            })
            .when(signed_in, |section| {
                section
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .children(self.private.draft.iter().map(|relay| {
                                let status = self.statuses.get(relay).copied();
                                let relay_for_remove = relay.clone();
                                relay_row(
                                    "private",
                                    relay,
                                    status,
                                    None,
                                    saving,
                                    cx.listener(move |this, _, _, cx| {
                                        this.remove_private_relay(&relay_for_remove, cx);
                                    }),
                                    cx,
                                )
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(
                                                "relays-private-input",
                                                self.private_input.clone(),
                                            )
                                            .placeholder("wss://private-grasp.example"),
                                        ),
                                    )
                                    .child(
                                        Button::new("relays-private-add")
                                            .icon(Icon::named(IconRole::Plus))
                                            .variant(ButtonVariant::Ghost)
                                            .xsmall()
                                            .disabled(saving)
                                            .tooltip(Tooltip::text("Add private Git relay"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.add_private_relay(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(self.render_staged_footer(
                        "private",
                        error,
                        saving,
                        can_discard,
                        can_publish,
                        |this, _, cx| this.discard_private(cx),
                        |this, _, cx| this.publish_private(cx),
                        cx,
                    ))
            })
    }

    fn render_lookup_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = SettingsStore::global(cx);
        let configured = store.read(cx).settings().relays.lookup_relays.clone();
        let relays = parse_relay_list(&configured);
        let show_reset = !matches_default_relays(&configured, &DEFAULT_LOOKUP_RELAYS);

        let reset = show_reset.then(|| {
            Button::new("relays-lookup-reset")
                .label("Reset defaults")
                .variant(ButtonVariant::Ghost)
                .xsmall()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reset_lookup_relays(cx);
                }))
                .into_any_element()
        });

        v_flex()
            .w_full()
            .gap_3()
            .child(section_header(
                "Lookup Relays",
                "Local discovery relays queried to locate other users' NIP-65 relay lists.",
                reset,
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .when(relays.is_empty(), |list| {
                        list.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child("Using built-in default lookup relays while empty."),
                        )
                    })
                    .children(relays.iter().map(|relay| {
                        let status = self.statuses.get(relay).copied();
                        let relay_for_remove = relay.clone();
                        relay_row(
                            "lookup",
                            relay,
                            status,
                            None,
                            false,
                            cx.listener(move |this, _, _, cx| {
                                this.remove_lookup_relay(&relay_for_remove, cx);
                            }),
                            cx,
                        )
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new("relays-lookup-input", self.lookup_input.clone())
                                        .placeholder("wss://indexer.coracle.social"),
                                ),
                            )
                            .child(
                                Button::new("relays-lookup-add")
                                    .icon(Icon::named(IconRole::Plus))
                                    .variant(ButtonVariant::Ghost)
                                    .xsmall()
                                    .tooltip(Tooltip::text("Add lookup relay"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_lookup_relay(window, cx);
                                    })),
                            ),
                    )
                    .when_some(self.lookup_error.clone(), |list, error| {
                        list.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().ramps.destructive.base)
                                .child(error),
                        )
                    }),
            )
    }

    fn render_bootstrap_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = SettingsStore::global(cx);
        let configured = store.read(cx).settings().relays.bootstrap_relays.clone();
        let relays = parse_relay_list(&configured);
        let show_reset = !matches_default_relays(&configured, &DEFAULT_BOOTSTRAP_RELAYS);

        let reset = show_reset.then(|| {
            Button::new("relays-bootstrap-reset")
                .label("Reset defaults")
                .variant(ButtonVariant::Ghost)
                .xsmall()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reset_bootstrap_relays(cx);
                }))
                .into_any_element()
        });

        v_flex()
            .w_full()
            .gap_3()
            .child(section_header(
                "Bootstrap Relays",
                "Local fallback relays used for initial syncing, profiles, and publishing.",
                reset,
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap_2()
                    .when(relays.is_empty(), |list| {
                        list.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child("Using built-in default bootstrap relays while empty."),
                        )
                    })
                    .children(relays.iter().map(|relay| {
                        let status = self.statuses.get(relay).copied();
                        let relay_for_remove = relay.clone();
                        relay_row(
                            "bootstrap",
                            relay,
                            status,
                            None,
                            false,
                            cx.listener(move |this, _, _, cx| {
                                this.remove_bootstrap_relay(&relay_for_remove, cx);
                            }),
                            cx,
                        )
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(
                                        "relays-bootstrap-input",
                                        self.bootstrap_input.clone(),
                                    )
                                    .placeholder("wss://relay.ditto.pub"),
                                ),
                            )
                            .child(
                                Button::new("relays-bootstrap-add")
                                    .icon(Icon::named(IconRole::Plus))
                                    .variant(ButtonVariant::Ghost)
                                    .xsmall()
                                    .tooltip(Tooltip::text("Add bootstrap relay"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_bootstrap_relay(window, cx);
                                    })),
                            ),
                    )
                    .when_some(self.bootstrap_error.clone(), |list, error| {
                        list.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().ramps.destructive.base)
                                .child(error),
                        )
                    }),
            )
    }
}

impl Panel for RelaysView {
    fn title(&self, _cx: &App) -> SharedString {
        SharedString::from("Relays")
    }

    fn prefix(&self, cx: &App) -> Option<AnyElement> {
        Some(
            Icon::named(IconRole::Stack)
                .color(cx.theme().colors.foreground)
                .into_any_element(),
        )
    }

    fn loading(&self, _cx: &App) -> bool {
        self.syncing
    }
}

impl Render for RelaysView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let backend = Backend::global(cx);
        let signed_in = backend.read(cx).current_user().is_some();

        let settings_store = SettingsStore::global(cx);
        let settings_error = settings_store.read(cx).error.clone();

        ScrollArea::new("relays-scroll")
            .handle(self.scroll_handle.clone())
            .size_full()
            .child(
                v_flex().w_full().py_10().items_center().child(
                    v_flex()
                        .w(px(720.))
                        .px_6()
                        .gap_8()
                        .child(
                            h_flex()
                                .w_full()
                                .items_start()
                                .justify_between()
                                .gap_4()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(div().text_xl().font_semibold().child("Relays"))
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(cx.theme().colors.muted_foreground)
                                                .child(
                                                    "Manage your Nostr relay lists, grasp servers, and local discovery relays.",
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new("relays-refresh")
                                        .label("Refresh")
                                        .icon(Icon::named(IconRole::Refresh))
                                        .variant(ButtonVariant::Secondary)
                                        .small()
                                        .loading(self.syncing)
                                        .disabled(self.syncing)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh(cx);
                                        })),
                                ),
                        )
                        .when_some(settings_error, |content, error| {
                            content.child(
                                Alert::new("relays-settings-error")
                                    .severity(AlertSeverity::Danger)
                                    .style(AlertStyle::Inline)
                                    .title("Settings are not saved")
                                    .message(error),
                            )
                        })
                        .child(self.render_nip65_section(signed_in, cx))
                        .child(Separator::horizontal())
                        .child(self.render_grasp_section(signed_in, cx))
                        .child(Separator::horizontal())
                        .child(self.render_private_section(signed_in, cx))
                        .child(Separator::horizontal())
                        .child(self.render_lookup_section(cx))
                        .child(Separator::horizontal())
                        .child(self.render_bootstrap_section(cx)),
                ),
            )
    }
}
