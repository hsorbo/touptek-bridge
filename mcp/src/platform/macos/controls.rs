//! Direct controls as UVC class requests over libusb. macOS's UVC driver
//! keeps interface 0 but does not block requests on the default control pipe,
//! so no detach or claim is needed and video continues.
use crate::{
    controls::{ControlInfo, ControlIo, RAW_UNITS, Setting, UvcControl},
    usb::{CONTROL_INTERFACE, TIMEOUT, UvcDevice},
};
use anyhow::{Context, Result, ensure};

const CLASS_INTERFACE_IN: u8 = 0xa1;
const CLASS_INTERFACE_OUT: u8 = 0x21;
const SET_CUR: u8 = 0x01;
const GET_CUR: u8 = 0x81;
const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const GET_RES: u8 = 0x84;
const GET_INFO: u8 = 0x86;
const GET_DEF: u8 = 0x87;

/// GET_INFO: D0 GET supported, D1 SET supported, D2 disabled by automatic
/// mode, D5 disabled by incompatible commit state.
fn writable(info: u8) -> bool {
    info & 0b11 == 0b11 && info & (1 << 2 | 1 << 5) == 0
}

fn decode(control: UvcControl, bytes: [u8; 2]) -> i64 {
    if control.signed {
        i64::from(i16::from_le_bytes(bytes))
    } else {
        i64::from(u16::from_le_bytes(bytes))
    }
}

fn encode(control: UvcControl, value: i64) -> Result<[u8; 2]> {
    Ok(if control.signed {
        i16::try_from(value)
            .context("Value exceeds the control's 16-bit signed range")?
            .to_le_bytes()
    } else {
        u16::try_from(value)
            .context("Value exceeds the control's 16-bit unsigned range")?
            .to_le_bytes()
    })
}

fn native_id(control: UvcControl) -> u32 {
    u32::from(control.unit.id()) << 8 | u32::from(control.selector)
}

pub struct UvcControls(pub UvcDevice);

impl UvcControls {
    fn request(&self, request: u8, control: UvcControl, buffer: &mut [u8]) -> Result<()> {
        let length = self
            .0
            .handle()
            .read_control(
                CLASS_INTERFACE_IN,
                request,
                u16::from(control.selector) << 8,
                u16::from(control.unit.id()) << 8 | u16::from(CONTROL_INTERFACE),
                buffer,
                TIMEOUT,
            )
            .with_context(|| {
                format!(
                    "UVC request {request:#x} for {} ({:?} selector {:#x})",
                    control.nominal_name, control.unit, control.selector
                )
            })?;
        ensure!(
            length == buffer.len(),
            "Short UVC response ({length}/{} bytes)",
            buffer.len()
        );
        Ok(())
    }
    /// Two-byte value; this firmware's GET_LEN returns 0, so the UVC
    /// specification's size is used for every mapped control.
    fn value(&self, request: u8, control: UvcControl) -> Result<i64> {
        let mut bytes = [0; 2];
        self.request(request, control, &mut bytes)?;
        Ok(decode(control, bytes))
    }
}

impl ControlIo for UvcControls {
    fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
        let control = setting.uvc();
        let mut info = [0];
        self.request(GET_INFO, control, &mut info)?;
        let step = self.value(GET_RES, control)?;
        Ok(ControlInfo {
            setting,
            nominal_name: control.nominal_name,
            native_api: "uvc",
            native_id: native_id(control),
            native_flags: u32::from(info[0]),
            writable: writable(info[0]),
            min: self.value(GET_MIN, control)?,
            max: self.value(GET_MAX, control)?,
            step: u64::try_from(step).context("Negative UVC resolution")?,
            default: self.value(GET_DEF, control)?,
            units: RAW_UNITS,
        })
    }
    fn read(&mut self, setting: Setting) -> Result<i64> {
        self.value(GET_CUR, setting.uvc())
    }
    fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
        let control = setting.uvc();
        let data = encode(control, value)?;
        let length = self
            .0
            .handle()
            .write_control(
                CLASS_INTERFACE_OUT,
                SET_CUR,
                u16::from(control.selector) << 8,
                u16::from(control.unit.id()) << 8 | u16::from(CONTROL_INTERFACE),
                &data,
                TIMEOUT,
            )
            .with_context(|| format!("UVC SET_CUR {} = {value}", control.nominal_name))?;
        ensure!(length == 2, "Short UVC write ({length}/2 bytes)");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn payloads_follow_uvc_signedness() {
        let exposure = Setting::ExposureTime.uvc();
        let focus = Setting::Focus.uvc();
        assert_eq!(decode(exposure, [0xff, 0xff]), -1);
        assert_eq!(decode(focus, [0x56, 0x03]), 854);
        assert_eq!(encode(focus, 854).unwrap(), [0x56, 0x03]);
        assert!(encode(focus, -1).is_err());
        assert!(encode(exposure, 40000).is_err());
    }
    #[test]
    fn info_byte_gates_writes() {
        assert!(writable(0x03));
        assert!(!writable(0x01));
        assert!(!writable(0x07));
        assert!(!writable(0x23));
    }
    #[test]
    fn native_ids_identify_entity_and_selector() {
        assert_eq!(native_id(Setting::WbRed.uvc()), 0x0106);
        assert_eq!(native_id(Setting::Focus.uvc()), 0x0201);
    }
}
