//! Identity-verified native libusb handle for the microscope's UVC
//! video-control interface. Whether it can be used beside the OS video driver
//! is platform policy, decided in `crate::platform`.
use crate::{
    discovery::{self, Microscope},
    protocol::{ControlPipe, WireWrite},
};
use anyhow::{Context, Result, ensure};
use rusb::{DeviceDescriptor, DeviceHandle, GlobalContext, Version};
use std::time::Duration;

/// UVC video-control interface number on this device.
pub const CONTROL_INTERFACE: u8 = 0;
pub const TIMEOUT: Duration = Duration::from_millis(1500);

/// Raw `bcdDevice`; rusb only exposes it as a decoded version triple.
pub fn bcd_device(desc: &DeviceDescriptor) -> u16 {
    bcd(desc.device_version())
}

fn bcd(version: Version) -> u16 {
    let major = u16::from(version.major());
    (major / 10) << 12
        | (major % 10) << 8
        | u16::from(version.minor()) << 4
        | u16::from(version.sub_minor())
}

pub struct UvcDevice {
    handle: DeviceHandle<GlobalContext>,
}

impl UvcDevice {
    /// Open the device at the camera's USB port, refusing if its identity,
    /// firmware revision or serial no longer match discovery.
    pub fn open(camera: &Microscope) -> Result<Self> {
        discovery::require_profile(camera)?;
        let (bus, ports) = discovery::parse_port_id(&camera.id)?;
        let device = rusb::devices()?
            .iter()
            .find(|d| d.bus_number() == bus && d.port_numbers().is_ok_and(|p| p == ports))
            .context("USB device disappeared")?;
        ensure!(
            device.address() == camera.address,
            "USB address changed (re-enumerated); refusing writes"
        );
        let desc = device.device_descriptor()?;
        ensure!(
            desc.vendor_id() == discovery::VID
                && desc.product_id() == discovery::PID
                && discovery::bcd_string(bcd_device(&desc)) == discovery::PROFILE_BCD,
            "USB identity/firmware changed; refusing writes"
        );
        let handle = device
            .open()
            .context("Open USB device; check user USB permissions")?;
        if let Some(expected) = &camera.serial {
            let actual = handle
                .read_serial_number_string_ascii(&desc)
                .context("Verify USB serial")?;
            ensure!(&actual == expected, "USB serial changed; refusing writes");
        }
        Ok(Self { handle })
    }

    pub fn handle(&self) -> &DeviceHandle<GlobalContext> {
        &self.handle
    }

    pub fn handle_mut(&mut self) -> &mut DeviceHandle<GlobalContext> {
        &mut self.handle
    }
}

impl ControlPipe for UvcDevice {
    fn write(&mut self, write: &WireWrite) -> Result<usize> {
        Ok(self.handle.write_control(
            write.request_type,
            write.request,
            write.value,
            write.index,
            &write.data,
            TIMEOUT,
        )?)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bcd_device_round_trips_rusb_version() {
        assert_eq!(super::bcd(rusb::Version::from_bcd(0x0419)), 0x0419);
        assert_eq!(super::bcd(rusb::Version::from_bcd(0x1234)), 0x1234);
    }
}
