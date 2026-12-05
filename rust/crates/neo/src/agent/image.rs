//! Image attachments. Port of `internal/agent/image.go`.

use std::path::Path;

use neo_base::atomicfile::GoIoError;
use neo_llm::{ContentBlock, ImageSource};

/// Providers reject images larger than a few MB; fail early with a clear
/// message rather than sending a doomed request.
const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// The media types vision models accept.
const SUPPORTED_IMAGE_MEDIA: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Debug, thiserror::Error)]
pub(crate) enum ImageError {
    #[error("{0}")]
    Io(#[from] GoIoError),
    #[error("is a directory")]
    IsDirectory,
    #[error("larger than {}MB", MAX_IMAGE_BYTES / (1024 * 1024))]
    TooLarge,
    #[error("unsupported type \"{0}\"")]
    UnsupportedType(&'static str),
}

/// Read an image file into a base64 image block. The media type is sniffed
/// from the contents, not the extension, so a mislabeled file still gets the
/// right type or is rejected.
pub(crate) fn image_block(path: &Path) -> Result<ContentBlock, ImageError> {
    let info = std::fs::metadata(path).map_err(|err| GoIoError::new("stat", path, err))?;
    if info.is_dir() {
        return Err(ImageError::IsDirectory);
    }
    if info.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    let data = std::fs::read(path).map_err(|err| GoIoError::new("open", path, err))?;
    let media = detect_content_type(&data);
    if !SUPPORTED_IMAGE_MEDIA.contains(&media) {
        return Err(ImageError::UnsupportedType(media));
    }
    Ok(ContentBlock {
        kind: "image".to_string(),
        source: Some(ImageSource {
            kind: "base64".to_string(),
            media_type: media.to_string(),
            data: base64_encode(&data),
        }),
        ..Default::default()
    })
}

/// The subset of Go's `http.DetectContentType` that matters here: the four
/// accepted image types exactly, and a best-effort name for what is rejected.
fn detect_content_type(data: &[u8]) -> &'static str {
    let head = &data[..data.len().min(512)];
    if head.starts_with(b"\x89PNG\x0D\x0A\x1A\x0A") {
        return "image/png";
    }
    if head.starts_with(b"\xFF\xD8\xFF") {
        return "image/jpeg";
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if head.len() >= 14 && head.starts_with(b"RIFF") && &head[8..14] == b"WEBPVP" {
        return "image/webp";
    }
    if head.starts_with(b"BM") {
        return "image/bmp";
    }
    if head.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    // Go calls data text when its first 512 bytes hold no binary data bytes.
    let binary = |b: &u8| matches!(*b, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F);
    if !head.is_empty() && !head.iter().any(binary) {
        return "text/plain; charset=utf-8";
    }
    "application/octet-stream"
}

/// Standard base64 with padding (Go's `base64.StdEncoding`).
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let symbol = |index: u32| char::from(ALPHABET[(index & 0x3F) as usize]);
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from);
        let b2 = chunk.get(2).copied().map(u32::from);
        let n = (b0 << 16) | (b1.unwrap_or(0) << 8) | b2.unwrap_or(0);
        out.push(symbol(n >> 18));
        out.push(symbol(n >> 12));
        out.push(if b1.is_some() { symbol(n >> 6) } else { '=' });
        out.push(if b2.is_some() { symbol(n) } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG signature, enough for the sniffer.
    const PNG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    // Go: TestImageBlock
    #[test]
    fn reads_a_png() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        std::fs::write(&path, PNG).unwrap();
        let block = image_block(&path).unwrap();
        assert_eq!(block.kind, "image");
        let source = block.source.unwrap();
        assert_eq!(source.kind, "base64");
        assert_eq!(source.media_type, "image/png");
        assert_eq!(source.data, "iVBORw0KGgo=");
    }

    // Go: TestImageBlockRejectsNonImage
    #[test]
    fn rejects_non_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "hello world").unwrap();
        let err = image_block(&path).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unsupported type \"text/plain; charset=utf-8\""
        );
    }

    // Go: TestImageBlockMissingFile
    #[test]
    fn missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.png");
        let err = image_block(&path).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("stat {}: no such file or directory", path.display())
        );
    }

    #[test]
    fn directories_and_other_types() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            image_block(dir.path()).unwrap_err().to_string(),
            "is a directory"
        );
        assert_eq!(detect_content_type(b"\xFF\xD8\xFF\xE0"), "image/jpeg");
        assert_eq!(detect_content_type(b"GIF89a..."), "image/gif");
        assert_eq!(detect_content_type(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(
            detect_content_type(b"\x00\x01\x02"),
            "application/octet-stream"
        );
    }

    #[test]
    fn base64_padding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
