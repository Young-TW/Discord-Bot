use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use poise::serenity_prelude::Attachment;
use reqwest::{
    header::{ACCEPT, CONTENT_TYPE},
    redirect::Policy,
    Client, Response, Url,
};
use scraper::{Html, Selector};

use crate::{platform::IncomingImage, web::DISCORD_USER_AGENT};

const MAX_IMAGES_PER_MESSAGE: usize = 2;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_GIF_CANVAS_PIXELS: usize = 16 * 1024 * 1024;
const MAX_PREVIEW_PAGE_BYTES: usize = 1024 * 1024;
const IMAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Downloads image-like Discord attachments and supported KLIPY share links. Returned bytes are
/// checked against their actual file signatures. GIF input is reduced to one PNG frame on its
/// logical canvas so animation frames are never sent to the model.
pub async fn download_message_images(
    attachments: &[Attachment],
    content: &str,
) -> Result<Vec<IncomingImage>> {
    let attachments = attachments
        .iter()
        .filter(|attachment| is_image_candidate(attachment))
        .collect::<Vec<_>>();
    let klipy_pages = extract_klipy_page_urls(content);
    let source_count = attachments.len() + klipy_pages.len();
    if source_count == 0 {
        return Ok(Vec::new());
    }
    if source_count > MAX_IMAGES_PER_MESSAGE {
        bail!("too many image sources");
    }

    let client = Client::builder()
        .user_agent(DISCORD_USER_AGENT)
        .connect_timeout(IMAGE_CONNECT_TIMEOUT)
        .timeout(IMAGE_DOWNLOAD_TIMEOUT)
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .context("failed to build image HTTP client")?;

    let mut images = Vec::with_capacity(source_count);
    for attachment in attachments {
        images.push(download_attachment(&client, attachment).await?);
    }
    for page_url in klipy_pages {
        let media_url = resolve_klipy_preview(&client, page_url).await?;
        images.push(download_image_url(&client, media_url).await?);
    }
    Ok(images)
}

async fn download_attachment(client: &Client, attachment: &Attachment) -> Result<IncomingImage> {
    let url = Url::parse(&attachment.url).context("invalid image attachment URL")?;
    download_image_url(client, url).await
}

async fn download_image_url(client: &Client, url: Url) -> Result<IncomingImage> {
    validate_image_url(&url)?;

    // Discard reqwest's error details here: they may contain a signed attachment URL.
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("image download request failed"))?;
    let bytes = read_bounded_body(response, MAX_IMAGE_BYTES, "image").await?;
    let media_type = detect_image_media_type(&bytes)
        .ok_or_else(|| anyhow!("unsupported or invalid image attachment"))?;
    if media_type == "image/gif" {
        let bytes = first_gif_frame_as_png(&bytes).context("failed to extract first GIF frame")?;
        return Ok(IncomingImage {
            media_type: "image/png".to_owned(),
            bytes,
        });
    }

    Ok(IncomingImage {
        media_type: media_type.to_owned(),
        bytes,
    })
}

async fn resolve_klipy_preview(client: &Client, page_url: Url) -> Result<Url> {
    let response = client
        .get(page_url)
        .header(ACCEPT, "text/html, application/xhtml+xml")
        .send()
        .await
        .map_err(|_| anyhow!("KLIPY preview request failed"))?;
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .ok_or_else(|| anyhow!("KLIPY preview had no Content-Type header"))?
        .to_str()
        .context("KLIPY preview Content-Type was not valid text")?;
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/html"))
    {
        bail!("KLIPY preview was not HTML");
    }
    let body = read_bounded_body(response, MAX_PREVIEW_PAGE_BYTES, "KLIPY preview").await?;
    let body = String::from_utf8_lossy(&body);
    extract_klipy_preview_url(&body)
}

fn extract_klipy_preview_url(html: &str) -> Result<Url> {
    #[derive(Debug)]
    struct PreviewImage {
        url: String,
        media_type: Option<String>,
    }

    let document = Html::parse_document(html);
    let selector = Selector::parse("meta[property], meta[name]").expect("meta selector is valid");
    let mut previews = Vec::new();
    for element in document.select(&selector) {
        let attributes = element.value();
        let Some(key) = attributes
            .attr("property")
            .or_else(|| attributes.attr("name"))
        else {
            continue;
        };
        let Some(content) = attributes.attr("content").map(str::trim) else {
            continue;
        };
        match key {
            "og:image" | "twitter:image" => previews.push(PreviewImage {
                url: content.to_owned(),
                media_type: None,
            }),
            "og:image:secure_url" => {
                if let Some(preview) = previews.last_mut() {
                    preview.url = content.to_owned();
                }
            }
            "og:image:type" | "twitter:image:type" => {
                if let Some(preview) = previews.last_mut() {
                    preview.media_type = Some(content.to_owned());
                }
            }
            _ => {}
        }
    }

    let preview = previews
        .iter()
        .find(|preview| {
            preview
                .media_type
                .as_deref()
                .is_some_and(|media_type| media_type.eq_ignore_ascii_case("image/gif"))
        })
        .or_else(|| previews.first())
        .ok_or_else(|| anyhow!("KLIPY page had no preview image"))?;
    let url = Url::parse(&preview.url).context("KLIPY preview image URL was invalid")?;
    validate_image_url(&url)?;
    Ok(url)
}

