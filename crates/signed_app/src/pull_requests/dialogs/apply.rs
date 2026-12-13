use std::path::{Path, PathBuf};

use anyhow::Context as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, PathPromptOptions,
    Render, SharedString, Styled as _, Task, Window, div, px,
};
use nostr::prelude::Event;
use signed_core::RepoStatus;
use signed_git::Repo;
use signed_state::{CheckoutsStore, PatchSource, RepoStore};
use ui::alert::{Alert, AlertSeverity, AlertStyle};
use ui::button::{Button, ButtonVariant};
use ui::common::{ResultLogErr as _, h_flex, v_flex};
use ui::dialog::{Dialog, DialogHandle};
use ui::field::Field;
use ui::icons::{Icon, IconRole};
use ui::layout::root::RootContext as _;
use ui::select::{Select, SelectOption};
use ui::switch::Switch;
use ui::theme::ActiveTheme as _;
use ui::toast::Toast;
use ui::tooltip::Tooltip;

use crate::shared::labels::ShortIdExt as _;
use crate::shared::log_dropped;

/// Dialog for applying a pull request patch series to a chosen local checkout and branch.
pub struct ApplyPatchDialog {
    handle: DialogHandle,
    store: Entity<RepoStore>,
    source: PatchSource,
    pull_request: Event,
    /// Whether to publish the Applied status; `None` when the user may not set this pull request's status.
    mark_applied: Option<bool>,
    commit_count: usize,
    checkouts: Vec<PathBuf>,
    checkout_options: Vec<SelectOption<PathBuf>>,
    selected_checkout: Option<PathBuf>,
    checkout_valid: bool,
    branch_options: Vec<SelectOption<SharedString>>,
    selected_branch: Option<SharedString>,
    current_branch: Option<SharedString>,
    worktree_warning: Option<SharedString>,
    inspecting: bool,
    inspect_generation: u64,
    busy: bool,
    error: Option<SharedString>,
    inspect_task: Option<Task<()>>,
    folder_task: Option<Task<()>>,
    apply_task: Option<Task<()>>,
}

impl ApplyPatchDialog {
    pub fn new(
        store: Entity<RepoStore>,
        pull_request: Event,
        source: PatchSource,
        commit_count: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let mut checkouts: Vec<PathBuf> = Vec::new();
        let (store_path, addr) = {
            let store = store.read(cx);
            (store.path.clone(), store.addr().cloned())
        };

        if let Some(path) = store_path
            && path.is_dir()
        {
            checkouts.push(path);
        }

        if let Some(addr) = addr {
            let checkouts_store = CheckoutsStore::global(cx);
            for path in checkouts_store.read(cx).associations_of(&addr) {
                if path.is_dir() && !checkouts.contains(&path) {
                    checkouts.push(path);
                }
            }
        }

        let checkout_options = Self::build_checkout_options(&checkouts);
        let selected_checkout = checkouts.first().cloned();
        let has_initial_checkout = selected_checkout.is_some();

        cx.new(|cx| {
            if has_initial_checkout {
                cx.defer_in(window, |this: &mut Self, _window, cx| {
                    this.inspect_checkout(cx);
                });
            }

            let mark_applied = store
                .read(cx)
                .can_set_status(&pull_request, cx)
                .then_some(true);

            Self {
                handle: DialogHandle::new(true),
                store,
                source,
                pull_request,
                mark_applied,
                commit_count,
                checkouts,
                checkout_options,
                selected_checkout,
                checkout_valid: false,
                branch_options: Vec::new(),
                selected_branch: None,
                current_branch: None,
                worktree_warning: None,
                inspecting: false,
                inspect_generation: 0,
                busy: false,
                error: None,
                inspect_task: None,
                folder_task: None,
                apply_task: None,
            }
        })
    }

