use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use poise::serenity_prelude::Attachment;
use reqwest::{redirect::Policy, Client, Url};

use crate::platform::IncomingImage;

const MAX_IMAGES_PER_MESSAGE: usize = 2;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const IMAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Downloads only image-like Discord attachments. The returned bytes have been checked against
/// the actual file signature rather than trusting attachment metadata.
pub async fn download_attachments(attachments: &[Attachment]) -> Result<Vec<IncomingImage>> {
    let attachments = attachments
        .iter()
        .filter(|attachment| is_image_candidate(attachment))
        .collect::<Vec<_>>();
    if attachments.is_empty() {
        return Ok(Vec::new());
    }
    if attachments.len() > MAX_IMAGES_PER_MESSAGE {
        bail!("too many image attachments");
    }

    let client = Client::builder()
        .connect_timeout(IMAGE_CONNECT_TIMEOUT)
        .timeout(IMAGE_DOWNLOAD_TIMEOUT)
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .context("failed to build Discord image HTTP client")?;

    let mut images = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        images.push(download_attachment(&client, attachment).await?);
    }
    Ok(images)
}

async fn download_attachment(client: &Client, attachment: &Attachment) -> Result<IncomingImage> {
    let url = Url::parse(&attachment.url).context("invalid Discord attachment URL")?;
    validate_discord_url(&url)?;

    // Discard reqwest's error details here: they may contain the signed attachment URL.
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("Discord image download request failed"))?;
    if !response.status().is_success() {
        bail!("Discord image download returned HTTP {}", response.status());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_IMAGE_BYTES as u64)
    {
        bail!("Discord image exceeds the download limit");
    }

    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Discord image download failed while reading the response"))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
            bail!("Discord image exceeds the download limit");
        }
        bytes.extend_from_slice(&chunk);
    }

    let media_type = detect_image_media_type(&bytes)
        .ok_or_else(|| anyhow!("unsupported or invalid image attachment"))?;
    Ok(IncomingImage {
        media_type: media_type.to_owned(),
        bytes,
    })
}

fn validate_discord_url(url: &Url) -> Result<()> {
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        bail!("Discord image URL must use HTTPS on port 443");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Discord image URL must not contain credentials");
    }
    if !matches!(
        url.host_str(),
        Some("cdn.discordapp.com" | "media.discordapp.net")
    ) {
        bail!("Discord image URL has an unexpected host");
    }
    Ok(())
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
    fn accepts_only_https_discord_image_hosts() {
        for url in [
            "https://cdn.discordapp.com/attachments/1/2/image.png?ex=abc",
            "https://media.discordapp.net/attachments/1/2/image.png",
            "https://cdn.discordapp.com:443/attachments/1/2/image.png",
        ] {
            validate_discord_url(&Url::parse(url).unwrap()).unwrap();
        }
    }

    #[test]
    fn rejects_untrusted_or_non_https_image_urls() {
        for url in [
            "http://cdn.discordapp.com/attachments/1/2/image.png",
            "https://cdn.discordapp.com.evil.example/image.png",
            "https://evil.example/image.png",
            "https://user:password@cdn.discordapp.com/image.png",
            "https://cdn.discordapp.com:444/image.png",
            "https://127.0.0.1/image.png",
        ] {
            assert!(validate_discord_url(&Url::parse(url).unwrap()).is_err());
        }
    }
}
