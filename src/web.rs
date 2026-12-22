use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{ACCEPT, CONTENT_TYPE, LOCATION},
    redirect::Policy,
    Client, Response, StatusCode, Url,
};
use scraper::{Html, Selector};
use serde::Serialize;
use tokio::net::lookup_host;

pub const DISCORD_USER_AGENT: &str =
    "Mozilla/5.0 (compatible; Discordbot/2.0; +https://discordapp.com)";
pub const MAX_PAGE_TEXT_CHARS: usize = 4_000;
const MAX_TITLE_CHARS: usize = 200;
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const TEXT_RENDER_WIDTH: usize = 1_000;

#[derive(Clone, Copy)]
enum ContentKind {
    Html,
    PlainText,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct WebPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    text: String,
    truncated: bool,
}

pub struct WebBrowser {
    client: Client,
    allow_private_addresses: bool,
}

impl WebBrowser {
    pub fn new() -> Result<Self> {
        Self::with_address_policy(false)
    }

    fn with_address_policy(allow_private_addresses: bool) -> Result<Self> {
        let client = Client::builder()
            .user_agent(DISCORD_USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            // Redirects are followed manually so every destination can be validated.
            .redirect(Policy::none())
            // Direct connections ensure the validating DNS resolver cannot be bypassed by a proxy.
            .no_proxy()
            .dns_resolver(Arc::new(SafeResolver {
                allow_private_addresses,
            }))
            .build()
            .context("failed to build webpage HTTP client")?;

        Ok(Self {
            client,
            allow_private_addresses,
        })
    }

    #[cfg(test)]
    fn for_tests() -> Self {
        Self::with_address_policy(true).unwrap()
    }

    pub async fn browse(&self, url: &str) -> Result<WebPage> {
        tokio::time::timeout(FETCH_TIMEOUT, self.browse_inner(url))
            .await
            .map_err(|_| anyhow::anyhow!("webpage fetch timed out after 20 seconds"))?
    }

    async fn browse_inner(&self, raw_url: &str) -> Result<WebPage> {
        let mut url = validate_webpage_url(raw_url, self.allow_private_addresses)?;
        let mut redirect_count = 0;

        loop {
            let response = self
                .client
                .get(url.clone())
                .header(ACCEPT, "text/html, application/xhtml+xml, text/plain;q=0.9")
                .send()
                .await
                .context("failed to fetch webpage")?;

            if is_redirect(response.status()) {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .ok_or_else(|| anyhow::anyhow!("webpage redirect had no Location header"))?
                    .to_str()
                    .context("webpage redirect Location was not valid text")?;
                if redirect_count >= MAX_REDIRECTS {
                    bail!("webpage exceeded the {MAX_REDIRECTS}-redirect limit");
                }
                redirect_count += 1;
                url = validate_webpage_url(
                    url.join(location)
                        .context("webpage redirect URL was invalid")?
                        .as_str(),
                    self.allow_private_addresses,
                )?;
                continue;
            }

            let status = response.status();
            if !status.is_success() {
                bail!("webpage returned HTTP {status}");
            }

            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .ok_or_else(|| anyhow::anyhow!("webpage had no Content-Type header"))?
                .to_str()
                .context("webpage Content-Type was not valid text")?;
            let content_kind = parse_content_kind(content_type)?;
            let body = read_bounded_body(response).await?;
            let body = String::from_utf8_lossy(&body).into_owned();

            return match content_kind {
                ContentKind::Html => {
                    // Parsing up to 2 MiB of hostile HTML can be CPU-intensive; keep it off the
                    // async worker. The download bound also bounds the work this task must do.
                    tokio::task::spawn_blocking(move || extract_html_page(&body))
                        .await
                        .context("webpage HTML extraction task failed")?
                }
                ContentKind::PlainText => extract_plain_text_page(&body),
            };
        }
    }
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn validate_webpage_url(raw_url: &str, allow_private_addresses: bool) -> Result<Url> {
    if raw_url.trim() != raw_url || raw_url.is_empty() {
        bail!("webpage URL must be nonempty and have no surrounding whitespace");
    }

    let mut url = Url::parse(raw_url).context("webpage URL was invalid")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("webpage URL must use HTTP or HTTPS");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("webpage URL must not contain credentials");
    }

    if !allow_private_addresses {
        match url.host() {
            Some(url::Host::Ipv4(address)) if !is_public_ipv4(address) => {
                bail!("webpage URL points to a private or non-public address")
            }
            Some(url::Host::Ipv6(address)) if !is_public_ipv6(address) => {
                bail!("webpage URL points to a private or non-public address")
            }
            _ => {}
        }
    }

    if url.host().is_none() {
        bail!("webpage URL must include a host");
    }
    // Fragments are client-side only and need not be retained in fetch requests.
    url.set_fragment(None);
    Ok(url)
}

fn parse_content_kind(content_type: &str) -> Result<ContentKind> {
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if media_type.eq_ignore_ascii_case("text/html")
        || media_type.eq_ignore_ascii_case("application/xhtml+xml")
    {
        Ok(ContentKind::Html)
    } else if media_type.eq_ignore_ascii_case("text/plain") {
        Ok(ContentKind::PlainText)
    } else {
        bail!("unsupported webpage Content-Type: {media_type}")
    }
}

async fn read_bounded_body(mut response: Response) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_DOWNLOAD_BYTES as u64)
    {
        bail!("webpage exceeded the 2 MiB download limit");
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed while reading webpage body")?
    {
        if body.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            bail!("webpage exceeded the 2 MiB download limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn extract_html_page(html: &str) -> Result<WebPage> {
    let mut document = Html::parse_document(html);
    remove_non_content_elements(&mut document);

    let title_selector = Selector::parse("title").expect("the title selector is valid");
    let title = document
        .select(&title_selector)
        .next()
        .map(|element| element.text().collect::<String>())
        .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|title| !title.is_empty())
        .map(|title| title.chars().take(MAX_TITLE_CHARS).collect());

    // Prefer the article itself when available so related links and comments in <main> are omitted.
    let content_selector =
        Selector::parse("article, main, body").expect("the content selector is valid");
    let article_selector = Selector::parse("article").expect("the article selector is valid");
    let main_selector = Selector::parse("main").expect("the main selector is valid");
    let body_selector = Selector::parse("body").expect("the body selector is valid");
    let selected = document
        .select(&article_selector)
        .next()
        .or_else(|| document.select(&main_selector).next())
        .or_else(|| document.select(&body_selector).next())
        .or_else(|| document.select(&content_selector).next())
        .ok_or_else(|| anyhow::anyhow!("webpage had no readable content element"))?;

    let rendered = html2text::config::plain_no_decorate()
        .link_footnotes(false)
        .no_table_borders()
        .allow_width_overflow()
        .string_from_read(selected.inner_html().as_bytes(), TEXT_RENDER_WIDTH)
        .context("failed to convert webpage HTML to text")?;
    make_page(title, &rendered)
}

fn remove_non_content_elements(document: &mut Html) {
    let noise_selector = Selector::parse(
        "script, style, noscript, nav, footer, aside, form, iframe, object, embed, svg, canvas, template, [hidden], [aria-hidden='true']",
    )
    .expect("the non-content selector is valid");
    let all_selector = Selector::parse("*").expect("the all-elements selector is valid");
    let hidden_ids = document
        .select(&all_selector)
        .filter(|element| {
            element.value().attr("style").is_some_and(|style| {
                let style = style
                    .chars()
                    .filter(|character| !character.is_whitespace())
                    .collect::<String>()
                    .to_lowercase();
                style.contains("display:none") || style.contains("visibility:hidden")
            })
        })
        .map(|element| element.id())
        .collect::<Vec<_>>();
    let noise_ids = document
        .select(&noise_selector)
        .map(|element| element.id())
        .collect::<Vec<_>>();

    for id in noise_ids.into_iter().chain(hidden_ids) {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
}

fn extract_plain_text_page(text: &str) -> Result<WebPage> {
    make_page(None, text)
}

fn make_page(title: Option<String>, text: &str) -> Result<WebPage> {
    let text = compact_text(text);
    if text.is_empty() {
        bail!("webpage contained no readable text");
    }
    let (text, truncated) = truncate_text(&text, MAX_PAGE_TEXT_CHARS);
    Ok(WebPage {
        title,
        text,
        truncated,
    })
}

fn compact_text(text: &str) -> String {
    let mut compact = String::with_capacity(text.len());
    let mut previous_line_was_blank = false;

    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            previous_line_was_blank = true;
            continue;
        }

        if !compact.is_empty() {
            compact.push('\n');
            if previous_line_was_blank {
                compact.push('\n');
            }
        }
        compact.push_str(line);
        previous_line_was_blank = false;
    }

    compact
}

