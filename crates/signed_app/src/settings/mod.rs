mod helpers;

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

#[cfg(not(target_arch = "wasm32"))]
use gpui::Task;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, Window, px,
};
#[cfg(not(target_arch = "wasm32"))]
use helpers::{
    CliInstall, cli_description, crafting_folder_selector, current_cli_install,
    default_folder_selector, install_cli_button, scan_paths_editor,
};
use helpers::{
    appearance_select, event_fetching_select, grasp_servers_editor, setting_block, setting_row,
};
use settings::SettingsStore;
use ui::alert::{Alert, AlertSeverity};
use ui::common::v_flex;
use ui::dialog::{Dialog, DialogHandle};
use ui::input::InputState;
use ui::separator::Separator;

use crate::shared::labels::{RelayHostExt as _, ServerInputExt as _};
use crate::shared::log_dropped;

/// One grasp server row, with its display strings built when settings change.
#[derive(Clone)]
pub(crate) struct ServerRow {
    pub(crate) id: ElementId,
    /// The stored server URL.
    pub(crate) url: String,
    /// The host shown on the row.
    pub(crate) host: SharedString,
}

#[cfg(not(target_arch = "wasm32"))]
/// One scan path row, with its label built when settings change.
#[derive(Clone)]
pub(crate) struct PathRow {
    pub(crate) id: ElementId,
    pub(crate) path: PathBuf,
    pub(crate) label: SharedString,
}

pub struct SettingsDialog {
    handle: DialogHandle,
    grasp_input: Entity<InputState>,
    #[cfg(not(target_arch = "wasm32"))]
    default_folder: Entity<InputState>,
    #[cfg(not(target_arch = "wasm32"))]
    crafting_folder: Entity<InputState>,
    /// Grasp server rows, rebuilt when the settings change.
    servers: Vec<ServerRow>,
    #[cfg(not(target_arch = "wasm32"))]
    /// Scan path rows, rebuilt when the settings change.
    scan_paths: Vec<PathRow>,
    #[cfg(not(target_arch = "wasm32"))]
    /// Where the `si` command is installed.
    cli: CliInstall,
    #[cfg(not(target_arch = "wasm32"))]
    /// Prompts this dialog started, cancelled when it drops.
    tasks: Vec<Task<()>>,
    /// Rebuilds the rows when the settings change.
    _subscription: Option<Subscription>,
}

impl SettingsDialog {
    pub fn new(cx: &mut App) -> Entity<Self> {
        let store = SettingsStore::global(cx);
        #[cfg(not(target_arch = "wasm32"))]
        let settings = store.read(cx).settings().clone();
        let grasp_input = InputState::new(cx);

        #[cfg(not(target_arch = "wasm32"))]
        let folder = settings
            .create_repository
            .default_folder
            .clone()
            .unwrap_or_else(paths::desktop_dir);

        #[cfg(not(target_arch = "wasm32"))]
        let default_folder = InputState::builder()
            .text(folder.to_string_lossy())
            .read_only()
            .build(cx);

        #[cfg(not(target_arch = "wasm32"))]
        let crafting_path = settings
            .crafting
            .clone_folder
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();

        #[cfg(not(target_arch = "wasm32"))]
        let crafting_folder = InputState::builder()
            .text(crafting_path)
            .read_only()
            .build(cx);

        let dialog = cx.new(|cx: &mut Context<Self>| {
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                log_dropped(weak.update(cx, |dialog, cx| {
                    dialog.rebuild_rows(cx);
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        dialog.cli = current_cli_install();
                    }
                }));
            });

