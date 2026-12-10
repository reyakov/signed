#![cfg(target_arch = "wasm32")]

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::*;
use settings::SettingsStore;
use signed_app::AppRoot;
use ui::theme::{ActiveTheme as _, Theme};
use universal_time::{Instant, MonotonicClock, SystemTime, WallClock, define_time_provider};
use wasm_bindgen::prelude::*;

thread_local! {
    /// Dropping the handle releases the app, so the page's lifetime must own it.
    static APPLICATION: RefCell<Option<ApplicationHandle>> = const { RefCell::new(None) };
}

/// Serves `Date.now()` as the wall clock and `performance.now()` as the monotonic clock.
struct BrowserTimeProvider;

impl WallClock for BrowserTimeProvider {
    fn system_time(&self) -> SystemTime {
        SystemTime::from_unix_duration(core::time::Duration::from_secs_f64(
            js_sys::Date::now() / 1000.0,
        ))
    }
}

impl MonotonicClock for BrowserTimeProvider {
    fn instant(&self) -> Instant {
        Instant::from_ticks(core::time::Duration::from_secs_f64(instant::now() / 1000.0))
    }
}

define_time_provider!(BrowserTimeProvider);

/// Opens the persistent nostr database; the page awaits this before `run`.
#[wasm_bindgen]
pub async fn open_database() -> Result<(), JsValue> {
    // The page runs this first, so the console logger and the panic hook have to be up already.
    gpui_platform::web_init();
    signed_nostr::web_database::open().await;
    Ok(())
}

#[wasm_bindgen]
pub fn run() -> Result<(), JsValue> {
    gpui_platform::web_init();
    let platform = Rc::new(
        gpui_platform_web::WebPlatform::new_with_backend_and_font_fallback(
            true,
            gpui_platform_web::WebBackendPreference::Auto,
            gpui_platform_web::CanvasFontFallback::EmojiAndCjk,
        ),
    );

    let fonts: Vec<Cow<'static, [u8]>> = [
        include_bytes!("../assets/fonts/inter/Inter-Regular.ttf").as_slice(),
        include_bytes!("../assets/fonts/inter/Inter-Italic.ttf").as_slice(),
        include_bytes!("../assets/fonts/inter/Inter-SemiBold.ttf").as_slice(),
        include_bytes!("../assets/fonts/inter/Inter-SemiBoldItalic.ttf").as_slice(),
        include_bytes!("../assets/fonts/lilex/Lilex-Regular.ttf").as_slice(),
        include_bytes!("../assets/fonts/lilex/Lilex-Italic.ttf").as_slice(),
        include_bytes!("../assets/fonts/lilex/Lilex-Bold.ttf").as_slice(),
        include_bytes!("../assets/fonts/lilex/Lilex-BoldItalic.ttf").as_slice(),
    ]
    .into_iter()
    .map(Cow::Borrowed)
    .collect();

    // The browser platform starts without fonts; text cannot be laid out before these load.
    platform.text_system().add_fonts(fonts).map_err(|error| {
        JsValue::from_str(&format!("failed to load the embedded fonts: {error:#}"))
    })?;

    let app = Application::with_platform(platform.clone())
        .with_http_client(Arc::new(platform.fetch_http_client()))
        .with_assets(signed_app::AppAssets);

    APPLICATION.with(|application| {
        *application.borrow_mut() = Some(app.run_embedded(|cx| {
            ui::init(cx);

            if let Err(error) = signed_state::init(cx) {
                log::error!("failed to initialize application state: {error:#}");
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
                window_background: theme.window_background,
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
                    log::error!("failed to open window: {error:#}");
                    return;
                }

                cx.update(|cx| cx.activate(true));
            })
            .detach();
        }));
    });

    Ok(())
}
