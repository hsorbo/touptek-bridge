//! libusb enumeration, associated with the AVFoundation capture device that
//! macOS's UVC driver publishes for the same USB location.
use super::avfoundation;
use crate::{
    discovery::{self, Microscope, PID, PROFILE_BCD, VID},
    usb,
};
use anyhow::Result;

/// IOKit `locationID`: bus in the top byte, then one nibble per hub port.
/// This is the inverse of how libusb derives bus/port numbers on Darwin.
pub fn location_id(bus: u8, ports: &[u8]) -> u32 {
    ports
        .iter()
        .take(6)
        .enumerate()
        .fold(u32::from(bus) << 24, |location, (depth, port)| {
            location | (u32::from(*port) & 0xf) << (20 - 4 * depth)
        })
}

/// AVFoundation unique ID of a UVC camera: `0x<locationID><VID><PID>`.
pub fn capture_unique_id(location: u32) -> String {
    format!("0x{location:x}{VID:04x}{PID:04x}")
}

pub fn unique_id(camera: &Microscope) -> Result<String> {
    let (bus, ports) = discovery::parse_port_id(&camera.id)?;
    Ok(capture_unique_id(location_id(bus, &ports)))
}

pub fn list() -> Result<Vec<Microscope>> {
    let mut cameras = Vec::new();
    for device in rusb::devices()?.iter() {
        let desc = device.device_descriptor()?;
        if desc.vendor_id() != VID || desc.product_id() != PID {
            continue;
        }
        let bus = device.bus_number();
        let ports = device.port_numbers()?;
        let firmware_bcd = discovery::bcd_string(usb::bcd_device(&desc));
        // Strings need a handle; failing to open must not hide the device.
        let (product, serial) = match device.open() {
            Ok(handle) => (
                handle.read_product_string_ascii(&desc).ok(),
                handle.read_serial_number_string_ascii(&desc).ok(),
            ),
            Err(_) => (None, None),
        };
        let id = discovery::port_id(bus, &ports);
        let source = capture_unique_id(location_id(bus, &ports));
        cameras.push(Microscope {
            id,
            vendor_id: format!("{VID:04x}"),
            product_id: format!("{PID:04x}"),
            known_control_profile: firmware_bcd == PROFILE_BCD,
            firmware_bcd,
            product,
            serial,
            bus,
            address: device.address(),
            video_nodes: avfoundation::video_node(&source).into_iter().collect(),
        });
    }
    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cameras)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn location_matches_observed_avfoundation_identity() {
        // Observed: USB bus 2 port 2 → "0x2200000a547000b".
        assert_eq!(location_id(2, &[2]), 0x0220_0000);
        assert_eq!(location_id(2, &[2, 3]), 0x0223_0000);
        assert_eq!(capture_unique_id(0x0220_0000), "0x2200000a547000b");
    }
}
