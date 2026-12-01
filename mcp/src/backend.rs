//! OS-independent hardware operations over the platform backend. No
//! dependency on MCP or external programs.
use crate::{
    capture::{self, CaptureOptions, Frame},
    controls::{self, Change, Setting},
    discovery::{self, Microscope},
    platform::{Native, Platform},
    protocol::{self, PrivateChange, PrivateSetting},
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub enum Payload {
    Json(Value),
    Image {
        frame: Frame,
        device: String,
        saved_path: Option<PathBuf>,
    },
}

pub struct Hardware {
    image_dir: Option<PathBuf>,
    capture_number: u64,
}

impl Hardware {
    pub fn new(image_dir: Option<PathBuf>) -> Result<Self> {
        let image_dir = image_dir
            .map(|path| {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&path)?;
                fs::canonicalize(path)
            })
            .transpose()?;
        Ok(Self {
            image_dir,
            capture_number: 0,
        })
    }
    /// Advisory cross-process lock; other applications do not honor this lock.
    pub fn lock() -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(std::env::temp_dir().join("touptek-bridge.lock"))?;
        file.try_lock_exclusive()
            .context("Another touptek-bridge process is using hardware; retry later")?;
        Ok(file)
    }
    pub fn list(&mut self) -> Result<Payload> {
        Ok(Payload::Json(
            json!({"platform":Native::NAME,"microscopes":Native::list()?}),
        ))
    }
    fn resolve(selector: Option<&str>) -> Result<Microscope> {
        discovery::select(Native::list()?, selector)
    }
    fn direct_device(
        selector: Option<&str>,
    ) -> Result<(Microscope, <Native as Platform>::Controls)> {
        let camera = Self::resolve(selector)?;
        discovery::require_profile(&camera)?;
        let controls = Native::open_controls(&camera, selector)?;
        Ok((camera, controls))
    }
    pub fn capabilities(&mut self, selector: Option<&str>) -> Result<Payload> {
        let camera = Self::resolve(selector)?;
        let error = |e: anyhow::Error| json!({"error":format!("{e:#}")});
        let video = Native::video_capabilities(&camera, selector).unwrap_or_else(error);
        let direct = if camera.known_control_profile {
            Native::open_controls(&camera, selector)
                .and_then(|mut io| controls::read_all(&mut io))
                .map_or_else(error, |controls| json!({"controls":controls}))
        } else {
            json!({"error":"Unverified firmware; corrected control mappings are disabled"})
        };
        let mut warnings = vec![
            "Never run concurrently with ToupLite.",
            "Direct settings use raw firmware units, not calibrated focus distance or exposure time.",
        ];
        warnings.extend(Native::warnings());
        Ok(Payload::Json(json!({
            "platform":Native::NAME,
            "identity":camera,"video":video,"direct":direct,"private":protocol::catalog(),
            "private_access":Native::PRIVATE_ACCESS,
            "private_interrupts_video":Native::PRIVATE_ACCESS.interrupts_video(),
            "unsupported":["hardware_zoom","software_zoom","image_scaling","recording","software_autofocus","calibration","factory_reset"],
            "warnings":warnings
        })))
    }
    pub fn get_controls(&mut self, selector: Option<&str>) -> Result<Payload> {
        let (camera, mut io) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"controls":controls::read_all(&mut io)?}),
        ))
    }
    pub fn set_controls(&mut self, selector: Option<&str>, changes: &[Change]) -> Result<Payload> {
        let (camera, mut io) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"confirmed":controls::set(&mut io,changes)?,
            "note":"Checked readback; sequential writes, not a hardware-atomic transaction. Auto/manual mode is unchanged."}),
        ))
    }
    pub fn reset_controls(
        &mut self,
        selector: Option<&str>,
        settings: &[Setting],
    ) -> Result<Payload> {
        let (camera, mut io) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"confirmed":controls::reset(&mut io,settings)?,
            "source":"Device-advertised GET_DEF values, not necessarily ToupLite application defaults",
            "note":"Only explicitly selected controls reset. No factory reset, automatic mode change or calibration."}),
        ))
    }
    pub fn capture(
        &mut self,
        selector: Option<&str>,
        options: &CaptureOptions,
        save: bool,
    ) -> Result<Payload> {
        capture::validate_options(options)?;
        ensure!(
            !save || self.image_dir.is_some(),
            "Saving requires server --capture-dir PATH; no arbitrary tool-supplied paths"
        );
        let camera = Self::resolve(selector)?;
        let frame = Native::capture(&camera, selector, options)?;
        let saved_path = if save {
            Some(self.save(&frame.jpeg)?)
        } else {
            None
        };
        Ok(Payload::Image {
            frame,
            device: camera.id,
            saved_path,
        })
    }
    fn save(&mut self, jpeg: &[u8]) -> Result<PathBuf> {
        let root = self
            .image_dir
            .as_ref()
            .context("No capture directory configured")?;
        self.capture_number += 1;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = root.join(format!("touptek-{nanos}-{}.jpg", self.capture_number));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        if let Err(error) = file.write_all(jpeg) {
            let _ = fs::remove_file(&path); // Only the unique file this operation just created.
            return Err(error.into());
        }
        Ok(path)
    }
    pub fn private(
        &mut self,
        selector: Option<&str>,
        changes: &[PrivateChange],
        allow: bool,
    ) -> Result<Payload> {
        // Reject absent consent before USB discovery or opening handles.
        ensure!(
            allow || !Native::PRIVATE_ACCESS.interrupts_video(),
            "Explicit allow_interrupt_stream=true is required after user permission; private controls interrupt video on this platform"
        );
        let camera = Self::resolve(selector)?;
        discovery::require_profile(&camera)?;
        let report = Native::private(&camera, changes, allow)?;
        if !report.video_interrupted {
            return Ok(Payload::Json(json!({"device":camera.id,"result":report})));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let rediscovered = loop {
            let found = Self::resolve(Some(&camera.id));
            if found
                .as_ref()
                .is_ok_and(|c| !report.driver_was_bound || c.video_nodes.iter().any(|n| n.capture))
                || Instant::now() >= deadline
            {
                break found;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Ok(Payload::Json(json!({"device":camera.id,"result":report,
            "rediscovered":rediscovered.as_ref().ok(),
            "rediscovery_error":rediscovered.err().map(|e|format!("{e:#}"))})))
    }
    pub fn reset_private(
        &mut self,
        selector: Option<&str>,
        settings: &[PrivateSetting],
        allow: bool,
    ) -> Result<Payload> {
        ensure!(
            allow || !Native::PRIVATE_ACCESS.interrupts_video(),
            "Explicit allow_interrupt_stream=true is required; private defaults interrupt video on this platform"
        );
        let changes = protocol::default_changes(settings)?;
        self.private(selector, &changes, allow)
    }
}
