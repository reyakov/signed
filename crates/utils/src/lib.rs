mod pubkey;
mod repo_url;
mod text;
mod time;
#[cfg(target_arch = "wasm32")]
pub mod web_store;

pub use pubkey::shorten_pubkey;
pub use repo_url::same_repo_url;
pub use text::{flatten_whitespace, middle_truncate};
pub use time::{latest, relative_time, relative_time_secs, sort_newest_first};
