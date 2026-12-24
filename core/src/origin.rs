//! Who is asking: canonical origins and the ids permissions are bound to.

use url::Url;
use uuid::Uuid;

pub const EXTENSION: &str = "frame-extension";
pub const INTERNAL: &str = "frame-internal";
pub const SEND: &str = "http://send.frame.eth.localhost:8421";
pub const DEPLOY: &str = "http://deploy.saf0o.localhost:8421";
const MAX_LENGTH: usize = 2048;

/// How a request reached the wallet. The source is part of the origin id, so a second companion install
/// never inherits the first one's permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invoker {
    Direct,
    Companion { source_id: String },
    Native { source_id: String },
    Internal,
    Managed,
}

impl Invoker {
    pub fn provenance(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Companion { .. } => "companion",
            Self::Native { .. } => "native",
            Self::Internal => "internal",
            Self::Managed => "managed",
        }
    }

    pub fn origin_id(&self, origin: &str) -> String {
        let source = match self {
            Self::Internal | Self::Managed => return Uuid::new_v5(&Uuid::NAMESPACE_DNS, origin.as_bytes()).to_string(),
            Self::Companion { source_id } | Self::Native { source_id } => source_id,
            Self::Direct => "",
        };
        let name = format!("{}\0{source}\0{origin}", self.provenance());
        Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
    }
}

pub fn is_owned(name: &str) -> bool {
    [EXTENSION, INTERNAL, SEND, DEPLOY].contains(&name)
}

/// The canonical form of an external origin, or `None` when it is not one.
pub fn canonical(origin: &str) -> Option<String> {
    if origin.len() > MAX_LENGTH {
        return None;
    }
    let (scheme, rest) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if ["chrome-extension", "moz-extension", "safari-web-extension"].contains(&scheme.as_str()) {
        let valid = !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        return valid.then(|| origin.to_ascii_lowercase());
    }
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if !["http", "https", "ws", "wss"].contains(&scheme.as_str())
        || host.is_empty()
        || host.contains(['/', '?', '#', '\\', '@'])
        || origin.contains(char::is_whitespace)
    {
        return None;
    }
    Some(Url::parse(origin).ok()?.origin().ascii_serialization())
}

/// Page origins from the companion must already be canonical http(s); anything else is a forged field.
pub fn is_page_origin(origin: &str) -> bool {
    (origin.starts_with("http://") || origin.starts_with("https://")) && canonical(origin).as_deref() == Some(origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ids computed by the Electron app. Permissions are keyed by them, so an imported profile needs the same ids.
    #[test]
    fn ids_match_the_electron_app() {
        let companion = Invoker::Companion { source_id: "abc".into() };
        assert_eq!(
            companion.origin_id("https://app.uniswap.org"),
            include_str!("../tests/fixtures/origin-companion.txt").trim()
        );
        assert_eq!(
            Invoker::Internal.origin_id(EXTENSION),
            include_str!("../tests/fixtures/origin-internal.txt").trim()
        );
        assert_eq!(
            Invoker::Direct.origin_id("https://a.b"),
            include_str!("../tests/fixtures/origin-direct.txt").trim()
        );
    }

    #[test]
    fn only_bare_origins_are_canonical() {
        assert_eq!(canonical("HTTPS://App.Example:443/").as_deref(), Some("https://app.example"));
        assert_eq!(canonical("moz-extension://AB-1").as_deref(), Some("moz-extension://ab-1"));
        for bad in [
            "null",
            "https://",
            "https://a/b",
            "https://u:p@a",
            "https://a?x",
            " https://a",
            "file://a",
            "https://a\\b",
        ] {
            assert_eq!(canonical(bad), None, "{bad}");
        }
        assert!(!is_page_origin("https://a/"));
        assert!(!is_page_origin("moz-extension://ab"));
    }
}
