use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Subscription, Window, div,
};
use metadata::ProfileDirectory;
use nostr::prelude::PublicKey;
use signed_core::AnnouncementOptions;
use ui::avatar::Avatar;
use ui::button::{Button, ButtonVariant};
use ui::common::{Sizable as _, h_flex, v_flex};
use ui::field::Field;
use ui::icons::{Icon, IconRole};
use ui::input::{Input, InputState, InputStateEvent};
use ui::theme::ActiveTheme as _;
use ui::tooltip::Tooltip;
use utils::shorten_pubkey;

/// State of the maintainers section of a publish dialog.
pub struct MaintainersState {
    maintainers: Vec<PublicKey>,
    directory: Entity<ProfileDirectory>,
    input: Entity<InputState>,
    /// Error from the last maintainer edit, such as an invalid public key.
    error: Option<SharedString>,
    _enter_subscription: Subscription,
}

impl MaintainersState {
    pub fn new(window: &mut Window, cx: &mut App) -> Entity<Self> {
        let input = InputState::new(cx);
        let directory = ProfileDirectory::new(cx);

        cx.new(|cx| {
            let enter_subscription = cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, _input, event: &InputStateEvent, window, cx| {
                    if matches!(event, InputStateEvent::Submitted) {
                        this.add_from_input(window, cx);
                    }
                },
            );

            Self {
                maintainers: Vec::new(),
                directory,
                input,
                error: None,
                _enter_subscription: enter_subscription,
            }
        })
    }

    /// Adds the typed keys, showing a parse error under the input.
    pub fn add_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.resolve_for_submit(window, cx) {
            self.error = Some(error.into());
            cx.notify();
        }
    }

    /// Adds any typed keys and returns every maintainer, refusing to drop a mistyped one.
    pub fn resolve_for_submit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Vec<PublicKey>, String> {
        let error_cleared = self.error.take().is_some();
        let pending = self.input.read(cx).value().trim().to_owned();

        if pending.is_empty() {
            if error_cleared {
                cx.notify();
            }
            return Ok(self.maintainers.clone());
        }

        match AnnouncementOptions::parse_maintainers(&pending) {
            Ok(keys) => {
                let added = self.append_maintainers(keys);
                if !added.is_empty() {
                    self.directory
                        .update(cx, |directory, cx| directory.track(added, cx));
                }
                self.input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                cx.notify();
                Ok(self.maintainers.clone())
            }
            Err(error) => {
                if error_cleared {
                    cx.notify();
                }
                Err(error)
            }
        }
    }

    /// Removes a maintainer from the list.
    pub fn remove(&mut self, public_key: &PublicKey, cx: &mut Context<Self>) {
        self.maintainers.retain(|known| known != public_key);
        self.error = None;
        cx.notify();
    }

    /// Appends keys not listed yet and returns the added ones.
    fn append_maintainers(&mut self, keys: Vec<PublicKey>) -> Vec<PublicKey> {
        let added: Vec<PublicKey> = keys
            .into_iter()
            .filter(|key| !self.maintainers.contains(key))
            .collect();
        self.maintainers.extend(added.iter().copied());
        added
    }

    /// The Maintainers field shared by the publish dialogs.
    pub fn field(
        state: &Entity<Self>,
        id_prefix: &'static str,
        busy: bool,
        cx: &App,
    ) -> impl IntoElement {
        let (maintainers, directory, input, error) = {
            let state = state.read(cx);
            (
                state.maintainers.clone(),
                state.directory.clone(),
                state.input.clone(),
                state.error.clone(),
            )
        };
        let add_state = state.clone();

        Field::new(
            SharedString::from(format!("{id_prefix}-maintainers")),
            "Maintainers",
        )
        .description("Optional additional maintainers (npub, nprofile, or hex)")
        .error(error)
        .child(
            v_flex()
                .w_full()
                .gap_2()
                .when(!maintainers.is_empty(), |list| {
                    list.child(v_flex().w_full().gap_1().children(maintainers.iter().map(
                        |public_key| {
                            Self::render_row(
                                *public_key,
                                id_prefix,
                                state.clone(),
                                &directory,
                                busy,
                                cx,
                            )
                        },
                    )))
                })
                .child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .items_center()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(
                                    SharedString::from(format!("{id_prefix}-maintainer-input")),
                                    input,
                                )
                                .placeholder("npub1..., nprofile1..., or hex")
                                .disabled(busy),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-add-maintainer")))
                                .icon(Icon::named(IconRole::Plus))
                                .variant(ButtonVariant::Ghost)
                                .disabled(busy)
                                .tooltip(Tooltip::text("Add maintainer"))
                                .on_click(move |_, window, cx| {
                                    add_state
                                        .update(cx, |state, cx| state.add_from_input(window, cx));
                                }),
                        ),
                ),
        )
    }

    fn render_row(
        public_key: PublicKey,
        id_prefix: &'static str,
        state: Entity<Self>,
        directory: &Entity<ProfileDirectory>,
        busy: bool,
        cx: &App,
    ) -> impl IntoElement {
        let profile = directory.read(cx).profile(&public_key, cx);
        let name = profile.name();
        let short_npub = SharedString::from(shorten_pubkey(public_key));
        let has_name = name != short_npub;

        h_flex()
            .w_full()
            .gap_1()
            .items_center()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_8()
                    .px_2()
                    .gap_2()
                    .items_center()
                    .bg(cx.theme().colors.muted)
                    .rounded(cx.theme().radius.control)
                    .child(
                        Avatar::new(public_key)
                            .name(name.clone())
                            .picture(profile.picture())
                            .fully_rounded(true)
                            .small(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().colors.foreground)
                            .child(name),
                    )
                    .when(has_name, |pill| {
                        pill.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .font_family(cx.theme().mono_font)
                                .text_color(cx.theme().colors.muted_foreground)
                                .child(short_npub),
                        )
                    }),
            )
            .child(
                Button::new(SharedString::from(format!(
                    "{id_prefix}-remove-maintainer:{}",
                    public_key.to_hex()
                )))
                .icon(Icon::named(IconRole::Close))
                .variant(ButtonVariant::Ghost)
                .disabled(busy)
                .tooltip(Tooltip::text("Remove"))
                .on_click(move |_, _, cx| {
                    state.update(cx, |state, cx| state.remove(&public_key, cx));
                }),
            )
    }
}
