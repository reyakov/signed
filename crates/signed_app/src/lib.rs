mod app;
mod assets;
mod explore;
mod identity;
mod inbox;
mod issues;
mod profile;
mod pull_requests;
mod repo;
mod settings;
mod shared;
mod titlebar;
#[cfg(not(target_arch = "wasm32"))]
mod updater;

pub use app::AppRoot;
pub use assets::AppAssets;
