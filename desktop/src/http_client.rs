//! The desktop HTTP client, on `reqwest`; adapted from the one Zed builds on it.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use futures::{FutureExt as _, TryStreamExt as _};
use gpui::http_client::http::header::HeaderValue;
use gpui::http_client::{
    AsyncBody, HttpClient, Inner, RedirectPolicy, Request, RequestTimeout, Response, Url,
};
use reqwest::redirect;

pub(crate) struct ReqwestClient {
    /// Follows redirects, which is what remote images ask for.
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}

impl ReqwestClient {
    pub(crate) fn new() -> Result<Self> {
        // GPUI's executors poll futures from their own threads, so the requests run elsewhere.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .context("starting the HTTP runtime")?;
        let client = Self::build_client(redirect::Policy::limited(100))?;
        Ok(Self { client, runtime })
    }

    fn build_client(policy: redirect::Policy) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .redirect(policy)
            .connect_timeout(Duration::from_secs(10))
            // Drops connections that silently went bad instead of reusing them.
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .http2_keep_alive_interval(Duration::from_secs(15))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .build()
            .context("building the HTTP client")
    }
}

/// Cancels the request when its caller stops waiting for it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl HttpClient for ReqwestClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        req: Request<AsyncBody>,
    ) -> futures::future::BoxFuture<'static, Result<Response<AsyncBody>>> {
        let client = self.client.clone();
        let handle = self.runtime.handle().clone();

        async move {
            let (parts, body) = req.into_parts();
            let uri = parts.uri.to_string();
            // reqwest takes the redirect policy per client, so another policy builds one.
            let client = match parts.extensions.get::<RedirectPolicy>() {
                None | Some(RedirectPolicy::FollowAll) => client,
                Some(RedirectPolicy::NoFollow) => Self::build_client(redirect::Policy::none())?,
                Some(RedirectPolicy::FollowLimit(limit)) => {
                    Self::build_client(redirect::Policy::limited(*limit as usize))?
                }
            };
            let mut request = client
                .request(parts.method, uri.clone())
                .headers(parts.headers);
            if let Some(timeout) = parts.extensions.get::<RequestTimeout>() {
                request = request.timeout(timeout.0);
            }
            let body = match body.0 {
                Inner::Empty => reqwest::Body::default(),
                Inner::Bytes(cursor) => cursor.into_inner().into(),
                // Remote images, this client's only caller, send nothing.
                Inner::AsyncReader(_) => {
                    return Err(anyhow!("streamed request bodies are unsupported"));
                }
            };

            let request = handle.spawn(async move { request.body(body).send().await });
            let _cancel = AbortOnDrop(request.abort_handle());
            let mut response = request
                .await
                .context("the HTTP request task was cancelled")?
                .with_context(|| format!("requesting {uri}"))?;
            let status = response.status();
            let version = response.version();
            let headers = std::mem::take(response.headers_mut());
            let stream = response
                .bytes_stream()
                .map_err(std::io::Error::other)
                .into_async_read();
            let mut response = Response::builder()
                .status(status.as_u16())
                .version(version)
                .body(AsyncBody::from_reader(stream))
                .context("building the HTTP response")?;
            *response.headers_mut() = headers;
            Ok(response)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::time::Duration;

    use anyhow::Result;
    use futures::AsyncReadExt as _;
    use futures::executor::block_on;
    use gpui::http_client::{
        AsyncBody, Builder, HttpClient as _, HttpRequestExt as _, RedirectPolicy,
    };

    use super::ReqwestClient;

    /// Answers one request with `head`, then holds the connection until the client leaves.
    fn serve(head: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let address = listener.local_addr().expect("the listener's address");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0; 1024];
            while let Ok(read) = stream.read(&mut buffer) {
                if read == 0 || buffer[..read].ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            if stream.write_all(head).is_err() {
                return;
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("the read timeout");
            // Holding the socket open until the client leaves is what stalls the body.
            while stream.read(&mut buffer).is_ok_and(|read| read > 0) {}
        });
        address
    }

    #[test]
    fn returns_the_status_headers_and_body() -> Result<()> {
        let address = serve(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello");
        let client = ReqwestClient::new()?;
        let request = Builder::new()
            .uri(format!("http://{address}/"))
            .follow_redirects(RedirectPolicy::FollowAll)
            .body(AsyncBody::default())?;
        let mut response = block_on(client.send(request))?;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok()),
            Some("5")
        );
        let mut body = Vec::new();
        block_on(response.body_mut().read_to_end(&mut body))?;
        assert_eq!(body, b"hello");
        Ok(())
    }

    /// GPUI gives remote images a deadline, which must also bound a stalled body.
    #[test]
    fn timeout_covers_the_response_body() -> Result<()> {
        let address = serve(b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\n\r\n");
        let client = ReqwestClient::new()?;
        let request = Builder::new()
            .uri(format!("http://{address}/"))
            .timeout(Duration::from_millis(200))
            .body(AsyncBody::default())?;
        let mut response = block_on(client.send(request))?;
        let mut body = Vec::new();
        let result = block_on(response.body_mut().read_to_end(&mut body));
        assert!(result.is_err(), "the stalled body should hit the deadline");
        Ok(())
    }
}
