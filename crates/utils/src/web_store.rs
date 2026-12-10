use anyhow::{Error, anyhow};

const LOCAL_STORAGE: &str = "localStorage";

fn storage() -> Result<web_sys::Storage, Error> {
    web_sys::window()
        .ok_or_else(|| anyhow!("no browser window"))?
        .local_storage()
        .map_err(|error| anyhow!("{LOCAL_STORAGE} unavailable: {error:?}"))?
        .ok_or_else(|| anyhow!("{LOCAL_STORAGE} unavailable"))
}

/// Reads a value previously written with [`set`].
pub fn get(key: &str) -> Result<Option<String>, Error> {
    storage()?
        .get_item(key)
        .map_err(|error| anyhow!("{LOCAL_STORAGE} read failed: {error:?}"))
}

/// Writes a value, replacing any previous one.
pub fn set(key: &str, value: &str) -> Result<(), Error> {
    storage()?
        .set_item(key, value)
        .map_err(|error| anyhow!("{LOCAL_STORAGE} write failed: {error:?}"))
}

/// Removes a value if it exists.
pub fn remove(key: &str) -> Result<(), Error> {
    storage()?
        .remove_item(key)
        .map_err(|error| anyhow!("{LOCAL_STORAGE} delete failed: {error:?}"))
}
