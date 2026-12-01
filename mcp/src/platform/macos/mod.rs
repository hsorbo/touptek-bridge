//! macOS backend: libusb for enumeration, direct and private controls (shared
//! with Apple's UVC driver, no detach), AVFoundation for capture.
mod avfoundation;
mod controls;
mod discovery;

use super::Platform;
use crate::{
    capture::{CaptureOptions, Frame},
    discovery::{self as identity, Microscope},
    protocol::{self, Access, PrivateChange, PrivateReport},
    usb::UvcDevice,
};
use anyhow::{Result, ensure};
use serde_json::Value;

pub struct MacOs;

/// The AVFoundation source for this camera, honoring an explicit selector.
fn source(camera: &Microscope, selector: Option<&str>) -> Result<String> {
    let unique_id = discovery::unique_id(camera)?;
    ensure!(
        selector.is_none_or(|s| s == camera.id || s == unique_id),
        "Selector does not name this microscope's capture device"
    );
    Ok(unique_id)
}

impl Platform for MacOs {
    const NAME: &'static str = "macos: AVFoundation + libusb";
    // Apple's UVC driver does not block class requests on the default pipe.
    const PRIVATE_ACCESS: Access = Access::SharedControlPipe;
    type Controls = controls::UvcControls;

    fn list() -> Result<Vec<Microscope>> {
        discovery::list()
    }
    fn open_controls(camera: &Microscope, _selector: Option<&str>) -> Result<Self::Controls> {
        identity::require_profile(camera)?;
        Ok(controls::UvcControls(UvcDevice::open(camera)?))
    }
    fn video_capabilities(camera: &Microscope, selector: Option<&str>) -> Result<Value> {
        avfoundation::video_capabilities(&source(camera, selector)?)
    }
    fn capture(
        camera: &Microscope,
        selector: Option<&str>,
        options: &CaptureOptions,
    ) -> Result<Frame> {
        avfoundation::capture(&source(camera, selector)?, options)
    }
    fn private(
        camera: &Microscope,
        changes: &[PrivateChange],
        _allow_interrupt_stream: bool,
    ) -> Result<PrivateReport> {
        protocol::execute_shared(&mut UvcDevice::open(camera)?, changes)
    }
    fn warnings() -> &'static [&'static str] {
        &[
            "Captured images are decoded by AVFoundation and re-encoded as JPEG; they are not the camera's original bytes.",
            "Camera permission belongs to the app that launched touptek-mcp (terminal or MCP client).",
            "Controls and private commands share the USB control pipe with Apple's UVC driver; video is not interrupted.",
            "Capture restores the previous AVFoundation format after stopping its own session.",
        ]
    }
}
