//! `web_fetch` — fetch a URL locally and return it as markdown. The sanctioned
//! local fallback to brokered research for simple page/doc lookups: no product
//! round trip, but also no JS rendering or search — just HTTP GET
//! + HTML→Markdown.
//!
//! Guards against SSRF: the target host is resolved and validated as a public
//! IP *before* connecting, and the connection is pinned to that validated
//! address (`reqwest::ClientBuilder::resolve`) so a second DNS lookup at
//! connect time can't rebind to an internal address. Redirects are followed
//! manually, re-validating the target at each hop, for the same reason.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use agent_core::domain::ToolKind;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::{arg_str, ToolCtx, ToolExecutor, ToolOutcome, ToolPermissionClass};
/// Hard cap on the fetched page body.
const MAX_BYTES: usize = 3_000_000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: u8 = 5;
const WEB_FETCH_USER_AGENT: &str = concat!(
    "agent-desktop/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/clark-labs-inc/clark-desktop)"
);

pub struct WebFetchTool;

impl WebFetchTool {
    pub fn new() -> Self {
        Self
    }

    fn finish_markdown(&self, md: String) -> ToolOutcome {
        ToolOutcome::ok(md)
    }
}

#[async_trait]
impl ToolExecutor for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn description(&self) -> &str {
        "Fetch a URL over HTTP(S) and return its content as markdown. Local and direct — use it \
        for simple page/doc lookups. For anything needing search, JS-rendered pages, or multi-step \
        browsing, use an installed brokered research capability instead. Never fetch URLs with `bash` — use this tool."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "The absolute http(s) URL to fetch."}
            },
            "required": ["url"]
        })
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Fetch
    }
    fn permission_class(&self) -> ToolPermissionClass {
        ToolPermissionClass::External
    }
    async fn invoke(&self, args: Value, ctx: &ToolCtx) -> ToolOutcome {
        let url = match arg_str(&args, "url") {
            Ok(u) => u,
            Err(e) => return ToolOutcome::error(e),
        };
        match fetch_markdown(&url, &ctx.cancel).await {
            Ok(md) => self.finish_markdown(md),
            Err(e) => ToolOutcome::error(e),
        }
    }
}

async fn fetch_markdown(url_str: &str, cancel: &CancellationToken) -> Result<String, String> {
    let mut current = url_str.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let url = reqwest::Url::parse(&current).map_err(|e| format!("invalid URL: {e}"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err("only http/https URLs are allowed".to_string());
        }
        let host = url.host_str().ok_or("URL has no host")?.to_string();
        let port = url.port_or_known_default().unwrap_or(443);

        let addr = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
            res = resolve_and_validate(&host, port) => res?,
        };

        let client = desktop_http::client_builder(desktop_http::ClientOptions {
            request_timeout: Some(FETCH_TIMEOUT),
            user_agent: Some(WEB_FETCH_USER_AGENT),
            ..Default::default()
        })
        .resolve(&host, addr)
        .build()
        .map_err(|e| e.to_string())?;

        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
            res = client.get(url.clone()).send() => res.map_err(|e| e.to_string())?,
        };

        if resp.status().is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect with no Location header")?
                .to_string();
            current = url
                .join(&location)
                .map_err(|e| format!("bad redirect target: {e}"))?
                .to_string();
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        if let Some(len) = resp.content_length() {
            if len as usize > MAX_BYTES {
                return Err(format!("page too large ({len} bytes, cap is {MAX_BYTES})"));
            }
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = read_capped(resp, cancel).await?;
        return decode_response_body(&bytes, content_type.as_deref());
    }
    Err("too many redirects".to_string())
}

fn decode_response_body(bytes: &[u8], content_type: Option<&str>) -> Result<String, String> {
    if let Some(content_type) = content_type {
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !is_textual_media_type(&media_type) {
            return Err(format!(
                "unsupported binary content type `{media_type}`; use a document-capable tool"
            ));
        }
    } else if binary_magic(bytes) {
        return Err(
            "unsupported binary response with no content type; use a document-capable tool"
                .to_string(),
        );
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| "response is not valid UTF-8 text; use a document-capable tool".to_string())?;
    let media_type = content_type
        .and_then(|value| value.split(';').next())
        .unwrap_or("text/html")
        .trim()
        .to_ascii_lowercase();
    if media_type == "text/html" || media_type == "application/xhtml+xml" {
        return htmd::HtmlToMarkdown::builder()
            .skip_tags(vec!["script", "style", "template", "noscript", "svg"])
            .build()
            .convert(text)
            .map_err(|error| format!("HTML->Markdown conversion failed: {error}"));
    }
    Ok(text.to_string())
}

