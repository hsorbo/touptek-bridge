//! Device-profile direct controls: the corrected microscope functions carried by
//! the firmware's nominal UVC controls, plus OS-independent batch validation,
//! readback and rollback. Platform backends implement [`ControlIo`].
use anyhow::{Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, thread, time::Duration};

#[derive(
    Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    Focus,
    ExposureTime,
    Gain,
    WbRed,
    WbGreen,
    WbBlue,
}

/// UVC entity on the video-control interface (interface 0) of this firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UvcUnit {
    CameraTerminal,
    ProcessingUnit,
}
impl UvcUnit {
    pub fn id(self) -> u8 {
        match self {
            Self::CameraTerminal => 1,
            Self::ProcessingUnit => 2,
        }
    }
}

/// The nominal UVC control that actually carries a microscope function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UvcControl {
    pub unit: UvcUnit,
    pub selector: u8,
    /// Nominal UVC/V4L2 name; misleading on this firmware.
    pub nominal_name: &'static str,
    /// Two-byte payload signedness per the UVC specification.
    pub signed: bool,
}

impl Setting {
    pub const ALL: [Self; 6] = [
        Self::Focus,
        Self::ExposureTime,
        Self::Gain,
        Self::WbRed,
        Self::WbGreen,
        Self::WbBlue,
    ];
    /// Captured ToupLite traffic established these mappings; see ASTRA notes.
    pub fn uvc(self) -> UvcControl {
        use UvcUnit::{CameraTerminal as CT, ProcessingUnit as PU};
        let (unit, selector, nominal_name, signed) = match self {
            Self::Focus => (PU, 0x01, "backlight_compensation", false),
            Self::ExposureTime => (PU, 0x02, "brightness", true),
            Self::Gain => (PU, 0x04, "gain", false),
            Self::WbRed => (CT, 0x06, "focus_absolute", false),
            Self::WbGreen => (PU, 0x03, "contrast", false),
            Self::WbBlue => (PU, 0x08, "sharpness", false),
        };
        UvcControl {
            unit,
            selector,
            nominal_name,
            signed,
        }
    }
    /// How long readback may lag a write. The focus motor reports its old
    /// position until it arrives: about 0.1 s for one step and 1.1 s for 512
    /// raw units on macOS (2026-12-01), so a full-range move takes about 2 s.
    pub fn settle_timeout(self) -> Duration {
        match self {
            Self::Focus => Duration::from_secs(4),
            _ => Duration::ZERO,
        }
    }
}

/// Interval between readback polls while a control settles.
pub const SETTLE_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Serialize)]
pub struct ControlInfo {
    pub setting: Setting,
    /// The misleading nominal UVC/V4L2 control name that carries this function.
    pub nominal_name: &'static str,
    /// Platform access path: `v4l2` (Linux ioctls) or `uvc` (class requests over libusb).
    pub native_api: &'static str,
    /// V4L2 control id, or `unit << 8 | selector` for UVC.
    pub native_id: u32,
    /// V4L2 control flags, or the UVC GET_INFO capability byte.
    pub native_flags: u32,
    /// Derived by the backend from `native_flags`.
    pub writable: bool,
    pub min: i64,
    pub max: i64,
    pub step: u64,
    pub default: i64,
    pub units: &'static str,
}

pub const RAW_UNITS: &str =
    "raw firmware units; focus and exposure are not calibrated physical units";

#[derive(Debug, Serialize)]
pub struct ControlState {
    #[serde(flatten)]
    pub info: ControlInfo,
    pub value: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub setting: Setting,
    pub value: i64,
}