fn truncate_text(text: &str, max_chars: usize) -> (String, bool) {
    let mut characters = text.char_indices();
    let Some((hard_end, _)) = characters.nth(max_chars) else {
        return (text.to_owned(), false);
    };
    let prefix = &text[..hard_end];

    // Prefer a nearby paragraph boundary, but do not throw away most of the budget when a page has
    // one unusually long paragraph. text[..hard_end] always ends on a UTF-8 character boundary.
    let paragraph_end = prefix
        .rfind("\n\n")
        .filter(|end| prefix[..*end].chars().count() >= max_chars.saturating_mul(3) / 4);
    let end = paragraph_end.unwrap_or(prefix.len());
    (prefix[..end].trim_end().to_owned(), true)
}

struct SafeResolver {
    allow_private_addresses: bool,
}

impl Resolve for SafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let allow_private_addresses = self.allow_private_addresses;
        Box::pin(async move {
            let addresses = lookup_host((host.as_str(), 0))
                .await?
                .collect::<Vec<SocketAddr>>();
            if addresses.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "webpage hostname resolved to no addresses",
                )
                .into());
            }
            if !allow_private_addresses
                && addresses.iter().any(|address| !is_public_ip(address.ip()))
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "webpage hostname resolves to a private or non-public address",
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(address) = address.to_ipv4_mapped() {
        return is_public_ipv4(address);
    }

    let segments = address.segments();
    // Current global unicast allocations are in 2000::/3. Also exclude protocol assignments,
    // documentation, and transition mechanisms that can conceal non-public destinations.
    (segments[0] & 0xe000) == 0x2000
        && !(segments[0] == 0x2001 && segments[1] <= 0x01ff)
        && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        && segments[0] != 0x2002
        && !(segments[0] == 0x3fff && segments[1] <= 0x0fff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn html_is_reduced_to_article_text_without_noise_or_urls() {
        let page = extract_html_page(
            r#"<html><head><title> Example   title </title></head><body>
                <nav>Navigation</nav><main><p>Related links</p><article>
                <h1>Heading</h1><p>Hello <strong>world</strong> &amp; welcome.</p>
                <a href="https://secret.invalid/long-url">Read more</a>
                <script>secretScript()</script><style>.hidden {}</style>
                <p hidden>Hidden attribute</p>
                <p style="display: none">Hidden style</p>
                <p aria-hidden="true">Screen-reader hidden</p>
                </article><footer>Footer</footer></main></body></html>"#,
        )
        .unwrap();

        assert_eq!(page.title.as_deref(), Some("Example title"));
        assert!(page.text.contains("Heading"));
        assert!(page.text.contains("Hello world & welcome."));
        assert!(page.text.contains("Read more"));
        for excluded in [
            "Navigation",
            "Related links",
            "Footer",
            "secretScript",
            "secret.invalid",
            "Hidden attribute",
            "Hidden style",
            "Screen-reader hidden",
        ] {
            assert!(!page.text.contains(excluded), "kept {excluded:?}");
        }
    }

    #[test]
    fn html_compacts_blank_lines_and_preserves_preformatted_indentation() {
        let page = extract_html_page(
            "<main><p>First</p>\n\n\n<p>Second</p><pre>fn main() {\n    work();\n}</pre></main>",
        )
        .unwrap();

        assert!(page.text.contains("First\n\nSecond"));
        assert!(page.text.contains("    work();"));
        assert!(!page.truncated);
    }

    #[test]
    fn truncation_is_utf8_safe_and_prefers_a_nearby_paragraph_boundary() {
        let first = "界".repeat(30);
        let text = format!("{first}\n\n{}", "字".repeat(100));
        let (truncated, changed) = truncate_text(&text, 40);
        assert!(changed);
        assert_eq!(truncated, first);

        let long_paragraph = "字".repeat(100);
        let (truncated, changed) = truncate_text(&long_paragraph, 40);
        assert!(changed);
        assert_eq!(truncated.chars().count(), 40);
        assert_eq!(truncated, "字".repeat(40));
    }

    #[test]
    fn plain_text_is_compacted_without_treating_it_as_html() {
        let page = extract_plain_text_page("  First <tag>  \r\n\r\n\r\nSecond  ").unwrap();
        assert_eq!(page.text, "  First <tag>\n\nSecond");
        assert!(page.title.is_none());
    }

    #[test]
    fn supported_content_types_are_explicit() {
        assert!(matches!(
            parse_content_kind("text/html; charset=utf-8"),
            Ok(ContentKind::Html)
        ));
        assert!(matches!(
            parse_content_kind("application/xhtml+xml"),
            Ok(ContentKind::Html)
        ));
        assert!(matches!(
            parse_content_kind("text/plain"),
            Ok(ContentKind::PlainText)
        ));
        assert!(parse_content_kind("application/pdf").is_err());
        assert!(parse_content_kind("image/png").is_err());
    }

    #[test]
    fn only_safe_absolute_web_urls_are_accepted() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/file",
            "https://user:password@example.com/",
            "http://",
            "http://127.0.0.1/",
            "http://10.0.0.1/",
            "http://100.64.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://198.18.0.1/",
            "http://224.0.0.1/",
            "http://[::1]/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://[2001:db8::1]/",
        ] {
            assert!(validate_webpage_url(url, false).is_err(), "accepted {url}");
        }

        for url in [
            "https://example.com/path#fragment",
            "http://8.8.8.8/",
            "https://[2606:4700:4700::1111]/",
        ] {
            assert!(validate_webpage_url(url, false).is_ok(), "rejected {url}");
        }
    }

    #[test]
    fn ip_filter_covers_special_use_networks_and_mapped_addresses() {
        for address in [
            "0.0.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2001::1",
            "2001:db8::1",
            "2002::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "3fff::1",
        ] {
            assert!(!is_public_ip(address.parse().unwrap()), "allowed {address}");
        }
        for address in ["1.1.1.1", "8.8.8.8", "2001:4860:4860::8888"] {
            assert!(is_public_ip(address.parse().unwrap()), "blocked {address}");
        }
    }

    #[tokio::test]
    async fn browser_fetches_redirects_and_returns_cleaned_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            let location = format!("http://{address}/final");
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(stream.read(&mut request).await.unwrap() > 0);
            let body = "<main><p>Final content</p><nav>Noise</nav></main>";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let page = WebBrowser::for_tests()
            .browse(&format!("http://{address}/start"))
            .await
            .unwrap();
        assert_eq!(page.text, "Final content");
        assert!(!page.truncated);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn browser_rejects_oversized_content_before_reading_the_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        MAX_DOWNLOAD_BYTES + 1
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let error = WebBrowser::for_tests()
            .browse(&format!("http://{address}/large"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("2 MiB"));
        server.await.unwrap();
    }
}
