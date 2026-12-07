//! Self-update from the project's Gitea releases.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_updater::{
    Asset, EngineConfig, Error, OwnershipHints, Release, UpdateSource, Version,
    current_install_root, install, parse_tag,
};
use serde::Deserialize;

/// The project's latest non-prerelease release, as the Gitea releases API describes it.
const RELEASES_URL: &str = "https://git.reya.info/api/v1/repos/reya/signed/releases/latest";
/// The longest the lookup may take, so a dead network cannot pin the updater.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest release document accepted, far above the few kilobytes the API answers with.
const LOOKUP_LIMIT: u64 = 1 << 20;

/// The project's latest release.
pub(crate) struct ReleaseSource;

impl ReleaseSource {
    /// The source and engine for this install, or `None` when it must not update itself.
    pub(crate) fn new() -> Option<(Self, EngineConfig)> {
        // A development build must never swap itself for a release.
        if cfg!(debug_assertions) {
            return None;
        }

        let root = Self::updatable_install()?;

        let version = match Version::parse(env!("CARGO_PKG_VERSION")) {
            Ok(version) => version,
            Err(error) => {
                log::error!("failed to parse the app version: {error}");
                return None;
            }
        };

        // The tarball holds the whole `signed.app/` directory, `bin/` and `lib/` included.
        #[cfg(target_os = "linux")]
        let root = linux_app_dir(&root)?;

        Some((Self, EngineConfig::new(version).install_root(root)))
    }

    /// The running app, when only this app updates it and an update can swap it.
    fn updatable_install() -> Option<PathBuf> {
        let root = match current_install_root() {
            Ok(root) => root,
            Err(error) => {
                log::warn!("failed to locate the install: {error}");
                return None;
            }
        };

        let packaged = if cfg!(target_os = "macos") {
            root.extension().is_some_and(|extension| extension == "app")
        } else if cfg!(target_os = "linux") {
            linux_app_dir(&root).is_some()
        } else {
            true
        };

        let hints = OwnershipHints::new().query_package_database(false);

        (packaged && install::ownership(&root, &hints).is_self_update()).then_some(root)
    }
}

/// The directory the Linux tarball unpacks to, which holds `bin/`, when the app runs from inside it.
fn linux_app_dir(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    if bin.file_name()?.to_str() != Some("bin") {
        return None;
    }
    bin.parent().map(Path::to_path_buf)
}

impl UpdateSource for ReleaseSource {
    fn fetch_latest(&self) -> gpui_updater::Result<Release> {
        // Gitea answers with the release document the GitHub API is known for.
        let body = ureq::get(RELEASES_URL)
            .header("accept", "application/json")
            .config()
            .https_only(true)
            .timeout_global(Some(LOOKUP_TIMEOUT))
            .build()
            .call()
            .map_err(|error| Error::Http(error.to_string()))?
            .body_mut()
            .with_config()
            .limit(LOOKUP_LIMIT)
            .read_to_vec()
            .map_err(|error| Error::Http(error.to_string()))?;

        serde_json::from_slice::<GiteaRelease>(&body)
            .map_err(|error| Error::Parse(error.to_string()))?
            .into_latest(std::env::consts::OS, std::env::consts::ARCH)
    }
}

/// The fields of a release that the Gitea releases API returns.
#[derive(Deserialize)]
struct GiteaRelease {
    tag_name: String,
    html_url: Option<String>,
    assets: Vec<GiteaAsset>,
}

/// One file attached to a release.
#[derive(Deserialize)]
struct GiteaAsset {
    name: String,
    size: Option<u64>,
    browser_download_url: String,
}

impl GiteaRelease {
    /// The release with the artifact for `os` and `arch`.
    fn into_latest(self, os: &str, arch: &str) -> gpui_updater::Result<Release> {
        let asset = select_asset(&self.assets, os, arch).ok_or(Error::NoMatchingAsset {
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
        })?;

        let asset = Asset::new(
            &asset.name,
            &asset.browser_download_url,
            asset.size.unwrap_or(0),
        );

        let mut release = Release::new(parse_tag(&self.tag_name)?, asset);
        if let Some(url) = self.html_url.filter(|url| is_web_url(url)) {
            release = release.with_release_url(url);
        }

        Ok(release)
    }
}

/// The name fragments the release asset for `os` and `arch` contains, case-insensitively.
fn asset_patterns(os: &str, arch: &str) -> Vec<String> {
    match os {
        "macos" => vec![".dmg".into(), packager_arch(arch, "aarch64").into()],
        "windows" => vec!["setup.exe".into(), packager_arch(arch, "arm64").into()],
        _ => vec![format!("linux-{arch}.tar.gz")],
    }
}

