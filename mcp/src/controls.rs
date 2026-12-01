//! ToupTek device-profile functions mapped to the firmware's nominal UVC controls.
use crate::native;
use anyhow::{Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use v4l::{Device, v4l_sys as sys};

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

impl Setting {
    pub const ALL: [Self; 6] = [
        Self::Focus,
        Self::ExposureTime,
        Self::Gain,
        Self::WbRed,
        Self::WbGreen,
        Self::WbBlue,
    ];
    pub fn id(self) -> u32 {
        match self {
            Self::Focus => sys::V4L2_CID_BACKLIGHT_COMPENSATION,
            Self::ExposureTime => sys::V4L2_CID_BRIGHTNESS,
            Self::Gain => sys::V4L2_CID_GAIN,
            Self::WbRed => sys::V4L2_CID_FOCUS_ABSOLUTE,
            Self::WbGreen => sys::V4L2_CID_CONTRAST,
            Self::WbBlue => sys::V4L2_CID_SHARPNESS,
        }
    }
    pub fn kernel_name(self) -> &'static str {
        match self {
            Self::Focus => "backlight_compensation",
            Self::ExposureTime => "brightness",
            Self::Gain => "gain",
            Self::WbRed => "focus_absolute",
            Self::WbGreen => "contrast",
            Self::WbBlue => "sharpness",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlInfo {
    pub setting: Setting,
    pub kernel_id: u32,
    pub kernel_name: String,
    pub min: i64,
    pub max: i64,
    pub step: u64,
    pub default: i64,
    pub flags: u32,
    pub units: &'static str,
}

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
}

pub struct V4lControls<'a>(pub &'a Device);

impl ControlIo for V4lControls<'_> {
    fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
        let query = native::query_control(self.0, setting.id())?;
        Ok(ControlInfo {
            setting,
            kernel_id: setting.id(),
            kernel_name: setting.kernel_name().into(),
            min: query.minimum,
            max: query.maximum,
            step: query.step,
            default: query.default_value,
            flags: query.flags,
            units: "raw firmware units; focus and exposure are not calibrated physical units",
        })
    }
    fn read(&mut self, setting: Setting) -> Result<i64> {
        native::get_integer(self.0, setting.id())
    }
    fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
        native::set_integer(self.0, setting.id(), value)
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
    let blocked = sys::V4L2_CTRL_FLAG_DISABLED
        | sys::V4L2_CTRL_FLAG_READ_ONLY
        | sys::V4L2_CTRL_FLAG_GRABBED
        | sys::V4L2_CTRL_FLAG_INACTIVE;
    ensure!(
        info.flags & blocked == 0,
        "{:?} is not currently writable (flags {:#x})",
        info.setting,
        info.flags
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

fn checked_write(io: &mut impl ControlIo, change: &Change) -> Result<()> {
    io.write(change.setting, change.value)?;
    let actual = io.read(change.setting)?;
    ensure!(
        actual == change.value,
        "{:?}: requested {}, read back {actual}. Automatic mode may be overriding writes.",
        change.setting,
        change.value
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
    }
    impl Mock {
        fn new() -> Self {
            Self {
                values: Setting::ALL.into_iter().map(|s| (s, 20)).collect(),
                writes: vec![],
                fail_once: None,
                ignore_once: None,
            }
        }
    }
    impl ControlIo for Mock {
        fn inspect(&mut self, setting: Setting) -> Result<ControlInfo> {
            Ok(ControlInfo {
                setting,
                kernel_id: setting.id(),
                kernel_name: setting.kernel_name().into(),
                min: 0,
                max: 100,
                step: 2,
                default: 10,
                flags: 0,
                units: "raw",
            })
        }
        fn read(&mut self, setting: Setting) -> Result<i64> {
            Ok(self.values[&setting])
        }
        fn write(&mut self, setting: Setting, value: i64) -> Result<()> {
            self.writes.push((setting, value));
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
        assert_eq!(Setting::Focus.id(), sys::V4L2_CID_BACKLIGHT_COMPENSATION);
        assert_eq!(Setting::WbRed.id(), sys::V4L2_CID_FOCUS_ABSOLUTE);
        assert_eq!(Setting::ExposureTime.id(), sys::V4L2_CID_BRIGHTNESS);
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
