//! sysfs USB enumeration and V4L2 node association.
use crate::discovery::{Microscope, PROFILE_BCD, VideoNode};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};
use v4l::{Device, capability::Flags};

const USB_ROOT: &str = "/sys/bus/usb/devices";
const VIDEO_ROOT: &str = "/sys/class/video4linux";

fn text(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

/// Canonical sysfs directory of the USB device at the camera's port identity.
fn sysfs(camera: &Microscope) -> Result<PathBuf> {
    fs::canonicalize(Path::new(USB_ROOT).join(&camera.id))
        .context("USB device disappeared from sysfs")
}

fn video_nodes(usb: &Path) -> Result<Vec<VideoNode>> {
    let mut nodes = Vec::new();
    let video_root = Path::new(VIDEO_ROOT);
    if !video_root.exists() {
        return Ok(nodes);
    }
    for node in fs::read_dir(video_root)? {
        let node = node?;
        let Ok(real) = fs::canonicalize(node.path().join("device")) else {
            continue;
        };
        if !real.starts_with(usb) {
            continue;
        }
        let path = format!("/dev/{}", node.file_name().to_string_lossy());
        let caps = Device::with_path(&path).and_then(|dev| dev.query_caps());
        nodes.push(match caps {
            Ok(caps) => VideoNode {
                path,
                capture: caps.capabilities.contains(Flags::VIDEO_CAPTURE),
                metadata: caps.capabilities.contains(Flags::META_CAPTURE),
                accessible: true,
                error: None,
            },
            Err(error) => VideoNode {
                path,
                capture: false,
                metadata: false,
                accessible: false,
                error: Some(error.to_string()),
            },
        });
    }
    nodes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(nodes)
}

pub fn list() -> Result<Vec<Microscope>> {
    let root = Path::new(USB_ROOT);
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
        let usb = fs::canonicalize(&path)?;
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
            video_nodes: video_nodes(&usb)?,
        });
    }
    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cameras)
}

/// Open the camera's capture node, re-verifying it still belongs to the same USB port.
pub fn open_capture(camera: &Microscope, selector: Option<&str>) -> Result<Device> {
    let node = camera.video_nodes.iter().find(|node| {
        node.capture && node.accessible
            && selector.is_none_or(|s| !s.starts_with("/dev/") || s == node.path)
    }).context("No accessible video capture node. Close ToupLite; if it left uvcvideo unbound, reattach it outside this server. Metadata nodes cannot capture images.")?;
    let dev = Device::with_path(&node.path).context("Open capture device")?;
    let name = Path::new(&node.path)
        .file_name()
        .context("Invalid video node")?;
    let real = fs::canonicalize(Path::new(VIDEO_ROOT).join(name).join("device"))?;
    ensure!(
        real.starts_with(sysfs(camera)?),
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
