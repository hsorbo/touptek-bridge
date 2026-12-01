//! Operating-system backends.
//!
//! Everything outside this module is OS-independent: device identity and
//! selection (`discovery`), the corrected control profile (`controls`), the
//! private command protocol (`protocol`), capture metadata (`capture`), and
//! the MCP/HTTP layers. Each backend implements [`Platform`] using only native
//! APIs; none launches external programs.
//!
//! | Concern          | Linux                            | macOS                                   |
//! |------------------|----------------------------------|-----------------------------------------|
//! | Enumeration      | sysfs                            | libusb + AVFoundation unique ID         |
//! | Direct controls  | V4L2 ioctls (uvcvideo)           | UVC class requests over libusb          |
//! | Private commands | libusb, uvcvideo detached        | libusb, shared with the UVC driver      |
//! | Capture          | V4L2 mmap, original MJPEG bytes  | AVFoundation, decoded then re-encoded   |
use crate::{
    capture::{CaptureOptions, Frame},
    controls::ControlIo,
    discovery::Microscope,
    protocol::{Access, PrivateChange, PrivateReport},
};
use anyhow::Result;
use serde_json::Value;

pub trait Platform {
    /// Backend description for logs and capability reports.
    const NAME: &'static str;
    /// How private commands reach the camera, and so whether they interrupt video.
    const PRIVATE_ACCESS: Access;
    type Controls: ControlIo;

    /// All attached a547:000b devices, including ones without usable video.
    fn list() -> Result<Vec<Microscope>>;
    /// Direct-control access for a camera with a verified control profile.
    fn open_controls(camera: &Microscope, selector: Option<&str>) -> Result<Self::Controls>;
    /// Advertised video formats, as reported by the platform's capture API.
    fn video_capabilities(camera: &Microscope, selector: Option<&str>) -> Result<Value>;
    /// One still frame as JPEG; options are already validated.
    fn capture(
        camera: &Microscope,
        selector: Option<&str>,
        options: &CaptureOptions,
    ) -> Result<Frame>;
    /// Private command writes; changes are validated by `protocol`.
    fn private(
        camera: &Microscope,
        changes: &[PrivateChange],
        allow_interrupt_stream: bool,
    ) -> Result<PrivateReport>;
    /// Platform-specific caveats appended to capability reports.
    fn warnings() -> &'static [&'static str];
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub type Native = linux::Linux;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub type Native = macos::MacOs;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("touptek-mcp supports Linux (V4L2) and macOS (AVFoundation)");
