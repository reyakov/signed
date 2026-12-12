#[cfg(not(target_arch = "wasm32"))]
use std::io::ErrorKind;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

#[cfg(not(target_arch = "wasm32"))]
use anyhow::Context as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ElementId, Entity, IntoElement, ParentElement as _, SharedString, Styled as _, WeakEntity,
    Window, div, px,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{AppContext as _, PathPromptOptions};
use settings::{AppearanceMode, EventFetchingStrategy, SettingsStore};
use ui::button::{Button, ButtonVariant};
use ui::common::{StyledExt as _, h_flex, v_flex};
use ui::icons::{Icon, IconRole};
use ui::input::{Input, InputState};
#[cfg(not(target_arch = "wasm32"))]
use ui::layout::root::RootContext as _;
use ui::select::{Select, SelectOption};
use ui::theme::ActiveTheme as _;
#[cfg(not(target_arch = "wasm32"))]
use ui::toast::Toast;
use ui::tooltip::Tooltip;

#[cfg(not(target_arch = "wasm32"))]
use crate::settings::PathRow;
use crate::settings::{ServerRow, SettingsDialog};
use crate::shared::labels::ServerInputExt as _;
use crate::shared::log_dropped;

#[cfg(not(target_arch = "wasm32"))]
/// The command line tools the settings row installs, by binary name.
const CLI_BINARIES: [&str; 2] = ["si", "git-remote-nostr"];

/// A settings row with the label and description on the left and the control on the right.
pub fn setting_row(
    cx: &App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .justify_between()
        .gap_4()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().font_semibold().child(title.into()))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(description.into()),
                )
                .flex_1()
                .min_w_0(),
        )
        .child(div().w(px(200.)).flex_shrink_0().child(control))
}

/// A full-width settings block with title and subtitle in one header.
pub fn setting_block(
    cx: &App,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
) -> impl IntoElement {
    v_flex()
        .w_full()
        .gap_3()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_sm().font_semibold().child(title.into()))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(description.into()),
                ),
        )
        .child(control)
}

pub fn appearance_select(cx: &App) -> impl IntoElement {
    let current = SettingsStore::global(cx).read(cx).settings().appearance;
    Select::new("settings-appearance")
        .options(vec![
            SelectOption::new(AppearanceMode::System, "System"),
            SelectOption::new(AppearanceMode::Light, "Light"),
            SelectOption::new(AppearanceMode::Dark, "Dark"),
        ])
        .selected(Some(current))
        .on_change(|value, _, cx| {
            let Some(mode) = value else {
                return;
            };
            SettingsStore::global(cx).update(cx, |store, cx| {
                store.edit(|settings| settings.appearance = mode, cx);
            });
        })
}

pub fn event_fetching_select(cx: &App) -> impl IntoElement {
    let store = SettingsStore::global(cx);
    let current = store.read(cx).settings().event_fetching;

    Select::new("settings-event-fetching")
        .options(vec![
            SelectOption::new(EventFetchingStrategy::Curated, "Curated"),
            SelectOption::new(EventFetchingStrategy::Uncensored, "Uncensored"),
        ])
        .selected(Some(current))
        .on_change(move |value, _, cx| {
            let Some(strategy) = value else {
                return;
            };

            store.update(cx, |store, cx| {
                store.edit(
                    |settings| {
                        settings.event_fetching = strategy;
                    },
                    cx,
                );
            });
        })
}

/// One editable value: a muted row with a trailing remove button.
fn editor_value_row(
    id: ElementId,
    text: SharedString,
    disabled: bool,
    on_remove: impl Fn(&mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .gap_1()
        .child(
            h_flex()
                .flex_1()
                .h_8()
                .px_2()
                .bg(cx.theme().colors.muted)
                .text_color(cx.theme().colors.muted_foreground)
                .text_xs()
                .rounded(cx.theme().radius.control)
                .child(text),
        )
        .child(
            Button::new(id)
                .icon(Icon::named(IconRole::Close))
                .variant(ButtonVariant::Ghost)
                .disabled(disabled)
                .tooltip(Tooltip::text("Remove"))
                .on_click(move |_, _, cx| {
                    on_remove(cx);
                }),
        )
}

pub fn grasp_servers_editor(
    input: &Entity<InputState>,
    servers: &[ServerRow],
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .children(servers.iter().map(|server| {
            let url = server.url.clone();

            editor_value_row(
                server.id.clone(),
                server.host.clone(),
                false,
                move |cx| {
                    let store = SettingsStore::global(cx);
                    store.update(cx, |store, cx| {
                        store.edit(
                            |settings| {
                                settings
                                    .grasp_servers
                                    .default_servers
                                    .retain(|known| known != &url);
                            },
                            cx,
                        );
                    });
                },
                cx,
            )
        }))
        .child(
            h_flex()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .child(Input::new("settings-grasp-input", input.clone())),
                )
                .child(
                    Button::new("settings-add-server")
                        .icon(Icon::named(IconRole::Plus))
                        .variant(ButtonVariant::Ghost)
                        .tooltip(Tooltip::text("Add grasp server"))
                        .on_click({
                            let input = input.clone();
                            move |_, window, cx| {
                                add_server(&input, window, cx);
                            }
                        }),
                ),
        )
}

