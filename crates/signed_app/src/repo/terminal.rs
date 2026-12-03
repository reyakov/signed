use std::path::{Path, PathBuf};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Pixels,
    Render, SharedString, Styled as _, Subscription, Window, div, px,
};
use settings::CheckoutRecord;
use signed_core::RepoAddr;
use ui::badge::Badge;
use ui::button::{Button, ButtonVariant};
use ui::common::{Sizable as _, h_flex, v_flex};
use ui::icons::{Icon, IconRole};
use ui::layout::panel::{Panel, PanelSlot, PanelStack};
use ui::terminal::TerminalView;
use ui::theme::ActiveTheme as _;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CraftingTarget {
    /// Reuse an existing checkout directory on disk without cloning or prompting.
    Existing(PathBuf),
    /// Clone into this destination under the remembered parent folder without prompting.
    CloneTo(PathBuf),
    /// No valid remembered parent folder exists; prompt the user to choose one.
    PromptForParent,
}

pub(super) fn resolve_crafting_target(
    addr: &RepoAddr,
    local_worktree: Option<&Path>,
    associated_checkouts: &[PathBuf],
    recorded_checkouts: &[CheckoutRecord],
    remembered_parent: Option<&Path>,
    checkout_name: &str,
) -> CraftingTarget {
    if let Some(path) = local_worktree.filter(|path| path.is_dir()) {
        return CraftingTarget::Existing(path.to_path_buf());
    }

    if let Some(path) = associated_checkouts.iter().find(|path| path.is_dir()) {
        return CraftingTarget::Existing(path.clone());
    }

    let addr_string = addr.to_string();
    if let Some(record) = recorded_checkouts
        .iter()
        .filter(|record| record.addr == addr_string && record.path.is_dir())
        .max_by_key(|record| record.last_used)
    {
        return CraftingTarget::Existing(record.path.clone());
    }

    if let Some(parent) = remembered_parent.filter(|parent| parent.is_dir()) {
        return CraftingTarget::CloneTo(parent.join(checkout_name));
    }

    CraftingTarget::PromptForParent
}

fn format_display_path(working_directory: &Path) -> SharedString {
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if let Ok(relative) = working_directory.strip_prefix(&home) {
            if relative.as_os_str().is_empty() {
                return SharedString::from("~");
            }
            return SharedString::from(format!("~/{}", relative.display()));
        }
    }
    SharedString::from(working_directory.display().to_string())
}

pub(super) struct RepoTerminalPanel {
    panel_id: SharedString,
    title: SharedString,
    display_path: SharedString,
    terminal: Entity<TerminalView>,
    visible: bool,
    _subscription: Subscription,
}

impl RepoTerminalPanel {
    pub const WIDTH: Pixels = px(520.);

    pub fn new(
        panel_id: SharedString,
        title: SharedString,
        working_directory: PathBuf,
        panels: &Entity<PanelStack>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let display_path = format_display_path(&working_directory);
        let terminal = cx.new(|cx| TerminalView::new(working_directory, window, cx));

        let subscription = cx.observe_in(panels, window, |this, panels, window, cx| {
            let visible = panels.read(cx).is_visible(PanelSlot::Split, &this.panel_id);
            if visible != this.visible {
                this.visible = visible;
                this.terminal.update(cx, |terminal, cx| {
                    terminal.set_visible(visible, cx);
                    if visible {
                        terminal.focus(window, cx);
                    }
                });
                cx.notify();
            }
        });

        Self {
            panel_id,
            title,
            display_path,
            terminal,
            visible: true,
            _subscription: subscription,
        }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal
            .update(cx, |terminal, cx| terminal.focus(window, cx));
    }
}

impl Panel for RepoTerminalPanel {
    fn title(&self, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn prefix(&self, _cx: &App) -> Option<AnyElement> {
        Some(Icon::named(IconRole::Terminal).small().into_any_element())
    }

    fn toolbar(&self, _cx: &App) -> bool {
        true
    }
}

impl Render for RepoTerminalPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let exited = self.terminal.read(cx).is_exited();

