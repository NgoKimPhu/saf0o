//! The only way out besides the user's own network nodes: a short list of fixed hosts. A mistake elsewhere, or in
//! a dependency that uses this, cannot send data to another place. `clippy.toml` forbids other HTTP clients.

use std::time::Duration;

use reqwest::{Client, Method, StatusCode, redirect::Policy};
use serde_json::Value;
use url::Url;

const HOSTS: [&str; 14] = [
    "api.etherscan.io",
    "api.g.alchemy.com",
    "api.geckoterminal.com",
    "api.github.com",
    "assets.coingecko.com",
    "chainlist.org",
    "coins.llama.fi",
    "data.trezor.io",
    "extension.blocksec.com",
    "github.com",
    "lb.drpc.org",
    "release-assets.githubusercontent.com",
    "sourcify.dev",
    "tokens.uniswap.org",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Not one of our hosts, or not https.
    Forbidden,
    /// The server gave this status.
    Status(StatusCode),
    TooLarge,
    /// No answer, or not the expected kind.
    Failed,
}

pub struct Ask<'a> {
    pub method: Method,
    pub url: Url,
    pub headers: &'a [(&'static str, &'a str)],
    pub body: Option<String>,
    pub limit: usize,
    pub timeout: Duration,
    /// A host the owner of an ENS name chose, or a block explorer. See `is_public`.
    pub gateway: bool,
}

impl<'a> Ask<'a> {
    /// A plain request. The URL is one of ours, with encoded parts.
    pub fn get(url: &str) -> Result<Self, Problem> {
        let url = Url::parse(url).map_err(|_| Problem::Forbidden)?;
        let timeout = Duration::from_secs(10);
        Ok(Self { method: Method::GET, url, headers: &[], body: None, limit: 1024 * 1024, timeout, gateway: false })
    }

    pub fn limit(mut self, bytes: usize) -> Self {
        self.limit = bytes;
        self
    }

    pub fn post(mut self, headers: &'a [(&'static str, &'a str)], body: String) -> Self {
        (self.method, self.headers, self.body) = (Method::POST, headers, Some(body));
        self
    }

    pub async fn bytes(self) -> Result<(StatusCode, Vec<u8>), Problem> {
        self.follow().await.map(|(status, _, bytes)| (status, bytes))
    }

    /// Also gives the address the server sends us to. Errors never contain the URL: it can hold a key or an address.
    pub async fn follow(self) -> Result<(StatusCode, Option<String>, Vec<u8>), Problem> {
        if !(allowed(&self.url) || self.gateway && is_public(&self.url)) {
            log::error!("a request to an unlisted host was stopped");
            return Err(Problem::Forbidden);
        }
        let client = client(self.timeout).ok_or(Problem::Failed)?;
        #[cfg(debug_assertions)]
        let url = redirected(self.url);
        #[cfg(not(debug_assertions))]
        let url = self.url;
        let mut request = client.request(self.method, url);
        for (name, value) in self.headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = self.body {
            request = request.body(body);
        }
        let mut response = request.send().await.map_err(|_| Problem::Failed)?;
        let (status, mut bytes) = (response.status(), Vec::new());
        let next = response.headers().get("location").and_then(|next| next.to_str().ok()).map(str::to_owned);
        while let Some(chunk) = response.chunk().await.map_err(|_| Problem::Failed)? {
            if bytes.len() + chunk.len() > self.limit {
                return Err(Problem::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, next, bytes))
    }

    pub async fn json(self) -> Result<Value, Problem> {
        let (status, bytes) = self.bytes().await?;
        if !status.is_success() {
            return Err(Problem::Status(status));
        }
        serde_json::from_slice(&bytes).map_err(|_| Problem::Failed)
    }
}

/// The end-to-end tests answer for the outside services. Release builds do not contain this.
#[cfg(debug_assertions)]
pub(crate) fn redirected(url: Url) -> Url {
    let Ok(fake) = std::env::var("SAF0O_FAKE_WEB") else { return url };
    let query = url.query().map(|query| format!("?{query}")).unwrap_or_default();
    let place = format!("{fake}/{}{}{query}", url.host_str().unwrap_or_default(), url.path());
    Url::parse(&place).expect("SAF0O_FAKE_WEB is a URL")
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https" && url.port().is_none() && url.host_str().is_some_and(|host| HOSTS.contains(&host))
}

/// A named host on the internet, and never this computer or its network. Only for a name the user typed
/// and the explorers of networks: the host learns the user's IP address, and the name.
fn is_public(url: &Url) -> bool {
    let local = |host: &str| ["localhost", "local", "internal", "lan", "home", "arpa"].contains(&host);
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.domain().is_some_and(|host| host.rsplit_once('.').is_some_and(|(_, end)| !end.is_empty() && !local(end)))
}

/// Never follows a redirect: it could lead to any host.
#[expect(clippy::disallowed_methods, reason = "the one place that makes HTTP clients")]
pub(crate) fn client(timeout: Duration) -> Option<Client> {
    Client::builder().redirect(Policy::none()).timeout(timeout).build().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_send_requests_into_the_users_network() {
        let ok = |url: &str| is_public(&Url::parse(url).unwrap());
        assert!(ok("https://api.coinbase.com/api/v1/domain/resolver/resolveDomain/0x/0x"));
        for bad in [
            "http://gateway.example/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://[::1]/",
            "https://localhost/",
            "https://router.lan/",
            "https://printer/",
            "https://gateway.example:8443/",
            "https://user@gateway.example/",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    #[test]
    fn only_listed_hosts_can_be_reached() {
        let ok = |url: &str| allowed(&Url::parse(url).unwrap());
        assert!(ok("https://coins.llama.fi/prices"));
        for bad in [
            "http://coins.llama.fi/",
            "https://coins.llama.fi.evil.example/",
            "https://coins.llama.fi@evil.example/",
            "https://coins.llama.fi:8443/",
            "https://evil.example/?coins.llama.fi",
            "https://127.0.0.1/",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    /// MetaSleuth's Cloudflare check refuses HTTP/1.1 with the same headers and accepts HTTP/2 (tried 2026-12-25).
    /// The client offers h2 in the TLS hello; this reads the hello and checks the offer.
    #[tokio::test]
    async fn the_client_offers_http2() {
        use tokio::io::AsyncReadExt;
        #[expect(deprecated, reason = "the same provider as `Wallet::open`")]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://127.0.0.1:{}/", listener.local_addr().unwrap().port());
        tokio::spawn(async move { client(Duration::from_secs(2)).unwrap().get(url).send().await });
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut hello = vec![0; 4096];
        let read = socket.read(&mut hello).await.unwrap();
        assert!(hello[..read].windows(12).any(|part| part == b"\x02h2\x08http/1.1"), "no h2 in the ALPN list");
    }
}