pub fn private_relays_editor(
    this: &WeakEntity<SettingsDialog>,
    input: &Entity<InputState>,
    relays: &[ServerRow],
    busy: bool,
    error: Option<SharedString>,
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .children(relays.iter().map(|relay| {
            let url = relay.url.clone();
            let this = this.clone();

            editor_value_row(
                relay.id.clone(),
                relay.host.clone(),
                busy,
                move |cx| {
                    log_dropped(this.update(cx, |dialog, cx| {
                        dialog.remove_private_relay(url.clone(), cx);
                    }));
                },
                cx,
            )
        }))
        .child(
            h_flex()
                .gap_1()
                .child(
                    div().flex_1().child(
                        Input::new("settings-private-relay-input", input.clone())
                            .placeholder("wss://private-grasp.example"),
                    ),
                )
                .child(
                    Button::new("settings-add-private-relay")
                        .icon(Icon::named(IconRole::Plus))
                        .variant(ButtonVariant::Ghost)
                        .loading(busy)
                        .disabled(busy)
                        .tooltip(Tooltip::text("Add private Git relay"))
                        .on_click({
                            let this = this.clone();
                            move |_, window, cx| {
                                log_dropped(this.update(cx, |dialog, cx| {
                                    dialog.add_private_relay(window, cx);
                                }));
                            }
                        }),
                ),
        )
        .when_some(error, |container, error| {
            container.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().ramps.destructive.base)
                    .child(error),
            )
        })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn scan_paths_editor(
    this: &WeakEntity<SettingsDialog>,
    scan_paths: &[PathRow],
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .gap_2()
        .children(scan_paths.iter().map(|row| {
            let path = row.path.clone();
            editor_value_row(
                row.id.clone(),
                row.label.clone(),
                false,
                move |cx| {
                    let store = SettingsStore::global(cx);
                    store.update(cx, |store, cx| {
                        store.edit(
                            |settings| {
                                settings
                                    .local_repos
                                    .scan_paths
                                    .retain(|known| known != &path);
                            },
                            cx,
                        );
                    });
                },
                cx,
            )
        }))
        .child(
            h_flex().justify_end().child(
                Button::new("settings-add-path")
                    .icon(Icon::named(IconRole::Plus))
                    .label("Add directory")
                    .on_click({
                        let this = this.clone();
                        move |_, _, cx| {
                            add_scan_path(&this, cx);
                        }
                    }),
            ),
        )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn default_folder_selector(
    default_folder: &Entity<InputState>,
    this: &WeakEntity<SettingsDialog>,
) -> impl IntoElement {
    let folder = default_folder.clone();
    h_flex()
        .gap_1()
        .child(
            div()
                .flex_1()
                .child(Input::new("settings-default-folder", folder.clone())),
        )
        .child(
            Button::new("settings-choose-folder")
                .icon(Icon::named(IconRole::Folder))
                .variant(ButtonVariant::Ghost)
                .tooltip(Tooltip::text("Choose folder"))
                .on_click({
                    let this = this.clone();
                    move |_, window, cx| choose_default_folder(&folder, &this, window, cx)
                }),
        )
}

#[cfg(not(target_arch = "wasm32"))]
pub fn crafting_folder_selector(
    crafting_folder: &Entity<InputState>,
    this: &WeakEntity<SettingsDialog>,
) -> impl IntoElement {
    let folder = crafting_folder.clone();
    h_flex()
        .gap_1()
        .child(
            div().flex_1().child(
                Input::new("settings-crafting-folder", folder.clone())
                    .placeholder("Ask on first craft"),
            ),
        )
        .child(
            Button::new("settings-choose-crafting-folder")
                .icon(Icon::named(IconRole::Folder))
                .variant(ButtonVariant::Ghost)
                .tooltip(Tooltip::text("Choose folder"))
                .on_click({
                    let this = this.clone();
                    move |_, window, cx| choose_crafting_folder(&folder, &this, window, cx)
                }),
        )
}

fn add_server(input: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    let settings = SettingsStore::global(cx);
    let value = input.read(cx).value().trim().to_owned();

    if value.is_empty() {
        return;
    }

    let Some((normalized, _)) = value.normalize_server() else {
        return;
    };

    settings.update(cx, |store, cx| {
        store.edit(
            |settings| {
                if !settings.grasp_servers.default_servers.contains(&normalized) {
                    settings
                        .grasp_servers
                        .default_servers
                        .push(normalized.clone());
                }
            },
            cx,
        );
    });
    input.update(cx, |input, cx| input.set_value("", window, cx));
}

#[cfg(not(target_arch = "wasm32"))]
fn add_scan_path(this: &WeakEntity<SettingsDialog>, cx: &mut App) {
    let prompt = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: true,
        prompt: Some("Choose directories".into()),
    });

    let task = cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = prompt.await {
            cx.update(|cx| {
                let store = SettingsStore::global(cx);
                store.update(cx, |store, cx| {
                    store.edit(
                        |settings| {
                            for path in paths {
                                let path = path.to_string_lossy().to_string();
                                if !settings
                                    .local_repos
                                    .scan_paths
                                    .iter()
                                    .any(|existing| existing.to_string_lossy() == path)
                                {
                                    settings.local_repos.scan_paths.push(PathBuf::from(path));
                                }
                            }
                        },
                        cx,
                    );
                });
            });
        }
    });

    this.update(cx, |dialog, _cx| {
        dialog.tasks.push(task);
    })
    .ok();
}

