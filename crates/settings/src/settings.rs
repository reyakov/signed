use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The default grasp servers, offered while the user has not published a grasp list.
pub const DEFAULT_GRASP_SERVERS: [&str; 3] = [
    "wss://relay.ngit.dev",
    "wss://gitnostr.com",
    "wss://git.shakespeare.diy",
];

/// The default bootstrap relays used for general reads and writes.
pub const DEFAULT_BOOTSTRAP_RELAYS: [&str; 2] = ["wss://relay.ditto.pub", "wss://index.ngit.dev"];

/// The default lookup relays used for NIP-65 discovery.
pub const DEFAULT_LOOKUP_RELAYS: [&str; 2] =
    ["wss://indexer.coracle.social", "wss://user.kindpag.es"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventFetchingStrategy {
    /// Only the relays declared in the repository announcement.
    Curated,
    /// Repository relays plus every maintainer's NIP-65 relays.
    #[default]
    Uncensored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraspServersSettings {
    /// Servers offered while the user has not published a grasp list, kind `10317`.
    pub default_servers: Vec<String>,
}

impl Default for GraspServersSettings {
    fn default() -> Self {
        Self {
            default_servers: DEFAULT_GRASP_SERVERS
                .iter()
                .map(|server| (*server).to_owned())
                .collect(),
        }
    }
}

impl GraspServersSettings {
    /// The configured defaults, or the built-in servers when the list is empty.
    pub fn servers(&self) -> Vec<String> {
        if self.default_servers.is_empty() {
            DEFAULT_GRASP_SERVERS
                .iter()
                .map(|server| (*server).to_owned())
                .collect()
        } else {
            self.default_servers.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelaysSettings {
    pub bootstrap_relays: Vec<String>,
    pub lookup_relays: Vec<String>,
}

impl Default for RelaysSettings {
    fn default() -> Self {
        Self {
            bootstrap_relays: DEFAULT_BOOTSTRAP_RELAYS
                .iter()
                .map(|relay| (*relay).to_owned())
                .collect(),
            lookup_relays: DEFAULT_LOOKUP_RELAYS
                .iter()
                .map(|relay| (*relay).to_owned())
                .collect(),
        }
    }
}

impl RelaysSettings {
    /// The configured bootstrap relays, or the built-in relays when empty.
    pub fn bootstrap(&self) -> Vec<String> {
        if self.bootstrap_relays.is_empty() {
            DEFAULT_BOOTSTRAP_RELAYS
                .iter()
                .map(|relay| (*relay).to_owned())
                .collect()
        } else {
            self.bootstrap_relays.clone()
        }
    }

    /// The configured lookup relays, or the built-in relays when empty.
    pub fn lookup(&self) -> Vec<String> {
        if self.lookup_relays.is_empty() {
            DEFAULT_LOOKUP_RELAYS
                .iter()
                .map(|relay| (*relay).to_owned())
                .collect()
        } else {
            self.lookup_relays.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalReposSettings {
    /// Directories scanned for local git repositories. `~/Desktop` and `~/Documents` by default.
    pub scan_paths: Vec<PathBuf>,
}

impl Default for LocalReposSettings {
    fn default() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let scan_paths = vec![paths::desktop_dir(), paths::documents_dir()];
        #[cfg(target_arch = "wasm32")]
        let scan_paths = Vec::new();

        Self { scan_paths }
    }
}

/// A checkout folder paired with its announced repository, so the New PR panel can prefill it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CheckoutRecord {
    pub path: PathBuf,
    /// Repository address as a string, `30617:<pubkey>:<id>`.
    pub addr: String,
    /// Unix seconds of the last use, for freshest-first ordering.
    pub last_used: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckoutsSettings {
    /// The latest use of a path and repo pair replaces the older record.
    pub records: Vec<CheckoutRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateRepositorySettings {
    /// The folder the create-repository dialog defaults to, the user's Desktop when unset.
    pub default_folder: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CraftingSettings {
    /// The parent folder repositories are cloned into when starting crafting.
    pub clone_folder: Option<PathBuf>,
}

/// The complete set of persisted application settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: AppearanceMode,
    pub event_fetching: EventFetchingStrategy,
    pub grasp_servers: GraspServersSettings,
    pub relays: RelaysSettings,
    pub local_repos: LocalReposSettings,
    pub checkouts: CheckoutsSettings,
    pub create_repository: CreateRepositorySettings,
    pub crafting: CraftingSettings,
}
