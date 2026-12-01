//! OS-independent capture options, frame metadata and JPEG structure checks.
//! Platform backends perform the actual capture.
use anyhow::{Context, Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Upper bound for one returned image, on every platform.
pub const MAX_FRAME: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureOptions {
    /// Exact advertised MJPEG source resolution. No scaling. Default 1920.
    pub width: u32,
    /// Default 1080.
    pub height: u32,
    /// Discard 0..10 startup frames. Default 4.
    pub warmup_frames: u32,
    /// Overall frame deadline, 100..30000ms. Default 10000.
    pub timeout_ms: u64,
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            warmup_frames: 4,
            timeout_ms: 10000,
        }
    }
}

/// Source timestamp in the clock domain of the platform's capture API; not
/// claimed to be wall-clock time.
#[derive(Debug, Serialize)]
pub struct SourceTimestamp {
    /// `v4l2` (driver buffer timestamp) or `cmtime_host` (CoreMedia host clock).
    pub clock: &'static str,
    pub seconds: i64,
    pub microseconds: i64,
    /// V4L2 timestamp flags; absent on other platforms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Frame {
    #[serde(skip)]
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Camera stream format the image was taken from.
    pub pixel_format: &'static str,
    pub bytes: usize,
    /// Driver frame sequence number, where the platform provides one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u32>,
    pub timestamp: SourceTimestamp,
    pub previous_format_restored: bool,
    /// What happened to the camera's image between the USB stream and `jpeg`.
    #[serde(skip)]
    pub processing: &'static str,
}

pub fn validate_options(options: &CaptureOptions) -> Result<()> {
    ensure!(
        options.width > 0 && options.height > 0 && options.width <= 7680 && options.height <= 4320,
        "Specify an advertised source resolution"
    );
    ensure!(options.warmup_frames <= 10, "warmup_frames must be 0..10");
    ensure!(
        (100..=30000).contains(&options.timeout_ms),
        "timeout_ms must be 100..30000"
    );
    Ok(())
}

/// Structural validation only, not a decoder. Does not alter the JPEG bytes.
pub fn jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    ensure!(
        bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]),
        "Incomplete JPEG (SOI/EOI missing)"
    );
    let mut pos = 2usize;
    while pos < bytes.len() - 2 {
        ensure!(bytes[pos] == 0xff, "Invalid JPEG marker");
        while pos < bytes.len() && bytes[pos] == 0xff {
            pos += 1;
        }
        let marker = *bytes.get(pos).context("Truncated JPEG marker")?;
        pos += 1;
        ensure!(
            marker != 0xda && marker != 0xd9,
            "JPEG has no frame header before scan/end"
        );
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let length_bytes = bytes.get(pos..pos + 2).context("Truncated JPEG segment")?;
        let length = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        ensure!(
            length >= 2 && pos + length <= bytes.len(),
            "Invalid JPEG segment length"
        );
        if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
            ensure!(length >= 8, "Truncated JPEG frame header");
            let height = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
            ensure!(width > 0 && height > 0, "Invalid JPEG dimensions");
            return Ok((width, height));
        }
        pos += length;
    }
    bail!("JPEG frame header missing")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_options_before_io() {
        assert!(validate_options(&CaptureOptions::default()).is_ok());
        assert!(
            validate_options(&CaptureOptions {
                warmup_frames: 11,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_options(&CaptureOptions {
                timeout_ms: 0,
                ..Default::default()
            })
            .is_err()
        );
    }
    #[test]
    fn validates_jpeg_headers_without_image_processing() {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 4, 56, 7, 128, 1, 1, 0x11, 0, 0xff, 0xd9,
        ];
        assert_eq!(jpeg_dimensions(&jpeg).unwrap(), (1920, 1080));
        assert!(jpeg_dimensions(&jpeg[..jpeg.len() - 1]).is_err());
        assert!(jpeg_dimensions(&[0xff, 0xd8, 0xff, 0xe0, 0xff, 0xff, 0xff, 0xd9]).is_err());
        assert!(jpeg_dimensions(&[]).is_err());
    }
}