async fn read_bounded_body(mut response: Response, limit: usize, kind: &str) -> Result<Vec<u8>> {
    if !response.status().is_success() {
        bail!("{kind} download returned HTTP {}", response.status());
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("{kind} exceeds the download limit");
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("{kind} download failed while reading the response"))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            bail!("{kind} exceeds the download limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn first_gif_frame_as_png(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        std::num::NonZeroU64::new((MAX_GIF_CANVAS_PIXELS * 4) as u64)
            .expect("the GIF memory limit is nonzero"),
    ));
    let mut decoder = options.read_info(bytes).context("invalid GIF image")?;
    let canvas_width = usize::from(decoder.width());
    let canvas_height = usize::from(decoder.height());
    let canvas_len = rgba_buffer_len(canvas_width, canvas_height)?;

    let (left, top, frame_width, frame_height) = {
        let frame = decoder
            .next_frame_info()
            .context("failed to read GIF frame metadata")?
            .ok_or_else(|| anyhow!("GIF contains no frame"))?;
        (
            usize::from(frame.left),
            usize::from(frame.top),
            usize::from(frame.width),
            usize::from(frame.height),
        )
    };
    let frame_len = rgba_buffer_len(frame_width, frame_height)?;
    if left
        .checked_add(frame_width)
        .is_none_or(|right| right > canvas_width)
        || top
            .checked_add(frame_height)
            .is_none_or(|bottom| bottom > canvas_height)
    {
        bail!("GIF first frame exceeds the logical canvas");
    }

    let mut frame_rgba = vec![0; frame_len];
    decoder
        .read_into_buffer(&mut frame_rgba)
        .context("failed to decode first GIF frame")?;

    let mut canvas = vec![0; canvas_len];
    let row_bytes = frame_width * 4;
    for row in 0..frame_height {
        let source_start = row * row_bytes;
        let destination_start = ((top + row) * canvas_width + left) * 4;
        canvas[destination_start..destination_start + row_bytes]
            .copy_from_slice(&frame_rgba[source_start..source_start + row_bytes]);
    }

    let mut png = Vec::new();
    {
        let mut encoder =
            png::Encoder::new(&mut png, decoder.width().into(), decoder.height().into());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("failed to initialize PNG output")?;
        writer
            .write_image_data(&canvas)
            .context("failed to encode first GIF frame as PNG")?;
        writer.finish().context("failed to finish PNG output")?;
    }
    if png.len() > MAX_IMAGE_BYTES {
        bail!("converted GIF frame exceeds the image size limit");
    }
    Ok(png)
}

fn rgba_buffer_len(width: usize, height: usize) -> Result<usize> {
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| anyhow!("image dimensions overflow"))?;
    if pixels == 0 || pixels > MAX_GIF_CANVAS_PIXELS {
        bail!("GIF canvas exceeds the pixel limit");
    }
    pixels
        .checked_mul(4)
        .ok_or_else(|| anyhow!("image buffer size overflow"))
}

fn extract_klipy_page_urls(content: &str) -> Vec<Url> {
    let mut urls = Vec::new();
    for token in content.split_whitespace().filter_map(|token| {
        let token = token.trim_matches(|character| {
            matches!(
                character,
                '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\'' | ','
            )
        });
        let url = Url::parse(token).ok()?;
        if url.scheme() != "https"
            || url.port_or_known_default() != Some(443)
            || !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.host_str(), Some("klipy.com" | "www.klipy.com"))
            || url
                .path()
                .strip_prefix("/gifs/")
                .is_none_or(|slug| slug.is_empty())
        {
            return None;
        }
        Some(url)
    }) {
        if !urls.contains(&token) {
            urls.push(token);
        }
    }
    urls
}

fn validate_image_url(url: &Url) -> Result<()> {
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        bail!("image URL must use HTTPS on port 443");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("image URL must not contain credentials");
    }
    let valid_host = matches!(
        url.host_str(),
        Some("cdn.discordapp.com" | "media.discordapp.net")
    ) || url.host_str().is_some_and(is_klipy_media_host);
    if !valid_host {
        bail!("image URL has an unexpected host");
    }
    Ok(())
}

fn is_klipy_media_host(host: &str) -> bool {
    host.strip_suffix(".klipy.com")
        .and_then(|prefix| prefix.strip_prefix("static"))
        .is_some_and(|suffix| {
            suffix.is_empty() || suffix.chars().all(|character| character.is_ascii_digit())
        })
}

fn is_image_candidate(attachment: &Attachment) -> bool {
    if attachment
        .content_type
        .as_deref()
        .is_some_and(|content_type| {
            content_type
                .split(';')
                .next()
                .is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("image/"))
        })
    {
        return true;
    }

    std::path::Path::new(&attachment.filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "avif" | "bmp" | "gif" | "jpeg" | "jpg" | "png" | "svg" | "tif" | "tiff" | "webp"
            )
        })
}

fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_formats_from_file_signatures() {
        assert_eq!(
            detect_image_media_type(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            detect_image_media_type(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(detect_image_media_type(b"GIF89a..."), Some("image/gif"));
        assert_eq!(
            detect_image_media_type(b"RIFF\x04\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(detect_image_media_type(b"%PDF-1.7"), None);
        assert_eq!(detect_image_media_type(b"<svg></svg>"), None);
        assert_eq!(detect_image_media_type(b"RIFF\x04\x00\x00\x00WAVE"), None);
    }

    #[test]
    fn gif_conversion_uses_only_the_first_frame_on_the_logical_canvas() {
        let mut gif_bytes = Vec::new();
        {
            let mut encoder = gif::Encoder::new(&mut gif_bytes, 2, 1, &[]).unwrap();

            let mut first_pixels = [255, 0, 0, 255];
            let mut first = gif::Frame::from_rgba_speed(1, 1, &mut first_pixels, 1);
            first.left = 1;
            encoder.write_frame(&first).unwrap();

            let mut second_pixels = [0, 0, 255, 255, 0, 0, 255, 255];
            let second = gif::Frame::from_rgba_speed(2, 1, &mut second_pixels, 1);
            encoder.write_frame(&second).unwrap();
        }

        let png = first_gif_frame_as_png(&gif_bytes).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().unwrap();
        let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 1);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        assert_eq!(
            &decoded[..info.buffer_size()],
            &[0, 0, 0, 0, 255, 0, 0, 255],
            "the first partial red frame should be retained; the second blue frame must be ignored"
        );
    }

    #[test]
    fn gif_pixel_limit_is_checked_before_allocating_a_canvas() {
        assert_eq!(rgba_buffer_len(4096, 4096).unwrap(), 64 * 1024 * 1024);
        assert!(rgba_buffer_len(4097, 4096).is_err());
        assert!(rgba_buffer_len(0, 1).is_err());
        assert!(rgba_buffer_len(usize::MAX, 2).is_err());
    }

    #[test]
    fn klipy_share_links_are_extracted_and_deduplicated() {
        let urls = extract_klipy_page_urls(
            "<@42> <https://klipy.com/gifs/toast-57> https://klipy.com/gifs/toast-57 \
             https://www.klipy.com/gifs/another-1?utm=discord \
             https://klipy.com.evil.example/gifs/not-ours \
             http://klipy.com/gifs/insecure https://klipy.com/view/not-a-gif",
        );
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://klipy.com/gifs/toast-57",
                "https://www.klipy.com/gifs/another-1?utm=discord"
            ]
        );
    }

    #[test]
    fn klipy_metadata_prefers_the_gif_preview_over_webp() {
        let html = r#"
            <meta property="og:image" content="https://static2.klipy.com/ii/hash/preview.webp">
            <meta property="og:image:type" content="image/webp">
            <meta content="https://static2.klipy.com/ii/hash/animation.gif" property="og:image">
            <meta content="image/gif" property="og:image:type">
        "#;
        let url = extract_klipy_preview_url(html).unwrap();
        assert_eq!(
            url.as_str(),
            "https://static2.klipy.com/ii/hash/animation.gif"
        );
    }

    #[test]
    fn klipy_metadata_cannot_redirect_downloads_to_an_arbitrary_host() {
        let html = r#"<meta property="og:image" content="https://evil.example/tracker.gif">"#;
        assert!(extract_klipy_preview_url(html).is_err());
    }

    #[test]
    fn accepts_only_https_trusted_image_hosts() {
        for url in [
            "https://cdn.discordapp.com/attachments/1/2/image.png?ex=abc",
            "https://media.discordapp.net/attachments/1/2/image.png",
            "https://cdn.discordapp.com:443/attachments/1/2/image.png",
            "https://static.klipy.com/ii/hash/image.gif",
            "https://static2.klipy.com/ii/hash/image.gif",
        ] {
            validate_image_url(&Url::parse(url).unwrap()).unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires access to the live KLIPY website"]
    async fn live_klipy_share_link_becomes_one_png_frame() {
        let images = download_message_images(&[], "https://klipy.com/gifs/toast-57")
            .await
            .unwrap();

        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(detect_image_media_type(&images[0].bytes), Some("image/png"));
        assert!(images[0].bytes.len() <= MAX_IMAGE_BYTES);
    }

    #[test]
    fn rejects_untrusted_or_non_https_image_urls() {
        for url in [
            "http://cdn.discordapp.com/attachments/1/2/image.png",
            "https://cdn.discordapp.com.evil.example/image.png",
            "https://static2.klipy.com.evil.example/image.gif",
            "https://evil.example/image.png",
            "https://user:password@cdn.discordapp.com/image.png",
            "https://cdn.discordapp.com:444/image.png",
            "https://127.0.0.1/image.png",
        ] {
            assert!(validate_image_url(&Url::parse(url).unwrap()).is_err());
        }
    }
}
