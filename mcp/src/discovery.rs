//! OS-independent microscope identity and selection. Enumeration itself is
//! provided by the platform backend (`crate::platform`).
use anyhow::{Result, bail, ensure};
use serde::Serialize;

pub const VID: u16 = 0xa547;
pub const PID: u16 = 0x000b;
pub const PROFILE_BCD: &str = "0419";

/// A native video source belonging to a microscope: a V4L2 node path on
/// Linux, an AVFoundation capture-device unique ID on macOS.
#[derive(Debug, Clone, Serialize)]
pub struct VideoNode {
    pub path: String,
    pub capture: bool,
    pub metadata: bool,
    pub accessible: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Microscope {
    /// USB port identity (`bus-port.port…`), stable across driver detach/reattach.
    pub id: String,
    pub vendor_id: String,
    pub product_id: String,
    pub firmware_bcd: String,
    pub known_control_profile: bool,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub bus: u8,
    pub address: u8,
    pub video_nodes: Vec<VideoNode>,
}

/// USB port identity in the Linux sysfs naming scheme, used on every platform.
pub fn port_id(bus: u8, ports: &[u8]) -> String {
    let ports = ports.iter().map(u8::to_string).collect::<Vec<_>>();
    format!("{bus}-{}", ports.join("."))
}

/// Inverse of [`port_id`].
pub fn parse_port_id(id: &str) -> Result<(u8, Vec<u8>)> {
    let Some((bus, ports)) = id.split_once('-') else {
        bail!("Invalid USB port identity {id}");
    };
    let ports = ports
        .split('.')
        .map(str::parse::<u8>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((bus.parse()?, ports))
}

/// Firmware revision string from a USB `bcdDevice` value (`0x0419` → `"0419"`).
pub fn bcd_string(bcd: u16) -> String {
    format!("{bcd:04x}")
}

pub fn select(cameras: Vec<Microscope>, selector: Option<&str>) -> Result<Microscope> {
    let mut matched = cameras
        .into_iter()
        .filter(|camera| {
            selector.is_none_or(|name| {
                camera.id == name || camera.video_nodes.iter().any(|node| node.path == name)
            })
        })
        .collect::<Vec<_>>();
    match matched.len() {
        0 => bail!(
            "No matching a547:000b microscope. Use list_microscopes; device may be unplugged or driver unbound."
        ),
        1 => Ok(matched.remove(0)),
        _ => bail!(
            "Multiple microscopes match; supply device from list_microscopes (USB id or video source)"
        ),
    }
}

pub fn require_profile(camera: &Microscope) -> Result<()> {
    ensure!(
        camera.known_control_profile,
        "Control mappings are established only for USB a547:000b bcdDevice={PROFILE_BCD}; found {}. Refusing guessed control semantics.",
        camera.firmware_bcd
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn camera(id: &str, video: &str) -> Microscope {
        Microscope {
            id: id.into(),
            vendor_id: "a547".into(),
            product_id: "000b".into(),
            firmware_bcd: "0419".into(),
            known_control_profile: true,
            product: None,
            serial: None,
            bus: 2,
            address: 6,
            video_nodes: vec![VideoNode {
                path: video.into(),
                capture: true,
                metadata: false,
                accessible: true,
                error: None,
            }],
        }
    }
    #[test]
    fn selection_requires_unambiguous_supported_identity() {
        assert!(select(vec![], None).is_err());
        assert!(
            select(
                vec![
                    camera("2-2.2", "/dev/video0"),
                    camera("2-2.3", "/dev/video2")
                ],
                None
            )
            .is_err()
        );
        assert_eq!(
            select(vec![camera("2-2.2", "/dev/video0")], Some("/dev/video0"))
                .unwrap()
                .id,
            "2-2.2"
        );
        assert!(select(vec![camera("2-2.2", "/dev/video0")], Some("/tmp/video0")).is_err());
    }
    #[test]
    fn unknown_firmware_never_uses_the_profile() {
        let mut camera = camera("2-2.2", "/dev/video0");
        assert!(require_profile(&camera).is_ok());
        camera.known_control_profile = false;
        camera.firmware_bcd = "9999".into();
        assert!(require_profile(&camera).is_err());
    }
    #[test]
    fn port_identity_round_trips() {
        assert_eq!(port_id(2, &[2, 3]), "2-2.3");
        assert_eq!(parse_port_id("2-2.3").unwrap(), (2, vec![2, 3]));
        assert!(parse_port_id("usb2").is_err());
        assert_eq!(bcd_string(0x0419), PROFILE_BCD);
    }
}
