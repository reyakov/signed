mod http_client;

use std::sync::Arc;

use gpui::*;
use gpui_platform::application;
use settings::SettingsStore;
use signed_app::{AppAssets, AppRoot};
use ui::theme::{ActiveTheme as _, Theme};

actions!(signed, [Quit]);

fn main() {
    tracing_subscriber::fmt::init();

    let app = match http_client::ReqwestClient::new() {
        Ok(client) => application().with_http_client(Arc::new(client)),
        Err(error) => {
            tracing::error!(
                "failed to start the HTTP client, remote pictures stay unloaded: {error:#}"
            );
            application()
        }
    };

    app.with_assets(AppAssets).run(move |cx| {
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);

        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_app_identity(paths::APP_ID, paths::APP_NAME);

        ui::init(cx);

        if let Err(error) = signed_state::init(cx) {
            tracing::error!("failed to initialize application state: {error:#}");
            cx.quit();
            return;
        }
        metadata::init(cx);

        let settings = SettingsStore::global(cx);
        let appearance = settings.read(cx).settings().appearance;
        AppRoot::apply_appearance_mode(appearance, cx);

        let theme = cx.theme();
        let bounds = Bounds::centered(None, size(px(1120.0), px(750.0)), cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(960.0), px(640.0))),
            titlebar: Some(TitlebarOptions {
                title: Some("Signed".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(
                    px(12.0),
                    (theme.titlebar_height - px(16.0)) / 2.0,
                )),
            }),
            app_owns_titlebar_drag: true,
            window_background: theme.window_background,
            app_id: Some("Signed".to_owned()),
            ..Default::default()
        };

        cx.spawn(async move |cx| {
            let result = cx
                .open_window(options, |window, cx| {
                    Theme::sync_from_window(window, cx);
                    Theme::sync_window_rem_size(window, cx);

                    window
                        .observe_window_appearance(|window, cx| {
                            Theme::sync_from_window(window, cx);
                            Theme::sync_window_rem_size(window, cx);
                            cx.refresh_windows();
                        })
                        .detach();

                    AppRoot::mount(window, cx)
                })
                .await;

            if let Err(error) = result {
                tracing::error!("failed to open window: {error}");
                cx.update(|cx| cx.quit());
                return;
            }

            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
}
