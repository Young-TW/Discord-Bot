use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use poise::serenity_prelude::Attachment;
use reqwest::{redirect::Policy, Client, Url};

use crate::platform::IncomingImage;

const MAX_IMAGES_PER_MESSAGE: usize = 2;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_GIF_CANVAS_PIXELS: usize = 16 * 1024 * 1024;
const IMAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Downloads only image-like Discord attachments. The returned bytes have been checked against
/// the actual file signature rather than trusting attachment metadata. GIF input is reduced to
/// one PNG frame on its logical canvas so animation frames are never sent to the model.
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
