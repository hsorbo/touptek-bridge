//! Linux backend: sysfs, V4L2 and libusb with uvcvideo detach for private commands.
mod capture;
mod controls;
mod discovery;
mod v4l2;

use super::Platform;
use crate::{
    capture::{CaptureOptions, Frame},
    discovery::{self as identity, Microscope},
    protocol::{self, Access, InterfaceOwnership, PrivateChange, PrivateReport},
    usb::{CONTROL_INTERFACE, UvcDevice},
};
use anyhow::Result;
use serde_json::Value;

pub struct Linux;

impl Platform for Linux {
    const NAME: &'static str = "linux: native V4L2 + libusb";
    // uvcvideo owns interface 0; shared class requests fail with EBUSY.
    const PRIVATE_ACCESS: Access = Access::ExclusiveInterface;
    type Controls = controls::V4lControls;

    fn list() -> Result<Vec<Microscope>> {
        discovery::list()
    }
    fn open_controls(camera: &Microscope, selector: Option<&str>) -> Result<Self::Controls> {
        identity::require_profile(camera)?;
        Ok(controls::V4lControls(discovery::open_capture(
            camera, selector,
        )?))
    }
    fn video_capabilities(camera: &Microscope, selector: Option<&str>) -> Result<Value> {
        capture::video_capabilities(&discovery::open_capture(camera, selector)?)
    }
    fn capture(
        camera: &Microscope,
        selector: Option<&str>,
        options: &CaptureOptions,
    ) -> Result<Frame> {
        capture::capture(&discovery::open_capture(camera, selector)?, options)
    }
    fn private(
        camera: &Microscope,
        changes: &[PrivateChange],
        allow_interrupt_stream: bool,
    ) -> Result<PrivateReport> {
        // No V4L2 handle is retained by the backend; discovery handles have
        // closed before libusb detaches the control interface.
        protocol::execute_exclusive(
            &mut UvcDevice::open(camera)?,
            changes,
            allow_interrupt_stream,
        )
    }
    fn warnings() -> &'static [&'static str] {
        &[
            "Capture requires exclusive V4L2 buffer ownership; busy cameras cause errors, not forced detach.",
            "Capture restores the previous format/frame interval after releasing its own buffers.",
            "Private USB writes detach uvcvideo and interrupt video; explicit permission is required.",
        ]
    }
}

impl InterfaceOwnership for UvcDevice {
    fn driver_active(&mut self) -> Result<bool> {
        Ok(self.handle().kernel_driver_active(CONTROL_INTERFACE)?)
    }
    fn detach(&mut self) -> Result<()> {
        Ok(self.handle_mut().detach_kernel_driver(CONTROL_INTERFACE)?)
    }
    fn claim(&mut self) -> Result<()> {
        Ok(self.handle_mut().claim_interface(CONTROL_INTERFACE)?)
    }
    fn release(&mut self) -> Result<()> {
        Ok(self.handle_mut().release_interface(CONTROL_INTERFACE)?)
    }
    fn attach(&mut self) -> Result<()> {
        Ok(self.handle_mut().attach_kernel_driver(CONTROL_INTERFACE)?)
    }
}