fn is_textual_media_type(media_type: &str) -> bool {
    media_type.starts_with("text/")
        || matches!(
            media_type,
            "application/json"
                | "application/ld+json"
                | "application/xml"
                | "application/rss+xml"
                | "application/atom+xml"
                | "application/xhtml+xml"
        )
}

fn binary_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x1f\x8b")
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"%PDF-")
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
}

/// Resolve `host` and return the first address that isn't private/internal.
/// Fails closed: a host that resolves to nothing but private/internal
/// addresses (or fails to resolve at all) is refused.
async fn resolve_and_validate(host: &str, port: u16) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution failed: {e}"))?
        .collect();
    addrs
        .into_iter()
        .find(|a| is_public_ip(a.ip()))
        .ok_or_else(|| {
            format!("`{host}` resolves only to private/internal addresses — refusing to fetch")
        })
}

/// Whether `ip` is a normal public internet address — i.e. NOT loopback,
/// private (RFC1918/RFC4193), link-local, unspecified, multicast, broadcast,
/// or documentation/reserved. Used to stop the agent fetching internal
/// network services or cloud-metadata endpoints (e.g. `169.254.169.254`).
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            let is_this_network = octets[0] == 0;
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || is_cgnat
                || is_this_network)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80) // link-local fe80::/10
        }
    }
}

/// Read the response body up to `MAX_BYTES`. Exceeding the explicit safety
/// boundary is an error so accepted content is never silently altered.
async fn read_capped(
    resp: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err("cancelled".to_string()),
            next = stream.next() => next,
        };
        let Some(chunk) = chunk else { break };
        buf.extend_from_slice(&chunk.map_err(|e| e.to_string())?);
        if buf.len() > MAX_BYTES {
            return Err(format!("page too large (cap is {MAX_BYTES} bytes)"));
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_advertises_read_only_fetch_schema() {
        let t = WebFetchTool::new();
        assert_eq!(t.name(), "web_fetch");
        assert!(!t.mutating());
        assert_eq!(t.kind(), ToolKind::Fetch);
        assert_eq!(t.parameters()["required"][0], "url");
    }

    #[tokio::test]
    async fn long_markdown_is_returned_byte_for_byte() {
        let tool = WebFetchTool::new();
        let markdown = "long page\n".repeat(2_000);
        let outcome = tool.finish_markdown(markdown.clone());
        assert_eq!(outcome.content, markdown);
    }

    #[test]
    fn html_conversion_drops_executable_and_template_payloads() {
        let markdown = decode_response_body(
            b"<html><body><h1>Useful</h1><script>hugeState()</script><template>hidden</template><p>Evidence</p></body></html>",
            Some("text/html; charset=utf-8"),
        )
        .unwrap();
        assert!(markdown.contains("Useful"));
        assert!(markdown.contains("Evidence"));
        assert!(!markdown.contains("hugeState"));
        assert!(!markdown.contains("hidden"));
    }

    #[test]
    fn json_is_returned_as_text_instead_of_html_conversion() {
        let json = r#"{"value":42}"#;
        assert_eq!(
            decode_response_body(json.as_bytes(), Some("application/json")).unwrap(),
            json
        );
    }

    #[test]
    fn binary_payload_is_an_ordinary_tool_error() {
        let error = decode_response_body(b"PK\x03\x04binary", None).unwrap_err();
        assert!(error.contains("binary response"));
        let error = decode_response_body(b"%PDF-1.7", Some("application/pdf")).unwrap_err();
        assert!(error.contains("document-capable tool"));
    }

    #[test]
    fn public_ips_are_allowed() {
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap())); // Cloudflare v6
    }

    #[test]
    fn private_loopback_and_link_local_ranges_are_blocked() {
        assert!(!is_public_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("10.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("172.16.0.1".parse().unwrap()));
        assert!(!is_public_ip("192.168.1.1".parse().unwrap()));
        // Cloud-metadata endpoint (AWS/GCP/Azure) — link-local.
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert!(!is_public_ip("0.0.0.0".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("fe80::1".parse().unwrap()));
        assert!(!is_public_ip("fc00::1".parse().unwrap()));
    }

    #[tokio::test]
    async fn fetch_rejects_a_loopback_url_before_connecting() {
        let err = fetch_markdown("http://127.0.0.1:1/", &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.contains("private/internal"), "got: {err}");
    }

    #[tokio::test]
    async fn fetch_rejects_non_http_schemes() {
        let err = fetch_markdown("file:///etc/passwd", &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.contains("http"), "got: {err}");
    }
}
