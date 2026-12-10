use gpui::{AssetSource, Result, SharedString};

/// Embeds app artwork and serves it plus the ui crate's icon set.
#[derive(rust_embed::RustEmbed)]
#[folder = "assets"]
#[exclude = "*.DS_Store"]
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(name) = path.strip_prefix("icons/") {
            return Ok(ui::Assets::get(name).map(|file| file.data));
        }
        Ok(Self::get(path).map(|file| file.data))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut files: Vec<SharedString> = ui::Assets::iter()
            .map(|name| SharedString::from(format!("icons/{name}")))
            .filter(|file| file.starts_with(path))
            .collect();

        files.extend(
            Self::iter()
                .filter(|file| file.starts_with(path))
                .map(SharedString::from),
        );

        Ok(files)
    }
}
