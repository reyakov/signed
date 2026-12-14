#[cfg(not(target_arch = "wasm32"))]
pub mod create;
#[cfg(not(target_arch = "wasm32"))]
pub mod grasp_servers;
#[cfg(not(target_arch = "wasm32"))]
pub mod init;
#[cfg(not(target_arch = "wasm32"))]
pub mod maintainers;
#[cfg(not(target_arch = "wasm32"))]
pub mod reset;

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use gpui::SharedString;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    WeakEntity, Window, div,
};
use ui::button::{Button, ButtonVariant};
use ui::dialog::{Dialog, DialogHandle};
use ui::theme::ActiveTheme as _;

use crate::repo::RepoDetailView;
#[cfg(not(target_arch = "wasm32"))]
use crate::shared::labels::ShortIdExt as _;
use crate::shared::log_dropped;

#[cfg(not(target_arch = "wasm32"))]
/// A sync failed; explains why.
pub struct SyncErrorDialog {
    handle: DialogHandle,
    message: SharedString,
    /// Present on non-fast-forward rejection; retries the sync with `force = true`.
    force_retry: Option<(WeakEntity<RepoDetailView>, PathBuf, String)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SyncErrorDialog {
    pub fn new(
        message: SharedString,
        force_retry: Option<(WeakEntity<RepoDetailView>, PathBuf, String)>,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|_| Self {
            handle: DialogHandle::new(true),
            message,
            force_retry,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Render for SyncErrorDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let close = self.handle.clone();
        let retry_close = self.handle.clone();
        let message = self.message.clone();
        let force_retry = self.force_retry.clone();

        Dialog::new("sync-error-dialog")
            .handle(self.handle.clone())
            .alert(true)
            .title("Sync failed")
            .content(move |_, cx| {
                div()
                    .text_sm()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(message.clone())
            })
            .actions(move |_, _| {
                let close = close.clone();
                let mut buttons = vec![
                    Button::new("close-sync-error")
                        .label("Close")
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _, cx| close.close(cx)),
                ];

                if let Some((view, path, commit)) = force_retry.clone() {
                    let retry_close = retry_close.clone();
                    buttons.push(
                        Button::new("force-push-sync-error")
                            .label("Force push")
                            .variant(ButtonVariant::Destructive)
                            .on_click(move |_, window, cx| {
                                retry_close.close(cx);
                                log_dropped(view.update(cx, |this, cx| {
                                    this.sync_checkout_commit(
                                        path.clone(),
                                        commit.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                }));
                            }),
                    );
                }

                buttons
            })
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Asks before force-pushing a diverged branch to grasp servers.
pub struct ForceSyncDialog {
    handle: DialogHandle,
    view: WeakEntity<RepoDetailView>,
    path: PathBuf,
    branch: SharedString,
    commit: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl ForceSyncDialog {
    pub fn new(
        view: WeakEntity<RepoDetailView>,
        path: PathBuf,
        branch: SharedString,
        commit: String,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|_| Self {
            handle: DialogHandle::new(true),
            view,
            path,
            branch,
            commit,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Render for ForceSyncDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let cancel_close = self.handle.clone();
        let confirm_close = self.handle.clone();
        let view = self.view.clone();
        let path = self.path.clone();
        let commit = self.commit.clone();
        let short = self.commit.short_id();
        let warning = SharedString::from(format!(
            "Force push {} to {short}? Remote commits not in this branch's history will be overwritten. This cannot be undone.",
            self.branch
        ));

        Dialog::new("force-sync-dialog")
            .handle(self.handle.clone())
            .alert(true)
            .title("Force push branch")
            .content(move |_, cx| {
                div()
                    .text_sm()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(warning.clone())
            })
            .actions(move |_, _| {
                let cancel_close = cancel_close.clone();
                let confirm_close = confirm_close.clone();
                let view = view.clone();
                let path = path.clone();
                let commit = commit.clone();

                vec![
                    Button::new("cancel-force-sync")
                        .label("Cancel")
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _, cx| cancel_close.close(cx)),
                    Button::new("confirm-force-sync")
                        .label("Force push")
                        .variant(ButtonVariant::Destructive)
                        .on_click(move |_, window, cx| {
                            confirm_close.close(cx);
                            log_dropped(view.update(cx, |this, cx| {
                                this.sync_checkout_commit(
                                    path.clone(),
                                    commit.clone(),
                                    true,
                                    window,
                                    cx,
                                );
                            }));
                        }),
                ]
            })
    }
}

/// Asks before the repository's events are deleted from Nostr.
pub struct DeleteRepositoryDialog {
    handle: DialogHandle,
    view: WeakEntity<RepoDetailView>,
}

impl DeleteRepositoryDialog {
    pub fn new(view: WeakEntity<RepoDetailView>, cx: &mut App) -> Entity<Self> {
        cx.new(|_| Self {
            handle: DialogHandle::new(true),
            view,
        })
    }
}

impl Render for DeleteRepositoryDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        const WARNING: &str = "This removes the repository's announcement, state, and activity from Nostr. This cannot be undone.";

        let cancel_close = self.handle.clone();
        let confirm_close = self.handle.clone();
        let view = self.view.clone();

        Dialog::new("delete-repository-dialog")
            .handle(self.handle.clone())
            .alert(true)
            .title("Delete repository")
            .content(|_, cx| {
                div()
                    .text_sm()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(WARNING)
            })
            .actions(move |_, _| {
                let cancel_close = cancel_close.clone();
                let confirm_close = confirm_close.clone();

                vec![
                    Button::new("cancel-delete")
                        .label("Cancel")
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _, cx| cancel_close.close(cx)),
                    Button::new("confirm-delete")
                        .label("Delete")
                        .variant(ButtonVariant::Destructive)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                confirm_close.close(cx);
                                log_dropped(view.update(cx, |this, cx| this.delete_repository(cx)));
                            }
                        }),
                ]
            })
    }
}