        v_flex()
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .flex_none()
                    .h_10()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .pl_3()
                    .pr_16()
                    .border_b_1()
                    .border_color(cx.theme().colors.border)
                    .child(
                        Icon::named(IconRole::Terminal)
                            .small()
                            .color(cx.theme().colors.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(cx.theme().mono_font)
                            .text_xs()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(self.display_path.clone()),
                    )
                    .when(exited, |this| {
                        this.child(Badge::new("terminal-exited", "Exited").xsmall())
                            .child(
                                Button::new("terminal-restart")
                                    .variant(ButtonVariant::Ghost)
                                    .xsmall()
                                    .icon(Icon::named(IconRole::Refresh))
                                    .label("Restart")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.terminal.update(cx, |terminal, cx| {
                                            terminal.restart(window, cx);
                                        });
                                    })),
                            )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_1()
                    .child(self.terminal.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use nostr::prelude::Keys;
    use tempfile::tempdir;

    use super::*;

    fn test_addr(identifier: &str) -> RepoAddr {
        let keys = Keys::generate();
        RepoAddr::new(keys.public_key(), identifier)
    }

    #[test]
    fn prefers_existing_local_worktree_over_other_sources() {
        let addr = test_addr("demo");
        let worktree = tempdir().unwrap();
        let associated = tempdir().unwrap();
        let recorded = tempdir().unwrap();
        let parent = tempdir().unwrap();

        let records = vec![CheckoutRecord {
            path: recorded.path().to_path_buf(),
            addr: addr.to_string(),
            last_used: 100,
        }];

        let target = resolve_crafting_target(
            &addr,
            Some(worktree.path()),
            &[associated.path().to_path_buf()],
            &records,
            Some(parent.path()),
            "demo",
        );

        assert_eq!(
            target,
            CraftingTarget::Existing(worktree.path().to_path_buf())
        );
    }

    #[test]
    fn skips_missing_worktree_and_reuses_first_existing_associated_checkout() {
        let addr = test_addr("demo");
        let root = tempdir().unwrap();
        let stale_worktree = root.path().join("deleted-worktree");
        let stale_associated = root.path().join("deleted-associated");
        let live_associated = tempdir().unwrap();
        let recorded = tempdir().unwrap();
        let parent = tempdir().unwrap();

        let records = vec![CheckoutRecord {
            path: recorded.path().to_path_buf(),
            addr: addr.to_string(),
            last_used: 200,
        }];

        let target = resolve_crafting_target(
            &addr,
            Some(&stale_worktree),
            &[stale_associated, live_associated.path().to_path_buf()],
            &records,
            Some(parent.path()),
            "demo",
        );

        assert_eq!(
            target,
            CraftingTarget::Existing(live_associated.path().to_path_buf())
        );
    }

    #[test]
    fn reuses_freshest_existing_recorded_checkout_matching_addr() {
        let addr = test_addr("demo");
        let other_addr = test_addr("other");
        let root = tempdir().unwrap();
        let older = tempdir().unwrap();
        let newer = tempdir().unwrap();
        let newest_deleted = root.path().join("deleted-newest");
        let other_repo = tempdir().unwrap();
        let parent = tempdir().unwrap();

        let records = vec![
            CheckoutRecord {
                path: older.path().to_path_buf(),
                addr: addr.to_string(),
                last_used: 10,
            },
            CheckoutRecord {
                path: newer.path().to_path_buf(),
                addr: addr.to_string(),
                last_used: 50,
            },
            CheckoutRecord {
                path: newest_deleted,
                addr: addr.to_string(),
                last_used: 99,
            },
            CheckoutRecord {
                path: other_repo.path().to_path_buf(),
                addr: other_addr.to_string(),
                last_used: 200,
            },
        ];

        let target =
            resolve_crafting_target(&addr, None, &[], &records, Some(parent.path()), "demo");

        assert_eq!(target, CraftingTarget::Existing(newer.path().to_path_buf()));
    }

    #[test]
    fn clones_into_remembered_parent_when_no_existing_checkout_found() {
        let addr = test_addr("demo");
        let parent = tempdir().unwrap();

        let target = resolve_crafting_target(&addr, None, &[], &[], Some(parent.path()), "demo");

        assert_eq!(target, CraftingTarget::CloneTo(parent.path().join("demo")));
    }

    #[test]
    fn prompts_for_parent_when_remembered_parent_is_missing_or_deleted() {
        let addr = test_addr("demo");
        let root = tempdir().unwrap();
        let deleted_parent = root.path().join("missing-parent");

        assert_eq!(
            resolve_crafting_target(&addr, None, &[], &[], None, "demo"),
            CraftingTarget::PromptForParent
        );
        assert_eq!(
            resolve_crafting_target(&addr, None, &[], &[], Some(&deleted_parent), "demo"),
            CraftingTarget::PromptForParent
        );
    }
}