#[cfg(not(target_arch = "wasm32"))]
fn choose_default_folder(
    default_folder: &Entity<InputState>,
    this: &WeakEntity<SettingsDialog>,
    window: &mut Window,
    cx: &mut App,
) {
    let handle = window.window_handle();
    let default_folder = default_folder.clone();

    let prompt = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Choose default folder".into()),
    });

    let task = cx.spawn(async move |cx| {
        if let Ok(Ok(Some(mut paths))) = prompt.await
            && let Some(path) = paths.pop()
        {
            let text = path.to_string_lossy().to_string();
            if let Err(error) = cx.update_window(handle, |_, window, cx| {
                let store = SettingsStore::global(cx);
                store.update(cx, |store, cx| {
                    store.edit(
                        |settings| settings.create_repository.default_folder = Some(path.clone()),
                        cx,
                    );
                });
                default_folder.update(cx, |input, cx| input.set_value(text, window, cx));
            }) {
                log::warn!("failed to apply default folder: {error}");
            }
        }
    });

    this.update(cx, |dialog, _cx| {
        dialog.tasks.push(task);
    })
    .ok();
}

#[cfg(not(target_arch = "wasm32"))]
fn choose_crafting_folder(
    crafting_folder: &Entity<InputState>,
    this: &WeakEntity<SettingsDialog>,
    window: &mut Window,
    cx: &mut App,
) {
    let handle = window.window_handle();
    let crafting_folder = crafting_folder.clone();

    let prompt = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Choose crafting folder".into()),
    });

    let task = cx.spawn(async move |cx| {
        if let Ok(Ok(Some(mut paths))) = prompt.await
            && let Some(path) = paths.pop()
        {
            let text = path.to_string_lossy().to_string();
            if let Err(error) = cx.update_window(handle, |_, window, cx| {
                let store = SettingsStore::global(cx);
                store.update(cx, |store, cx| {
                    store.edit(
                        |settings| settings.crafting.clone_folder = Some(path.clone()),
                        cx,
                    );
                });
                crafting_folder.update(cx, |input, cx| input.set_value(text, window, cx));
            }) {
                log::warn!("failed to apply crafting folder: {error}");
            }
        }
    });

    this.update(cx, |dialog, _cx| {
        dialog.tasks.push(task);
    })
    .ok();
}

#[cfg(not(target_arch = "wasm32"))]
/// Where the command line tools are installed.
#[derive(Clone, PartialEq, Debug)]
pub(crate) enum CliInstall {
    /// The app was built without a command line tool next to it.
    Missing,
    NotInstalled,
    Installed(PathBuf),
}

#[cfg(not(target_arch = "wasm32"))]
/// The folders the tools are installed into in order of preference, the first one that accepts it.
fn cli_install_dirs() -> Vec<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        // Windows puts this per-user folder on the PATH.
        return vec![PathBuf::from(local).join("Microsoft").join("WindowsApps")];
    }

    vec![PathBuf::from("/usr/local/bin"), paths::user_bin_dir()]
}

#[cfg(not(target_arch = "wasm32"))]
/// Where the command line tools built with this app are installed.
pub(crate) fn current_cli_install() -> CliInstall {
    let binaries = CLI_BINARIES
        .iter()
        .map(|name| paths::sibling_binary(name))
        .collect::<Vec<_>>();

    cli_install(&binaries, &cli_install_dirs())
}

