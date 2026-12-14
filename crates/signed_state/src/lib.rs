mod backend;
mod bootstrap;
#[cfg(not(target_arch = "wasm32"))]
mod checkouts;
mod credentials;
mod inbox;
#[cfg(not(target_arch = "wasm32"))]
mod local_repos;
mod patch_series;
mod push;
mod refresh;
mod repo;
mod repos;
mod state;

#[cfg(not(target_arch = "wasm32"))]
pub use backend::RepoActivity;
pub use backend::{
    AnnouncementFreshness, AnnouncementFreshnessStatus, AnnouncementRelayFreshness,
    AnnouncementRelayResult, AnnouncementRelayStatus, AnnouncementSyncOutcome, Backend,
    BackendEvent,
};
pub use bootstrap::{
    normalize_relay_list, subscribe_relays_eose, sync_bootstrap_only, user_grasp_list_event,
    user_grasp_list_servers, user_private_git_relays, user_relay_list,
};
#[cfg(not(target_arch = "wasm32"))]
pub use checkouts::CheckoutsStore;
use gpui::{App, AppContext, AsyncApp, Task};
pub use inbox::Inbox;
#[cfg(not(target_arch = "wasm32"))]
pub use local_repos::{LocalReposStore, ResolvedLocalRepo};
pub use nostr_sdk::prelude::{RelayCapabilities, RelayStatus, Timestamp};
#[cfg(not(target_arch = "wasm32"))]
pub use push::grasp_clone_url;
pub use push::{GraspServer, NonFastForwardError, PushOutcome, stage_state_event};
pub use refresh::{RefreshGate, RefreshRequest};
#[cfg(not(target_arch = "wasm32"))]
pub use repo::{AppliedPatch, CheckoutSyncStatus, PatchSource, PrCheckoutSpec, PrWorktree};
pub use repo::{RepoStore, RepoStoreEvent};
pub use repos::RepoListStore;
use settings::SettingsStore;
use signed_git::GitCache;
pub use signed_git::{Nip34Binding, Nip34Kind};
use signed_nostr::NostrBackend;
pub use state::{GitPushMode, GitPushPolicy, GitRef, PushStep, PushStepStatus, SyncState};

/// Runs I/O on a background thread natively and on the main thread in the browser.
pub trait IoSpawn {
    fn spawn_io<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static;
}

impl IoSpawn for App {
    fn spawn_io<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.background_executor().spawn(future)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.foreground_executor().spawn(future)
        }
    }
}

impl IoSpawn for AsyncApp {
    fn spawn_io<R>(&self, future: impl Future<Output = R> + Send + 'static) -> Task<R>
    where
        R: Send + 'static,
    {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.background_executor().spawn(future)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.foreground_executor().spawn(future)
        }
    }
}

/// Loads the settings, opens the nostr database and installs the stores every frontend shares.
pub fn init(cx: &mut App) -> anyhow::Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    SettingsStore::set_global(cx.new(|_| SettingsStore::new(paths::settings_file())), cx);
    #[cfg(target_arch = "wasm32")]
    SettingsStore::set_global(cx.new(|_| SettingsStore::new()), cx);

    #[cfg(not(target_arch = "wasm32"))]
    let scan_paths = {
        let settings = SettingsStore::global(cx);
        settings.read(cx).settings().local_repos.scan_paths.clone()
    };

    #[cfg(not(target_arch = "wasm32"))]
    let (client, signer) = {
        let backend = open_native_backend(cx)?;
        (backend.client, backend.signer)
    };

    #[cfg(target_arch = "wasm32")]
    let (client, signer) = {
        let backend = NostrBackend::open_web();
        (backend.client, backend.signer)
    };

    #[cfg(not(target_arch = "wasm32"))]
    GitCache::install_global_with_worktrees(paths::repos_dir(), paths::worktrees_dir());
    #[cfg(target_arch = "wasm32")]
    GitCache::install_global(cx.http_client());

    Backend::set_global(cx.new(|cx| Backend::new(client, signer, cx)), cx);
    RepoListStore::set_global(cx.new(RepoListStore::new), cx);

    #[cfg(not(target_arch = "wasm32"))]
    LocalReposStore::set_global(cx.new(|cx| LocalReposStore::new(scan_paths, cx)), cx);

    #[cfg(not(target_arch = "wasm32"))]
    CheckoutsStore::set_global(cx.new(CheckoutsStore::new), cx);

    Ok(())
}

/// Creates the data directories and opens the LMDB database, falling back to a temporary directory when it cannot be opened.
#[cfg(not(target_arch = "wasm32"))]
fn open_native_backend(cx: &App) -> anyhow::Result<NostrBackend> {
    for dir in [
        paths::nostr_dir(),
        paths::repos_dir(),
        paths::worktrees_dir(),
    ] {
        if let Err(error) = std::fs::create_dir_all(dir) {
            log::warn!("failed to create {}: {error}", dir.display());
        }
    }

    // rustls uses the `aws_lc_rs` provider by default.
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        log::debug!("a crypto provider is already installed");
    }

    let db_path = paths::nostr_dir().to_path_buf();

    let backend = match cx
        .foreground_executor()
        .block_on(NostrBackend::open(&db_path))
    {
        Ok(backend) => backend,
        Err(error) => {
            // A damaged or locked database must not keep the app from starting.
            log::error!(
                "failed to open the nostr database {}: {error:#}",
                db_path.display()
            );

            let fallback = std::env::temp_dir()
                .join("signed")
                .join(format!("nostr-fallback-{}", std::process::id()));

            let backend = std::fs::create_dir_all(&fallback)
                .map_err(anyhow::Error::from)
                .and_then(|()| {
                    cx.foreground_executor()
                        .block_on(NostrBackend::open(&fallback))
                });

            if backend.is_ok() {
                cx.show_system_notification(gpui::SystemNotification {
                    tag: "signed-nostr-db".into(),
                    title: "Nostr Storage unavailable".into(),
                    body: format!(
                        "{} could not be opened, this session uses a temporary storage",
                        db_path.display()
                    )
                    .into(),
                    actions: Vec::new(),
                });
            }

            backend?
        }
    };

    Ok(backend)
}
