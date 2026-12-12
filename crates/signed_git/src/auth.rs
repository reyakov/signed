#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(target_arch = "wasm32")]
use std::pin::Pin;
#[cfg(target_arch = "wasm32")]
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use signed_core::canonical_repository_url;

/// Async HTTP authorization provider used by `WebRepo` on `wasm32` to mint fresh NIP-98 headers per request.
#[cfg(target_arch = "wasm32")]
pub type WebHttpAuthorizer = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + Send>>
        + Send
        + Sync,
>;

/// Repository-scoped HTTP `Authorization` headers for GRASP-08 Git Smart HTTP transports.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Default)]
pub struct GitHttpAuth {
    headers: HashMap<String, String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl GitHttpAuth {
    /// Builds an auth map from `(repository_url, authorization_header_value)` pairs.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut headers = HashMap::new();
        for (url, authorization) in pairs {
            if let Some(canonical) = canonical_repository_url(&url) {
                headers.insert(canonical.to_string(), authorization);
            }
        }
        Self { headers }
    }

    /// Builds an auth map covering a single repository URL.
    pub fn single(url: &str, authorization: String) -> Self {
        Self::from_pairs([(url.to_owned(), authorization)])
    }

    /// Returns whether no repository URLs have headers configured.
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }

    /// Returns the raw `Authorization` header value (`Nostr <base64>`) matching `url`.
    pub fn header_value(&self, url: &str) -> Option<&str> {
        let canonical = canonical_repository_url(url)?;
        self.headers.get(canonical.as_str()).map(String::as_str)
    }

    /// Returns a formatted `Authorization: <value>` line suitable for `http.extraHeader`.
    pub fn extra_header(&self, url: &str) -> Option<String> {
        self.header_value(url)
            .map(|value| format!("Authorization: {value}"))
    }
}

/// Repository-scoped HTTP `Authorization` provider for GRASP-08 Git Smart HTTP transports on `wasm32`.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
pub struct GitHttpAuth {
    authorizer: Option<WebHttpAuthorizer>,
}

#[cfg(target_arch = "wasm32")]
impl GitHttpAuth {
    /// Wraps a dynamic async authorizer callback invoked per HTTP request.
    pub fn from_authorizer(authorizer: WebHttpAuthorizer) -> Self {
        Self {
            authorizer: Some(authorizer),
        }
    }

    /// Returns whether no authorizer callback is installed.
    pub fn is_empty(&self) -> bool {
        self.authorizer.is_none()
    }

    /// Requests an `Authorization` header value (`Nostr <base64>`) for `url`.
    pub(crate) async fn header_value(&self, url: &str) -> anyhow::Result<Option<String>> {
        let Some(authorizer) = &self.authorizer else {
            return Ok(None);
        };
        authorizer(url.to_owned()).await
    }
}
