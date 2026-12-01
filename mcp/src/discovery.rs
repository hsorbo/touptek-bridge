//! Native discovery for supported ToupTek USB devices.
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
use v4l::{Device, capability::Flags};

pub const VID: u16 = 0xa547;
pub const PID: u16 = 0x000b;
pub const PROFILE_BCD: &str = "0419";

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
    /// USB port identity, stable across driver detach/reattach.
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
    #[serde(skip)]
    pub sysfs: PathBuf,
}

fn text(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

pub fn list() -> Result<Vec<Microscope>> {
    let root = Path::new("/sys/bus/usb/devices");
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut cameras = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if text(path.join("idVendor")).as_deref() != Some("a547")
            || text(path.join("idProduct")).as_deref() != Some("000b")
        {
            continue;
        }
        let firmware_bcd = text(path.join("bcdDevice")).context("Missing USB firmware revision")?;
        let sysfs = fs::canonicalize(&path)?;
        let mut video_nodes = Vec::new();
        let video_root = Path::new("/sys/class/video4linux");
        if video_root.exists() {
            for node in fs::read_dir(video_root)? {
                let node = node?;
                let Ok(real) = fs::canonicalize(node.path().join("device")) else {
                    continue;
                };
                if !real.starts_with(&sysfs) {
                    continue;
                }
                let video_path = format!("/dev/{}", node.file_name().to_string_lossy());
                let caps = Device::with_path(&video_path).and_then(|dev| dev.query_caps());
                video_nodes.push(match caps {
                    Ok(caps) => VideoNode {
                        path: video_path,
                        capture: caps.capabilities.contains(Flags::VIDEO_CAPTURE),
                        metadata: caps.capabilities.contains(Flags::META_CAPTURE),
                        accessible: true,
                        error: None,
                    },
                    Err(error) => VideoNode {
                        path: video_path,
                        capture: false,
                        metadata: false,
                        accessible: false,
                        error: Some(error.to_string()),
                    },
                });
            }
        }
        video_nodes.sort_by(|a, b| a.path.cmp(&b.path));
        cameras.push(Microscope {
            id: entry.file_name().to_string_lossy().into_owned(),
            vendor_id: "a547".into(),
            product_id: "000b".into(),
            known_control_profile: firmware_bcd == PROFILE_BCD,
            firmware_bcd,
            product: text(path.join("product")),
            serial: text(path.join("serial")),
            bus: text(path.join("busnum"))
                .context("Missing USB bus")?
                .parse()?,
            address: text(path.join("devnum"))
                .context("Missing USB address")?
                .parse()?,
            video_nodes,
            sysfs,
        });
    }
    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cameras)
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
            "Multiple microscopes match; supply device from list_microscopes (USB id or video node)"
        ),
    }
}

pub fn resolve(selector: Option<&str>) -> Result<Microscope> {
    select(list()?, selector)
}

pub fn require_profile(camera: &Microscope) -> Result<()> {
    ensure!(
        camera.known_control_profile,
        "Control mappings are established only for USB a547:000b bcdDevice={PROFILE_BCD}; found {}. Refusing guessed control semantics.",
        camera.firmware_bcd
    );
    Ok(())
}

pub fn open_capture(camera: &Microscope, selector: Option<&str>) -> Result<Device> {
    let node = camera.video_nodes.iter().find(|node| {
        node.capture && node.accessible
            && selector.is_none_or(|s| !s.starts_with("/dev/") || s == node.path)
    }).context("No accessible video capture node. Close ToupLite; if it left uvcvideo unbound, reattach it outside this server. Metadata nodes cannot capture images.")?;
    let dev = Device::with_path(&node.path).context("Open capture device")?;
    let name = Path::new(&node.path)
        .file_name()
        .context("Invalid video node")?;
    let real = fs::canonicalize(
        Path::new("/sys/class/video4linux")
            .join(name)
            .join("device"),
    )?;
    ensure!(
        real.starts_with(&camera.sysfs),
        "Video node USB identity changed while opening"
    );
    let caps = dev.query_caps()?;
    ensure!(
        caps.capabilities.contains(Flags::VIDEO_CAPTURE),
        "Not a capture node"
    );
    ensure!(
        caps.driver == "uvcvideo",
        "Unexpected V4L2 driver {}; refusing unknown backend",
        caps.driver
    );
    Ok(dev)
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
            sysfs: PathBuf::new(),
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
}