/// Small interface for testing validation, readback and rollback without hardware.
pub trait ControlIo {
    fn inspect(&mut self, setting: Setting) -> Result<ControlInfo>;
    fn read(&mut self, setting: Setting) -> Result<i64>;
    fn write(&mut self, setting: Setting, value: i64) -> Result<()>;
    /// Wait between readback polls; mockable so tests do not sleep.
    fn pause(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
}

pub fn read_all(io: &mut impl ControlIo) -> Result<Vec<ControlState>> {
    Setting::ALL
        .into_iter()
        .map(|setting| {
            Ok(ControlState {
                info: io.inspect(setting)?,
                value: io.read(setting)?,
            })
        })
        .collect()
}

fn validate(info: &ControlInfo, value: i64) -> Result<()> {
    ensure!(
        info.writable,
        "{:?} is not currently writable ({} flags {:#x})",
        info.setting,
        info.native_api,
        info.native_flags
    );
    ensure!(
        info.min <= info.max && info.step > 0,
        "Invalid advertised range for {:?}",
        info.setting
    );
    ensure!(
        value >= info.min
            && value <= info.max
            && (i128::from(value) - i128::from(info.min)) % i128::from(info.step) == 0
            && i32::try_from(value).is_ok(),
        "{:?}={value} outside advertised {}..{} step {}",
        info.setting,
        info.min,
        info.max,
        info.step
    );
    Ok(())
}

/// Write, then read back until the value matches or the setting's settle
/// timeout passes.
fn checked_write(io: &mut impl ControlIo, change: &Change) -> Result<()> {
    io.write(change.setting, change.value)?;
    let polls = change.setting.settle_timeout().as_millis() / SETTLE_POLL.as_millis();
    let mut actual = io.read(change.setting)?;
    for _ in 0..polls {
        if actual == change.value {
            break;
        }
        io.pause(SETTLE_POLL);
        actual = io.read(change.setting)?;
    }
    ensure!(
        actual == change.value,
        "{:?}: requested {}, read back {actual} after {:?}. Automatic mode may be overriding writes.",
        change.setting,
        change.value,
        change.setting.settle_timeout()
    );
    Ok(())
}

pub fn set(io: &mut impl ControlIo, changes: &[Change]) -> Result<Vec<ControlState>> {
    ensure!(
        !changes.is_empty() && changes.len() <= 6,
        "Specify 1..6 direct control changes"
    );
    let mut seen = BTreeSet::new();
    let mut originals = Vec::new();
    let mut descriptions = Vec::new();
    // Validate the entire batch and obtain originals before the first write.
    for change in changes {
        ensure!(
            seen.insert(change.setting),
            "Duplicate setting {:?}",
            change.setting
        );
        let info = io.inspect(change.setting)?;
        validate(&info, change.value)?;
        descriptions.push(info);
        originals.push(Change {
            setting: change.setting,
            value: io.read(change.setting)?,
        });
    }
    for (index, change) in changes.iter().enumerate() {
        if let Err(error) = checked_write(io, change) {
            // Include the failing write: the write may succeed before readback fails.
            let restore_errors = originals[..=index]
                .iter()
                .rev()
                .filter_map(|old| {
                    checked_write(io, old)
                        .err()
                        .map(|e| format!("{:?}: {e:#}", old.setting))
                })
                .collect::<Vec<_>>();
            bail!(
                "Set failed: {error:#}. Rollback attempted; restoration errors: {restore_errors:?}. Batch is not hardware-atomic."
            );
        }
    }
    // All reported values were checked immediately after their write. Avoid new
    // fallible I/O after confirmation, which could create an ambiguous error.
    Ok(changes
        .iter()
        .zip(descriptions)
        .map(|(change, info)| ControlState {
            info,
            value: change.value,
        })
        .collect())
}

pub fn reset(io: &mut impl ControlIo, settings: &[Setting]) -> Result<Vec<ControlState>> {
    ensure!(
        !settings.is_empty() && settings.len() <= 6,
        "Select 1..6 settings; no implicit reset-all"
    );
    let changes = settings
        .iter()
        .map(|setting| {
            Ok(Change {
                setting: *setting,
                value: io.inspect(*setting)?.default,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    set(io, &changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    struct Mock {
        values: BTreeMap<Setting, i64>,
        writes: Vec<(Setting, i64)>,
        fail_once: Option<Setting>,
        ignore_once: Option<Setting>,
        /// Reads that still return the previous value after a write.
        lag_reads: u32,
        lagging: Option<(Setting, i64, u32)>,
        pauses: u32,
    }
    impl Mock {
        fn new() -> Self {
            Self {
                values: Setting::ALL.into_iter().map(|s| (s, 20)).collect(),
                writes: vec![],
                fail_once: None,
                ignore_once: None,
                lag_reads: 0,
                lagging: None,
                pauses: 0,
            }
        }
    }
    impl ControlIo for Mock {
        fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
            Ok(ControlInfo {
                setting,
                nominal_name: setting.uvc().nominal_name,
                native_api: "mock",
                native_id: 0,
                native_flags: 0,
                writable: true,
                min: 0,
                max: 100,
                step: 2,
                default: 10,
                units: "raw",
            })
        }
        fn read(&mut self, setting: Setting) -> Result<i64> {
            if let Some((lagging, old, remaining)) = self.lagging
                && lagging == setting
                && remaining > 0
            {
                self.lagging = Some((lagging, old, remaining - 1));
                return Ok(old);
            }
            Ok(self.values[&setting])
        }
        fn pause(&mut self, _duration: Duration) {
            self.pauses += 1;
        }
        fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
            self.writes.push((setting, value));
            if self.lag_reads > 0 {
                self.lagging = Some((setting, self.values[&setting], self.lag_reads));
            }
            if self.ignore_once == Some(setting) {
                self.ignore_once = None;
                return Ok(());
            }
            self.values.insert(setting, value);
            if self.fail_once == Some(setting) {
                self.fail_once = None;
                bail!("write completed but transport reported error");
            }
            Ok(())
        }
    }
    #[test]
    fn actual_mapping_is_not_nominal_uvc() {
        let focus = Setting::Focus.uvc();
        assert_eq!(
            (focus.unit, focus.selector),
            (UvcUnit::ProcessingUnit, 0x01)
        );
        assert_eq!(focus.nominal_name, "backlight_compensation");
        let red = Setting::WbRed.uvc();
        assert_eq!((red.unit, red.selector), (UvcUnit::CameraTerminal, 0x06));
        assert_eq!(Setting::ExposureTime.uvc().nominal_name, "brightness");
    }
    #[test]
    fn unwritable_controls_are_refused_before_io() {
        struct ReadOnly(Mock);
        impl ControlIo for ReadOnly {
            fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
                Ok(ControlInfo {
                    writable: false,
                    ..self.0.inspect(setting)?
                })
            }
            fn read(&mut self, setting: Setting) -> Result<i64> {
                self.0.read(setting)
            }
            fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
                self.0.write(setting, value)
            }
            fn pause(&mut self, _duration: Duration) {}
        }
        let mut io = ReadOnly(Mock::new());
        let change = Change {
            setting: Setting::Gain,
            value: 22,
        };
        assert!(set(&mut io, &[change]).is_err());
        assert!(io.0.writes.is_empty());
    }
    #[test]
    fn readback_mismatch_triggers_restoration() {
        let mut mock = Mock::new();
        mock.ignore_once = Some(Setting::Focus);
        let error = set(
            &mut mock,
            &[Change {
                setting: Setting::Focus,
                value: 22,
            }],
        )
        .unwrap_err();
        assert!(error.to_string().contains("read back 20"));
        assert_eq!(
            mock.writes,
            vec![(Setting::Focus, 22), (Setting::Focus, 20)]
        );
        assert_eq!(mock.values[&Setting::Focus], 20);
    }
    #[test]
    fn focus_readback_waits_for_the_motor() {
        let mut mock = Mock::new();
        mock.lag_reads = 5;
        let change = Change {
            setting: Setting::Focus,
            value: 40,
        };
        set(&mut mock, &[change]).unwrap();
        assert_eq!(mock.writes, vec![(Setting::Focus, 40)]);
        assert_eq!(mock.pauses, 5);
    }
    #[test]
    fn only_focus_waits_for_readback() {
        let mut mock = Mock::new();
        mock.lag_reads = 1;
        let change = Change {
            setting: Setting::Gain,
            value: 40,
        };
        assert!(set(&mut mock, &[change]).is_err());
        assert_eq!(mock.pauses, 0);
    }
    #[test]
    fn validates_whole_batch_before_writing() {
        let mut mock = Mock::new();
        assert!(
            set(
                &mut mock,
                &[
                    Change {
                        setting: Setting::Focus,
                        value: 22
                    },
                    Change {
                        setting: Setting::Gain,
                        value: 101
                    }
                ]
            )
            .is_err()
        );
        assert!(mock.writes.is_empty());
        assert!(
            set(
                &mut mock,
                &[Change {
                    setting: Setting::Focus,
                    value: 21
                }]
            )
            .is_err()
        );
        assert!(
            set(
                &mut mock,
                &[
                    Change {
                        setting: Setting::Focus,
                        value: 22
                    },
                    Change {
                        setting: Setting::Focus,
                        value: 24
                    }
                ]
            )
            .is_err()
        );
        assert!(mock.writes.is_empty());
    }
    #[test]
    fn rolls_back_attempted_writes_including_failed_one() {
        let mut mock = Mock::new();
        mock.fail_once = Some(Setting::Gain);
        assert!(
            set(
                &mut mock,
                &[
                    Change {
                        setting: Setting::Focus,
                        value: 22
                    },
                    Change {
                        setting: Setting::Gain,
                        value: 24
                    }
                ]
            )
            .is_err()
        );
        assert_eq!(mock.values[&Setting::Focus], 20);
        assert_eq!(mock.values[&Setting::Gain], 20);
        assert_eq!(
            mock.writes,
            vec![
                (Setting::Focus, 22),
                (Setting::Gain, 24),
                (Setting::Gain, 20),
                (Setting::Focus, 20)
            ]
        );
    }
    #[test]
    fn resets_only_selected_controls() {
        let mut mock = Mock::new();
        reset(&mut mock, &[Setting::Focus]).unwrap();
        assert_eq!(mock.values[&Setting::Focus], 10);
        assert_eq!(mock.values[&Setting::Gain], 20);
        assert!(reset(&mut mock, &[]).is_err());
    }
}