    fn format_path(path: &Path) -> SharedString {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            if let Ok(relative) = path.strip_prefix(&home) {
                if relative.as_os_str().is_empty() {
                    return SharedString::from("~");
                }
                return SharedString::from(format!("~/{}", relative.display()));
            }
        }
        SharedString::from(path.display().to_string())
    }

    fn build_checkout_options(checkouts: &[PathBuf]) -> Vec<SelectOption<PathBuf>> {
        checkouts
            .iter()
            .map(|path| SelectOption::new(path.clone(), Self::format_path(path)))
            .collect()
    }

    fn inspect_checkout(&mut self, cx: &mut Context<Self>) {
        self.inspect_generation = self.inspect_generation.wrapping_add(1);
        let generation = self.inspect_generation;

        self.checkout_valid = false;
        self.branch_options.clear();
        self.selected_branch = None;
        self.current_branch = None;
        self.worktree_warning = None;
        self.error = None;

        let Some(checkout) = self.selected_checkout.clone() else {
            self.inspecting = false;
            self.inspect_task = None;
            cx.notify();
            return;
        };

        self.inspecting = true;
        cx.notify();

        self.inspect_task = Some(cx.spawn(async move |this, cx| {
            let inspected = cx
                .background_spawn(async move {
                    let repo = Repo::open(&checkout)
                        .context("The chosen folder is not a git repository")?;
                    let branches = repo
                        .branches()
                        .context("Could not list branches in the chosen repository")?;
                    let current = repo.current_branch();
                    let warning = repo
                        .check_clean_worktree()
                        .err()
                        .map(|error| error.to_string());
                    Ok::<_, anyhow::Error>((branches, current, warning))
                })
                .await;

            log_dropped(this.update(cx, |this, cx| {
                if this.inspect_generation != generation {
                    return;
                }

                match inspected {
                    Ok((branches, current, warning)) => {
                        this.checkout_valid = true;
                        this.branch_options = branches
                            .into_iter()
                            .map(SharedString::from)
                            .map(|branch| SelectOption::new(branch.clone(), branch))
                            .collect();
                        let current = current.map(SharedString::from);
                        this.current_branch = current.clone();
                        this.selected_branch = current;
                        this.worktree_warning = warning.map(SharedString::from);
                    }
                    Err(error) => {
                        this.checkout_valid = false;
                        this.error = Some(format!("{error:#}").into());
                    }
                }

                this.inspecting = false;
                cx.notify();
            }));
        }));
    }

    fn select_checkout(&mut self, checkout: PathBuf, cx: &mut Context<Self>) {
        if self.busy || self.selected_checkout.as_ref() == Some(&checkout) {
            return;
        }
        self.selected_checkout = Some(checkout);
        self.inspect_checkout(cx);
    }

    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose local checkout".into()),
        });

        self.folder_task = Some(cx.spawn(async move |this, cx| {
            let picked = match prompt.await {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    log::warn!("folder prompt failed: {error}");
                    None
                }
                Err(error) => {
                    log::warn!("folder prompt channel closed: {error}");
                    None
                }
            };

            let Some(path) = picked else {
                return;
            };

            log_dropped(this.update(cx, |this, cx| {
                if !this.checkouts.contains(&path) {
                    this.checkouts.push(path.clone());
                    this.checkout_options = Self::build_checkout_options(&this.checkouts);
                }
                this.selected_checkout = Some(path);
                this.inspect_checkout(cx);
            }));
        }));
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.inspecting || !self.checkout_valid {
            return;
        }

        let Some(checkout) = self.selected_checkout.clone() else {
            return;
        };

        let branch = self.selected_branch.as_ref().map(ToString::to_string);
        let source = self.source.clone();
        let mark_applied = (self.mark_applied == Some(true)).then(|| self.pull_request.clone());
        let store = self.store.clone();

        self.busy = true;
        self.error = None;
        cx.notify();

        let task = self.store.update(cx, |store, cx| {
            store.apply_patch(checkout, branch, source, cx)
        });

        let close = self.handle.clone();
        let window_handle = window.window_handle();

        self.apply_task = Some(cx.spawn(async move |this, cx| {
            let applied = match task.await {
                Ok(applied) => applied,
                Err(error) => {
                    log_dropped(this.update(cx, |this, cx| {
                        this.busy = false;
                        this.error = Some(format!("{error:#}").into());
                        cx.notify();
                    }));
                    return;
                }
            };

            let count = applied.commits.len();
            let noun = if count == 1 { "commit" } else { "commits" };
            let target = applied.branch.as_deref().unwrap_or("HEAD");

            let tip = applied
                .commits
                .last()
                .map(|commit| commit.short_id())
                .unwrap_or_default();

            let mut message = if tip.is_empty() {
                format!("Applied {count} {noun} to {target}")
            } else {
                format!("Applied {count} {noun} to {target} ({tip})")
            };
            let mut icon = IconRole::Check;

            if let Some(root) = mark_applied {
                let published = cx.update(|cx| {
                    store.update(cx, |store, cx| {
                        store.set_status(&root, RepoStatus::Applied, &applied.commits, cx)
                    })
                });

                match published.await {
                    Ok(()) => message.push_str(" · pull request marked as applied"),
                    Err(error) => {
                        message = format!(
                            "{message}, but the applied status could not be published: {error:#}"
                        );
                        icon = IconRole::Warning;
                    }
                }
            }

            cx.update_window(window_handle, |_, _, cx| {
                close.close(cx);
                cx.toast(Toast::new(message).icon(icon));
            })
            .log_err();
        }));
    }

    fn subtitle(&self) -> SharedString {
        match self.commit_count {
            0 => SharedString::from("Apply this patch series to a local checkout with git am."),
            1 => SharedString::from("Apply 1 commit to a local checkout with git am."),
            count => SharedString::from(format!(
                "Apply {count} commits to a local checkout with git am."
            )),
        }
    }

    fn branch_description(&self) -> SharedString {
        if self.inspecting {
            return SharedString::from("Checking branches in the selected checkout.");
        }

        match (&self.current_branch, &self.selected_branch) {
            (Some(current), Some(selected)) if current == selected => SharedString::from(format!(
                "Applies commits onto the current branch ({current})."
            )),
            (Some(current), Some(selected)) => SharedString::from(format!(
                "Switches from {current} to {selected} before applying."
            )),
            (None, Some(selected)) => SharedString::from(format!(
                "HEAD is detached; switches to {selected} before applying."
            )),
            (None, None) => {
                SharedString::from("HEAD is detached; commits will be applied directly onto HEAD.")
            }
            (Some(current), None) => SharedString::from(format!("Applies commits onto {current}.")),
        }
    }
}