            Self {
                handle: DialogHandle::new(true),
                grasp_input,
                #[cfg(not(target_arch = "wasm32"))]
                default_folder,
                #[cfg(not(target_arch = "wasm32"))]
                crafting_folder,
                servers: Vec::new(),
                #[cfg(not(target_arch = "wasm32"))]
                scan_paths: Vec::new(),
                #[cfg(not(target_arch = "wasm32"))]
                cli: CliInstall::Missing,
                #[cfg(not(target_arch = "wasm32"))]
                tasks: Vec::new(),
                _subscription: None,
            }
        });

        dialog.update(cx, |dialog, cx| {
            dialog._subscription = Some(cx.observe(&store, |this, _store, cx| {
                this.rebuild_rows(cx);
                cx.notify();
            }));
        });

        dialog
    }

    /// Rebuilds the row caches from the current settings.
    fn rebuild_rows(&mut self, cx: &App) {
        let store = SettingsStore::global(cx);
        let settings = store.read(cx).settings();

        self.servers = settings
            .grasp_servers
            .default_servers
            .iter()
            .map(|url| ServerRow {
                id: ElementId::from((
                    ElementId::from("settings-remove-server"),
                    SharedString::from(url.clone()),
                )),
                url: url.clone(),
                host: url.normalize_server().map_or_else(
                    || SharedString::from(url.clone()),
                    |(_, relay)| relay.host_label(),
                ),
            })
            .collect();

        #[cfg(not(target_arch = "wasm32"))]
        {
            self.scan_paths = settings
                .local_repos
                .scan_paths
                .iter()
                .map(|path| PathRow {
                    id: ElementId::from((
                        ElementId::from("settings-remove-path"),
                        SharedString::from(path.display().to_string()),
                    )),
                    path: path.clone(),
                    label: SharedString::from(path.display().to_string()),
                })
                .collect();
        }
    }

    /// The rows that configure the local folders and the command line tool.
    #[cfg(not(target_arch = "wasm32"))]
    fn render_local_settings(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        const SCAN_DESC: &str = "Directories scanned for local git repositories.";
        const FOLDER_DESC: &str = "The folder for newly created repositories.";
        const CRAFTING_FOLDER_DESC: &str =
            "The folder repositories are cloned into when you start crafting.";

        let this = cx.weak_entity();

        vec![
            Separator::horizontal().into_any_element(),
            setting_block(
                cx,
                "Crafting Folder",
                CRAFTING_FOLDER_DESC,
                crafting_folder_selector(&self.crafting_folder, &this),
            )
            .into_any_element(),
            setting_block(
                cx,
                "Scan Directories",
                SCAN_DESC,
                scan_paths_editor(&this, &self.scan_paths, cx),
            )
            .into_any_element(),
            setting_block(
                cx,
                "Default Folder",
                FOLDER_DESC,
                default_folder_selector(&self.default_folder, &this),
            )
            .into_any_element(),
            Separator::horizontal().into_any_element(),
            setting_row(
                cx,
                "Command Line Tool",
                cli_description(&self.cli),
                install_cli_button(&this, &self.cli),
            )
            .into_any_element(),
        ]
    }

    /// The browser has no local folders or command line tool to configure.
    #[cfg(target_arch = "wasm32")]
    fn render_local_settings(&self, _cx: &mut Context<Self>) -> Vec<AnyElement> {
        Vec::new()
    }
}

impl Render for SettingsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        const APPEARANCE_DESC: &str =
            "Choose whether the app follows the system theme or uses a light/dark theme.";
        const FETCH_DESC: &str = "Curated fetches events from relays in the repository's announcement. Uncensored also fetches from every maintainer's relays.";
        const GRASP_DESC: &str =
            "Servers used to host your git repositories via the Grasp protocol";

        let grasp_input = self.grasp_input.clone();
        let servers = self.servers.clone();
        let local_settings = self.render_local_settings(cx);

        Dialog::new("settings-dialog")
            .handle(self.handle.clone())
            .width(px(600.))
            .height(px(560.))
            .title("Settings")
            .content(move |_, cx| {
                let store = SettingsStore::global(cx);
                let error = store.read(cx).error.clone();

                v_flex()
                    .gap_4()
                    .when_some(error, |this, error| {
                        this.child(
                            Alert::new("settings-error")
                                .severity(AlertSeverity::Danger)
                                .style(ui::alert::AlertStyle::Inline)
                                .title("Settings are not saved")
                                .message(error),
                        )
                    })
                    .child(setting_row(
                        cx,
                        "Appearance",
                        APPEARANCE_DESC,
                        appearance_select(cx),
                    ))
                    .child(Separator::horizontal())
                    .child(setting_row(
                        cx,
                        "Event Fetching Strategy",
                        FETCH_DESC,
                        event_fetching_select(cx),
                    ))
                    .child(Separator::horizontal())
                    .child(setting_block(
                        cx,
                        "Grasp Servers",
                        GRASP_DESC,
                        grasp_servers_editor(&grasp_input, &servers, cx),
                    ))
                    .children(local_settings)
            })
    }
}
