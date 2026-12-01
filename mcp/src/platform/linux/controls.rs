//! Direct controls through uvcvideo's standard V4L2 mapping of the UVC controls.
use super::v4l2;
use crate::controls::{ControlInfo, ControlIo, RAW_UNITS, Setting, UvcControl, UvcUnit};
use anyhow::{Result, bail};
use v4l::{Device, v4l_sys as sys};

/// uvcvideo's fixed V4L2 control id for a standard UVC control.
fn v4l2_id(control: UvcControl) -> Result<u32> {
    use UvcUnit::{CameraTerminal as CT, ProcessingUnit as PU};
    Ok(match (control.unit, control.selector) {
        (PU, 0x01) => sys::V4L2_CID_BACKLIGHT_COMPENSATION,
        (PU, 0x02) => sys::V4L2_CID_BRIGHTNESS,
        (PU, 0x03) => sys::V4L2_CID_CONTRAST,
        (PU, 0x04) => sys::V4L2_CID_GAIN,
        (PU, 0x08) => sys::V4L2_CID_SHARPNESS,
        (CT, 0x06) => sys::V4L2_CID_FOCUS_ABSOLUTE,
        (unit, selector) => bail!("No uvcvideo mapping for {unit:?} selector {selector:#x}"),
    })
}

const BLOCKED: u32 = sys::V4L2_CTRL_FLAG_DISABLED
    | sys::V4L2_CTRL_FLAG_READ_ONLY
    | sys::V4L2_CTRL_FLAG_GRABBED
    | sys::V4L2_CTRL_FLAG_INACTIVE;

pub struct V4lControls(pub Device);

impl ControlIo for V4lControls {
    fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
        let id = v4l2_id(setting.uvc())?;
        let query = v4l2::query_control(&self.0, id)?;
        Ok(ControlInfo {
            setting,
            nominal_name: setting.uvc().nominal_name,
            native_api: "v4l2",
            native_id: id,
            native_flags: query.flags,
            writable: query.flags & BLOCKED == 0,
            min: query.minimum,
            max: query.maximum,
            step: query.step,
            default: query.default_value,
            units: RAW_UNITS,
        })
    }
    fn read(&mut self, setting: Setting) -> Result<i64> {
        v4l2::get_integer(&self.0, v4l2_id(setting.uvc())?)
    }
    fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
        v4l2::set_integer(&self.0, v4l2_id(setting.uvc())?, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_functions_use_misleading_kernel_controls() {
        assert_eq!(
            v4l2_id(Setting::Focus.uvc()).unwrap(),
            sys::V4L2_CID_BACKLIGHT_COMPENSATION
        );
        assert_eq!(
            v4l2_id(Setting::WbRed.uvc()).unwrap(),
            sys::V4L2_CID_FOCUS_ABSOLUTE
        );
        assert_eq!(
            v4l2_id(Setting::ExposureTime.uvc()).unwrap(),
            sys::V4L2_CID_BRIGHTNESS
        );
        for setting in Setting::ALL {
            assert!(v4l2_id(setting.uvc()).is_ok());
        }
    }
}