#[cfg(not(target_arch = "wasm32"))]
/// Whether every tool is installed, given the folders they may live in.
pub(crate) fn cli_install(binaries: &[Option<PathBuf>], dirs: &[PathBuf]) -> CliInstall {
    let mut link = None;

    for binary in binaries {
        // A tool that was not built cannot be installed at all.
        let Some(binary) = binary else {
            return CliInstall::Missing;
        };

        let Some(name) = binary.file_name() else {
            return CliInstall::NotInstalled;
        };

        let Some(installed) = dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|link| is_install(binary, link))
        else {
            return CliInstall::NotInstalled;
        };

        link.get_or_insert(installed);
    }

    link.map_or(CliInstall::Missing, CliInstall::Installed)
}

#[cfg(not(target_arch = "wasm32"))]
/// Whether `link` is where `binary` was installed.
fn is_install(binary: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        link.is_file()
    }

    #[cfg(not(windows))]
    {
        std::fs::read_link(link).is_ok_and(|target| target == binary)
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Installs `binary` into the first folder of `dirs` that accepts it, returning the installed path.
pub(crate) fn install_cli_binary(binary: &Path, dirs: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let mut failure = None;

    for dir in dirs {
        match install_into(binary, dir) {
            Ok(link) => return Ok(link),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => return Err(error.into()),
            Err(error) => failure = Some(error),
        }
    }

    let failure =
        failure.unwrap_or_else(|| std::io::Error::other("there is no folder to install into"));

    Err(failure.into())
}

#[cfg(not(target_arch = "wasm32"))]
/// Links `binary` into `dir`, creating the folder when it does not exist yet.
fn install_into(binary: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    let name = binary
        .file_name()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "the binary has no name"))?;
    let link = dir.join(name);

    if let Err(error) = replace_link(binary, &link) {
        if error.kind() != ErrorKind::NotFound {
            return Err(error);
        }

        std::fs::create_dir_all(dir)?;
        replace_link(binary, &link)?;
    }

    Ok(link)
}

#[cfg(not(target_arch = "wasm32"))]
/// Points `link` at `binary`, replacing a previous install and leaving any other file untouched.
fn replace_link(binary: &Path, link: &Path) -> std::io::Result<()> {
    if let Ok(metadata) = link.symlink_metadata() {
        // A previous install is a symlink, or a copy on Windows.
        if metadata.file_type().is_symlink() || cfg!(windows) {
            std::fs::remove_file(link)?;
        } else {
            return Err(std::io::Error::new(
                ErrorKind::AlreadyExists,
                format!("{} already exists and was left untouched", link.display()),
            ));
        }
    }

    #[cfg(windows)]
    {
        std::fs::copy(binary, link)?;
    }

    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(binary, link)?;
    }

    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
/// The description of the command line tool row for the current install state.
pub(crate) fn cli_description(cli: &CliInstall) -> SharedString {
    match cli {
        CliInstall::Missing => {
            "The command line tools were not found next to the app, so there is nothing to install."
                .into()
        }
        CliInstall::NotInstalled => {
            "Install the `si` command and the `git-remote-nostr` helper, which lets plain `git` clone \
             and push `nostr://` URLs."
                .into()
        }
        CliInstall::Installed(link) => format!(
            "`si` and `git-remote-nostr` are installed in {}. The folder must be on your PATH.",
            link.parent().unwrap_or(link).display()
        )
        .into(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The button of the command line tool row.
pub(crate) fn install_cli_button(
    this: &WeakEntity<SettingsDialog>,
    cli: &CliInstall,
) -> impl IntoElement {
    let label = match cli {
        CliInstall::Installed(_) => "Reinstall",
        _ => "Install",
    };

    Button::new("settings-install-cli")
        .label(label)
        .w_full()
        .disabled(matches!(cli, CliInstall::Missing))
        .on_click({
            let this = this.clone();
            move |_, _, cx| {
                let installed = CLI_BINARIES.iter().try_for_each(|name| {
                    let binary = paths::sibling_binary(name).with_context(|| {
                        format!("the `{name}` binary was not found next to the app")
                    })?;

                    install_cli_binary(&binary, &cli_install_dirs()).map(|_| ())
                });

                log_dropped(this.update(cx, |dialog, cx| {
                    dialog.cli = current_cli_install();

                    if let Err(error) = &installed {
                        cx.toast(
                            Toast::new(format!(
                                "Failed to install the command line tools: {error:#}"
                            ))
                            .icon(IconRole::Warning),
                        );
                    }

                    cx.notify();
                }));
            }
        })
}