/// The architecture token cargo-packager writes in a file name.
fn packager_arch(arch: &str, arm: &'static str) -> &'static str {
    if arch == "aarch64" { arm } else { "x64" }
}

/// The first asset whose name contains every fragment.
fn select_asset<'a>(assets: &'a [GiteaAsset], os: &str, arch: &str) -> Option<&'a GiteaAsset> {
    let fragments = asset_patterns(os, arch);
    assets.iter().find(|asset| {
        let name = asset.name.to_ascii_lowercase();
        fragments
            .iter()
            .all(|fragment| name.contains(fragment.as_str()))
    })
}

/// Whether the system browser can open `url`, so a release document cannot hand
/// the app a `file:` or `javascript:` URL.
fn is_web_url(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> GiteaAsset {
        GiteaAsset {
            name: name.to_owned(),
            size: Some(1),
            browser_download_url: format!(
                "https://git.reya.info/reya/signed/releases/download/v0.3.0/{name}"
            ),
        }
    }

    #[test]
    fn selects_the_artifact_of_each_platform() {
        // Every file the release workflow attaches to a tag.
        let assets: Vec<GiteaAsset> = [
            "Signed_0.3.0_aarch64.dmg",
            "Signed_0.3.0_x64.dmg",
            "info.reya.signed_x86_64.flatpak",
            "signed-linux-aarch64.tar.gz",
            "signed-linux-x86_64.tar.gz",
            "signed_0.3.0_amd64.snap",
            "signed_0.3.0_arm64-setup.exe",
            "signed_0.3.0_x64-setup.exe",
        ]
        .iter()
        .map(|name| asset(name))
        .collect();

        let picked = [
            ("macos", "aarch64"),
            ("macos", "x86_64"),
            ("linux", "aarch64"),
            ("linux", "x86_64"),
            ("windows", "aarch64"),
            ("windows", "x86_64"),
        ]
        .map(|(os, arch)| select_asset(&assets, os, arch).map(|asset| asset.name.as_str()));

        assert_eq!(
            picked,
            [
                Some("Signed_0.3.0_aarch64.dmg"),
                Some("Signed_0.3.0_x64.dmg"),
                Some("signed-linux-aarch64.tar.gz"),
                Some("signed-linux-x86_64.tar.gz"),
                Some("signed_0.3.0_arm64-setup.exe"),
                Some("signed_0.3.0_x64-setup.exe"),
            ]
        );
    }

    #[test]
    fn reads_the_release_document_of_gitea() -> gpui_updater::Result<()> {
        let release: GiteaRelease = serde_json::from_str(
            r#"{
                "tag_name": "v0.3.0",
                "html_url": "https://git.reya.info/reya/signed/releases/tag/v0.3.0",
                "assets": [{
                    "name": "Signed_0.3.0_aarch64.dmg",
                    "size": 17295535,
                    "browser_download_url": "https://git.reya.info/reya/signed/releases/download/v0.3.0/Signed_0.3.0_aarch64.dmg"
                }]
            }"#,
        )
        .unwrap();
        let release = release.into_latest("macos", "aarch64")?;
        assert_eq!(release.version.to_string(), "0.3.0");
        assert_eq!(release.asset.name, "Signed_0.3.0_aarch64.dmg");
        assert_eq!(release.asset.size, 17295535);
        assert_eq!(
            release.release_url.as_deref(),
            Some("https://git.reya.info/reya/signed/releases/tag/v0.3.0")
        );
        Ok(())
    }

    #[test]
    fn keeps_only_a_release_page_a_browser_can_open() {
        let release = |html_url: &str| {
            let document = format!(
                r#"{{"tag_name":"v0.3.0","html_url":"{html_url}","assets":[{{"name":"signed-linux-x86_64.tar.gz","browser_download_url":"https://git.reya.info/x.tar.gz"}}]}}"#
            );
            serde_json::from_str::<GiteaRelease>(&document)
                .unwrap()
                .into_latest("linux", "x86_64")
                .unwrap()
        };
        let page = "https://git.reya.info/reya/signed/releases/tag/v0.3.0";
        assert_eq!(release(page).release_url.as_deref(), Some(page));
        assert_eq!(release("javascript:alert(1)").release_url, None);
    }

    #[test]
    #[ignore = "reads the live releases API"]
    fn reads_the_live_release() -> gpui_updater::Result<()> {
        let release = ReleaseSource.fetch_latest()?;
        assert!(
            release
                .asset
                .url
                .starts_with("https://git.reya.info/reya/signed/releases/download/")
        );
        assert!(release.release_url.is_some());
        Ok(())
    }
}
