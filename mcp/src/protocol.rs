//! ToupTek device-profile private command protocol, independent of libusb, the
//! operating system and MCP. Backends supply a [`ControlPipe`], plus
//! [`InterfaceOwnership`] where the OS video driver blocks shared requests.
use anyhow::{Context, Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, thread, time::Duration};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrivateSetting {
    Hflip,
    Vflip,
    ExposureTarget,
    Denoise,
    WbMode,
    AutoExposure,
    Sharpness,
    Saturation,
    Gamma,
    Contrast,
    Brightness,
    Antiflicker,
    ColorMode,
    AfMode,
    Bitrate,
}

impl PrivateSetting {
    pub const ALL: [Self; 15] = [
        Self::Hflip,
        Self::Vflip,
        Self::ExposureTarget,
        Self::Denoise,
        Self::WbMode,
        Self::AutoExposure,
        Self::Sharpness,
        Self::Saturation,
        Self::Gamma,
        Self::Contrast,
        Self::Brightness,
        Self::Antiflicker,
        Self::ColorMode,
        Self::AfMode,
        Self::Bitrate,
    ];
    pub fn command(self) -> u16 {
        match self {
            Self::Hflip => 0x02,
            Self::Vflip => 0x03,
            Self::ExposureTarget => 0x04,
            Self::Denoise => 0x05,
            Self::WbMode => 0x10,
            Self::AutoExposure => 0x13,
            Self::Sharpness => 0x16,
            Self::Saturation => 0x17,
            Self::Gamma => 0x18,
            Self::Contrast => 0x19,
            Self::Brightness => 0x1a,
            Self::Antiflicker => 0x1b,
            Self::ColorMode => 0x20,
            Self::AfMode => 0x22,
            Self::Bitrate => 0x32,
        }
    }
    pub fn envelope(self) -> (u16, u16) {
        match self {
            Self::Hflip | Self::Vflip | Self::AutoExposure | Self::ColorMode => (0, 1),
            Self::WbMode | Self::Antiflicker => (0, 2),
            Self::AfMode => (0, 3),
            Self::ExposureTarget => (6, 15),
            Self::Denoise => (2, 10),
            Self::Sharpness => (20, 24),
            Self::Saturation => (30, 60),
            Self::Gamma => (1, 11),
            Self::Contrast => (50, 60),
            Self::Brightness => (27, 50),
            Self::Bitrate => (13, 20),
        }
    }
    pub fn recorded_default(self) -> Option<u16> {
        match self {
            Self::ExposureTarget => Some(6),
            Self::Denoise => Some(10),
            Self::AutoExposure => Some(1),
            Self::Sharpness => Some(20),
            Self::Saturation => Some(50),
            Self::Gamma => Some(10),
            Self::Brightness => Some(50),
            Self::Bitrate => Some(20),
            _ => None,
        }
    }
    fn trailer(self) -> bool {
        matches!(self, Self::Hflip | Self::Vflip)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PrivateChange {
    pub setting: PrivateSetting,
    pub value: u16,
}

pub fn catalog() -> serde_json::Value {
    serde_json::json!({
        "access": "Native libusb class requests on the camera terminal; see private_access for whether video is interrupted on this platform",
        "readback_verified": false,
        "limits": "Conservative observed-value envelopes; NOT established firmware ranges",
        "controls": PrivateSetting::ALL.into_iter().map(|setting| {
            let (min,max)=setting.envelope();
            serde_json::json!({"setting":setting,"command":setting.command(),
                "accepted_min":min,"accepted_max":max,"recorded_touplite_default":setting.recorded_default()})
        }).collect::<Vec<_>>(),
        "warnings": [
            "Mode integers are recorded, but exact UI labels are not fully verified.",
            "WB mode=2 had additional app traffic; setting that register alone is not a complete UI replay.",
            "Flip trailer 0x23 is preserved; its exact meaning is unknown.",
            "Bitrate units and setting persistence are unverified.",
            "Defaults come from captured ToupLite Defaults-button writes, not universal factory defaults.",
            "No hardware zoom, calibration, reset-all, or arbitrary raw command tool."
        ]
    })
}

pub fn default_changes(settings: &[PrivateSetting]) -> Result<Vec<PrivateChange>> {
    ensure!(
        !settings.is_empty() && settings.len() <= 8,
        "Select 1..8 private settings with observed defaults"
    );
    let changes = settings
        .iter()
        .map(|setting| {
            Ok(PrivateChange {
                setting: *setting,
                value: setting.recorded_default().with_context(|| {
                    format!("No observed Defaults-button value for {setting:?}; refusing to guess")
                })?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    validate(&changes)?;
    Ok(changes)
}

fn validate(changes: &[PrivateChange]) -> Result<()> {
    ensure!(
        !changes.is_empty() && changes.len() <= 15,
        "Specify 1..15 private control changes"
    );
    let mut seen = BTreeSet::new();
    for change in changes {
        ensure!(
            seen.insert(change.setting.command()),
            "Duplicate setting {:?}",
            change.setting
        );
        let (min, max) = change.setting.envelope();
        ensure!(
            (min..=max).contains(&change.value),
            "{:?}={} outside conservative observed envelope {min}..{max}",
            change.setting,
            change.value
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireWrite {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub data: [u8; 2],
}
impl WireWrite {
    fn new(selector: u16, value: u16) -> Self {
        Self {
            request_type: 0x21,
            request: 0x01,
            value: selector << 8,
            index: 0x0100,
            data: value.to_le_bytes(),
        }
    }
}

/// Class requests on the device's default control pipe. Mockable.
pub trait ControlPipe {
    fn write(&mut self, write: &WireWrite) -> Result<usize>;
    fn gap(&mut self) {
        thread::sleep(Duration::from_millis(2));
    }
}

/// Exclusive ownership of the video-control interface, for platforms whose
/// video driver refuses class requests from other clients. Mockable, including
/// cleanup errors.
pub trait InterfaceOwnership {
    fn driver_active(&mut self) -> Result<bool>;
    fn detach(&mut self) -> Result<()>;
    fn claim(&mut self) -> Result<()>;
    fn release(&mut self) -> Result<()>;
    fn attach(&mut self) -> Result<()>;
}

/// How private commands reach the camera on a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// The video driver is detached and interface 0 claimed; video is interrupted.
    ExclusiveInterface,
    /// Requests share the default control pipe with the video driver; video continues.
    SharedControlPipe,
}

impl Access {
    pub fn interrupts_video(self) -> bool {
        self == Self::ExclusiveInterface
    }
}

fn write_pair(pipe: &mut impl ControlPipe, selector: u16, value: u16) -> Result<()> {
    let length = pipe.write(&WireWrite::new(selector, value))?;
    ensure!(length == 2, "Short USB write ({length}/2 bytes)");
    Ok(())
}

/// Serialized command-select/data writes. Data is never sent after a failed or
/// short selection.
fn send(
    pipe: &mut impl ControlPipe,
    changes: &[PrivateChange],
    completed: &mut Vec<PrivateChange>,
) -> Result<()> {
    for change in changes {
        write_pair(pipe, 0x0f, change.setting.command())?;
        pipe.gap();
        write_pair(pipe, 0x0b, change.value)?;
        completed.push(change.clone());
        if change.setting.trailer() {
            pipe.gap();
            write_pair(pipe, 0x0f, 0x23)?;
        }
    }
    Ok(())
}

struct Session<'a, T: InterfaceOwnership> {
    io: &'a mut T,
    detached: bool,
    claimed: bool,
}
impl<T: InterfaceOwnership> Session<'_, T> {
    fn cleanup(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        if self.claimed {
            match self.io.release() {
                Ok(()) => self.claimed = false,
                Err(e) => errors.push(format!("release: {e:#}")),
            }
        }
        if self.detached {
            match self.io.attach() {
                Ok(()) => self.detached = false,
                Err(e) => errors.push(format!("reattach video driver: {e:#}")),
            }
        }
        ensure!(
            errors.is_empty(),
            "USB cleanup failed: {}. Driver may require manual recovery.",
            errors.join("; ")
        );
        Ok(())
    }
}
impl<T: InterfaceOwnership> Drop for Session<'_, T> {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("USB recovery failed: {error:#}");
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PrivateReport {
    pub writes_completed: Vec<PrivateChange>,
    pub readback_verified: bool,
    pub access: Access,
    pub video_interrupted: bool,
    pub driver_was_bound: bool,
    pub driver_reattached: bool,
    pub warning: &'static str,
}

fn partial_failure(
    operation: &Result<()>,
    cleanup: &Result<()>,
    completed: &[PrivateChange],
) -> anyhow::Error {
    anyhow::anyhow!(
        "Private operation: {operation:?}; cleanup: {cleanup:?}; completed data writes: {completed:?}. Partial changes may remain. No verified private readback or rollback."
    )
}

/// Detach the video driver, claim interface 0, write, then release and reattach.
pub fn execute_exclusive<T: ControlPipe + InterfaceOwnership>(
    io: &mut T,
    changes: &[PrivateChange],
    allow_interrupt_stream: bool,
) -> Result<PrivateReport> {
    ensure!(
        allow_interrupt_stream,
        "Explicit allow_interrupt_stream=true is required after user permission: this operation detaches the video driver and tears down active video. Never run with ToupLite."
    );
    validate(changes)?;
    let driver_was_bound = io.driver_active()?;
    let mut session = Session {
        io,
        detached: false,
        claimed: false,
    };
    let mut writes_completed = Vec::new();
    let operation = (|| -> Result<()> {
        if driver_was_bound {
            session.io.detach()?;
            session.detached = true;
        }
        session.io.claim()?;
        session.claimed = true;
        send(&mut *session.io, changes, &mut writes_completed)
    })();
    let cleanup = session.cleanup();
    if operation.is_err() || cleanup.is_err() {
        return Err(partial_failure(&operation, &cleanup, &writes_completed));
    }
    Ok(PrivateReport {
        writes_completed,
        readback_verified: false,
        access: Access::ExclusiveInterface,
        video_interrupted: true,
        driver_was_bound,
        driver_reattached: driver_was_bound,
        warning: "USB completion confirms writes only, not setting persistence or optical autofocus. Existing captures were interrupted. Rediscover video nodes. If the driver was originally unbound, it remains unbound.",
    })
}

/// Write over the control pipe shared with the bound video driver.
pub fn execute_shared(
    pipe: &mut impl ControlPipe,
    changes: &[PrivateChange],
) -> Result<PrivateReport> {
    validate(changes)?;
    let mut writes_completed = Vec::new();
    let operation = send(pipe, changes, &mut writes_completed);
    if operation.is_err() {
        return Err(partial_failure(&operation, &Ok(()), &writes_completed));
    }
    Ok(PrivateReport {
        writes_completed,
        readback_verified: false,
        access: Access::SharedControlPipe,
        video_interrupted: false,
        driver_was_bound: true,
        driver_reattached: false,
        warning: "USB completion confirms writes only, not setting persistence or optical autofocus. The video driver stayed bound; another application changing the same private selector concurrently could interleave commands.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    #[derive(Default)]
    struct Mock {
        events: Vec<String>,
        writes: Vec<WireWrite>,
        fail: Option<&'static str>,
        short: bool,
    }
    impl Mock {
        fn event(&mut self, name: &str) -> Result<()> {
            self.events.push(name.into());
            if self.fail == Some(name) {
                bail!("injected {name} failure")
            }
            Ok(())
        }
    }
    impl InterfaceOwnership for Mock {
        fn driver_active(&mut self) -> Result<bool> {
            self.event("active")?;
            Ok(true)
        }
        fn detach(&mut self) -> Result<()> {
            self.event("detach")
        }
        fn claim(&mut self) -> Result<()> {
            self.event("claim")
        }
        fn release(&mut self) -> Result<()> {
            self.event("release")
        }
        fn attach(&mut self) -> Result<()> {
            self.event("attach")
        }
    }
    impl ControlPipe for Mock {
        fn write(&mut self, w: &WireWrite) -> Result<usize> {
            self.writes.push(w.clone());
            self.event("write")?;
            Ok(if self.short { 1 } else { 2 })
        }
        fn gap(&mut self) {}
    }
    fn flip() -> Vec<PrivateChange> {
        vec![PrivateChange {
            setting: PrivateSetting::Hflip,
            value: 1,
        }]
    }
    #[test]
    fn exact_flip_setup_order_and_cleanup() {
        let mut mock = Mock::default();
        let report = execute_exclusive(&mut mock, &flip(), true).unwrap();
        assert_eq!(
            mock.writes,
            vec![
                WireWrite::new(0x0f, 2),
                WireWrite::new(0x0b, 1),
                WireWrite::new(0x0f, 0x23)
            ]
        );
        assert_eq!(
            mock.writes[0],
            WireWrite {
                request_type: 0x21,
                request: 1,
                value: 0x0f00,
                index: 0x0100,
                data: [2, 0]
            }
        );
        assert!(mock.events.ends_with(&["release".into(), "attach".into()]));
        assert!(!report.readback_verified);
    }
    #[test]
    fn no_consent_or_invalid_values_never_touch_usb() {
        let mut mock = Mock::default();
        assert!(execute_exclusive(&mut mock, &flip(), false).is_err());
        assert!(
            execute_exclusive(
                &mut mock,
                &[PrivateChange {
                    setting: PrivateSetting::Hflip,
                    value: 2
                }],
                true
            )
            .is_err()
        );
        assert!(mock.events.is_empty());
    }
    #[test]
    fn failed_or_short_selection_sends_no_data_and_restores_driver() {
        for fail in [false, true] {
            let mut mock = Mock {
                fail: if fail { Some("write") } else { None },
                short: !fail,
                ..Default::default()
            };
            assert!(execute_exclusive(&mut mock, &flip(), true).is_err());
            assert_eq!(mock.writes.len(), 1);
            assert_eq!(mock.writes[0].value, 0x0f00);
            assert!(mock.events.ends_with(&["release".into(), "attach".into()]));
        }
    }
    #[test]
    fn failed_claim_still_reattaches_and_failed_cleanup_is_reported() {
        let mut mock = Mock {
            fail: Some("claim"),
            ..Default::default()
        };
        assert!(execute_exclusive(&mut mock, &flip(), true).is_err());
        assert_eq!(mock.events, vec!["active", "detach", "claim", "attach"]);
        let mut mock = Mock {
            fail: Some("attach"),
            ..Default::default()
        };
        assert!(
            execute_exclusive(&mut mock, &flip(), true)
                .unwrap_err()
                .to_string()
                .contains("cleanup")
        );
    }
    #[test]
    fn defaults_are_observed_not_guessed() {
        assert_eq!(
            default_changes(&[PrivateSetting::Gamma]).unwrap()[0].value,
            10
        );
        assert!(default_changes(&[PrivateSetting::AfMode]).is_err());
        assert!(default_changes(&[PrivateSetting::Contrast]).is_err());
        assert!(default_changes(&[]).is_err());
        assert!(default_changes(&[PrivateSetting::Gamma, PrivateSetting::Gamma]).is_err());
    }
    #[test]
    fn shared_access_writes_without_touching_ownership() {
        let mut mock = Mock::default();
        let report = execute_shared(&mut mock, &flip()).unwrap();
        assert_eq!(
            mock.writes,
            vec![
                WireWrite::new(0x0f, 2),
                WireWrite::new(0x0b, 1),
                WireWrite::new(0x0f, 0x23)
            ]
        );
        assert_eq!(mock.events, vec!["write", "write", "write"]);
        assert!(!report.video_interrupted);
        let mut mock = Mock {
            short: true,
            ..Default::default()
        };
        assert!(execute_shared(&mut mock, &flip()).is_err());
        assert_eq!(mock.writes.len(), 1);
        let mut mock = Mock::default();
        let invalid = [PrivateChange {
            setting: PrivateSetting::Hflip,
            value: 2,
        }];
        assert!(execute_shared(&mut mock, &invalid).is_err());
        assert!(mock.writes.is_empty());
    }
    #[test]
    fn once_command_uses_little_endian_data_without_flip_trailer() {
        let mut mock = Mock::default();
        execute_exclusive(
            &mut mock,
            &[PrivateChange {
                setting: PrivateSetting::AfMode,
                value: 3,
            }],
            true,
        )
        .unwrap();
        assert_eq!(
            mock.writes,
            vec![WireWrite::new(0x0f, 0x22), WireWrite::new(0x0b, 3)]
        );
        assert_eq!(mock.writes[1].data, [3, 0]);
    }
}
