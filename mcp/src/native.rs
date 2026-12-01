//! Typed Linux V4L2 wrappers used by the ToupTek backend.
use anyhow::{Context, Result, ensure};
use std::{ffi::c_void, io, mem};
use v4l::{Device, v4l_sys as sys, v4l2};

/// Caller must match the request to T's Linux UAPI layout and initialize all pointers.
pub(crate) unsafe fn ioctl<T>(
    dev: &Device,
    request: v4l2::vidioc::_IOC_TYPE,
    value: &mut T,
) -> io::Result<()> {
    loop {
        // SAFETY: guaranteed by the caller; the device owns a live descriptor.
        match unsafe {
            v4l2::ioctl(
                dev.handle().fd(),
                request,
                (value as *mut T).cast::<c_void>(),
            )
        } {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

pub fn query_control(dev: &Device, id: u32) -> Result<sys::v4l2_query_ext_ctrl> {
    // SAFETY: this C UAPI struct is valid with all fields zero.
    let mut query: sys::v4l2_query_ext_ctrl = unsafe { mem::zeroed() };
    query.id = id;
    // SAFETY: QUERY_EXT_CTRL takes this exact struct, with no user pointers.
    unsafe { ioctl(dev, v4l2::vidioc::VIDIOC_QUERY_EXT_CTRL, &mut query) }
        .with_context(|| format!("Query control {id:#x}"))?;
    ensure!(
        query.type_ == sys::v4l2_ctrl_type_V4L2_CTRL_TYPE_INTEGER,
        "Expected integer control at {id:#x}; firmware/driver mapping differs"
    );
    Ok(query)
}

pub fn get_integer(dev: &Device, id: u32) -> Result<i64> {
    // SAFETY: this C UAPI struct is valid with all fields zero.
    let mut control: sys::v4l2_control = unsafe { mem::zeroed() };
    control.id = id;
    // SAFETY: G_CTRL takes v4l2_control; only known scalar integer controls are used.
    unsafe { ioctl(dev, v4l2::vidioc::VIDIOC_G_CTRL, &mut control) }
        .with_context(|| format!("Read control {id:#x}"))?;
    Ok(i64::from(control.value))
}

pub fn set_integer(dev: &Device, id: u32, value: i64) -> Result<()> {
    // SAFETY: this C UAPI struct is valid with all fields zero.
    let mut control: sys::v4l2_control = unsafe { mem::zeroed() };
    control.id = id;
    control.value = value
        .try_into()
        .context("Value exceeds V4L2 scalar integer size")?;
    // SAFETY: S_CTRL takes v4l2_control; value was range-checked by the control layer.
    unsafe { ioctl(dev, v4l2::vidioc::VIDIOC_S_CTRL, &mut control) }
        .with_context(|| format!("Set control {id:#x} to {value}"))
}