impl Render for ApplyPatchDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let subtitle = self.subtitle();
        let checkout_options = self.checkout_options.clone();
        let selected_checkout = self.selected_checkout.clone();
        let show_branch_field =
            selected_checkout.is_some() && (self.inspecting || self.checkout_valid);
        let branch_description = self.branch_description();
        let branch_options = self.branch_options.clone();
        let selected_branch = self.selected_branch.clone();
        let worktree_warning = self.worktree_warning.clone();
        let inspecting = self.inspecting;
        let checkout_valid = self.checkout_valid;
        let busy = self.busy;
        let mark_applied = self.mark_applied;
        let error = self.error.clone();
        let has_selected_checkout = selected_checkout.is_some();

        let close = self.handle.clone();
        let this = cx.weak_entity();

        Dialog::new("apply-patch-dialog")
            .handle(self.handle.clone())
            .close_on_escape(!busy)
            .close_on_backdrop(!busy)
            .min_width(px(520.))
            .title("Apply patch")
            .content({
                let this = this.clone();
                move |_window, cx| {
                    let muted_box = |label: SharedString, cx: &App| {
                        h_flex()
                            .h_8()
                            .w_full()
                            .px_2()
                            .bg(cx.theme().colors.muted)
                            .text_sm()
                            .text_color(cx.theme().colors.muted_foreground)
                            .rounded(cx.theme().radius.control)
                            .child(div().flex_1().min_w_0().truncate().child(label))
                    };

                    v_flex()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child(subtitle.clone()),
                        )
                        .child(
                            Field::new("apply-checkout", "Local checkout").child(
                                h_flex()
                                    .gap_1()
                                    .w_full()
                                    .child(div().flex_1().min_w_0().child(
                                        if !checkout_options.is_empty() {
                                            Select::new("apply-checkout-select")
                                                .w_full()
                                                .options(checkout_options.clone())
                                                .selected(selected_checkout.clone())
                                                .placeholder("Select local checkout")
                                                .on_change({
                                                    let this = this.clone();
                                                    move |value, _window, cx| {
                                                        if let Some(path) = value {
                                                            log_dropped(this.update(
                                                                cx,
                                                                |this, cx| {
                                                                    this.select_checkout(path, cx);
                                                                },
                                                            ));
                                                        }
                                                    }
                                                })
                                                .into_any_element()
                                        } else {
                                            muted_box(
                                                "No local checkout found — choose a folder".into(),
                                                cx,
                                            )
                                            .into_any_element()
                                        },
                                    ))
                                    .child(
                                        Button::new("browse-checkout")
                                            .icon(Icon::named(IconRole::Folder))
                                            .variant(ButtonVariant::Ghost)
                                            .disabled(busy)
                                            .tooltip(Tooltip::text("Choose folder"))
                                            .on_click({
                                                let this = this.clone();
                                                move |_, _window, cx| {
                                                    log_dropped(this.update(cx, |this, cx| {
                                                        this.choose_folder(cx);
                                                    }));
                                                }
                                            }),
                                    ),
                            ),
                        )
                        .when(show_branch_field, |el| {
                            el.child(
                                Field::new("apply-branch", "Target branch")
                                    .description(branch_description.clone())
                                    .child(if !branch_options.is_empty() {
                                        Select::new("apply-branch-select")
                                            .w_full()
                                            .options(branch_options.clone())
                                            .selected(selected_branch.clone())
                                            .placeholder("Select branch")
                                            .on_change({
                                                let this = this.clone();
                                                move |value, _window, cx| {
                                                    log_dropped(this.update(cx, |this, cx| {
                                                        if this.busy {
                                                            return;
                                                        }
                                                        this.selected_branch = value;
                                                        cx.notify();
                                                    }));
                                                }
                                            })
                                            .into_any_element()
                                    } else {
                                        let label = if inspecting {
                                            "Inspecting checkout…"
                                        } else {
                                            "HEAD (no local branches yet)"
                                        };
                                        muted_box(label.into(), cx).into_any_element()
                                    }),
                            )
                        })
                        .when_some(mark_applied, |el, checked| {
                            el.child(
                                Field::new("apply-status", "Status").child(
                                    Switch::new("apply-mark-applied")
                                        .label("Mark pull request as applied")
                                        .checked(checked)
                                        .disabled(busy)
                                        .on_change({
                                            let this = this.clone();
                                            move |next, _window, cx| {
                                                log_dropped(this.update(cx, |this, cx| {
                                                    if this.busy {
                                                        return;
                                                    }
                                                    this.mark_applied = Some(next);
                                                    cx.notify();
                                                }));
                                            }
                                        }),
                                ),
                            )
                        })
                        .when_some(worktree_warning.clone(), |el, warning| {
                            el.child(
                                Alert::new("apply-worktree-warning")
                                    .severity(AlertSeverity::Warning)
                                    .style(AlertStyle::Inline)
                                    .icon(Icon::named(IconRole::Warning))
                                    .message(warning),
                            )
                        })
                        .when_some(error.clone(), |el, error| {
                            el.child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().ramps.destructive.base)
                                    .child(error),
                            )
                        })
                }
            })
            .actions(move |_, _cx| {
                let this = this.clone();
                let cancel_close = close.clone();

                vec![
                    Button::new("cancel-apply-patch")
                        .label("Cancel")
                        .variant(ButtonVariant::Secondary)
                        .disabled(busy)
                        .on_click(move |_, _, cx| cancel_close.close(cx)),
                    Button::new("confirm-apply-patch")
                        .label("Apply patch")
                        .icon(Icon::named(IconRole::GitCommit))
                        .loading(busy)
                        .disabled(busy || inspecting || !has_selected_checkout || !checkout_valid)
                        .on_click(move |_, window, cx| {
                            log_dropped(this.update(cx, |this, cx| {
                                this.submit(window, cx);
                            }));
                        }),
                ]
            })
    }
}
