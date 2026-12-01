//! Hardware operations. No dependency on MCP or external programs.
use crate::{
    capture::{self, CaptureOptions, Frame},
    controls::{self, Change, Setting, V4lControls},
    discovery::{self, Microscope},
    protocol::{self, PrivateChange, PrivateSetting, RusbTransport},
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
use v4l::{Device, frameinterval::FrameIntervalEnum, framesize::FrameSizeEnum, video::Capture};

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
        Ok(Payload::Json(json!({"microscopes":discovery::list()?})))
    }
    fn direct_device(selector: Option<&str>) -> Result<(Microscope, Device)> {
        let camera = discovery::resolve(selector)?;
        discovery::require_profile(&camera)?;
        let dev = discovery::open_capture(&camera, selector)?;
        Ok((camera, dev))
    }
    pub fn capabilities(&mut self, selector: Option<&str>) -> Result<Payload> {
        let camera = discovery::resolve(selector)?;
        let video = match discovery::open_capture(&camera, selector) {
            Ok(dev) => {
                video_capabilities(&dev).unwrap_or_else(|e| json!({"error":format!("{e:#}")}))
            }
            Err(error) => json!({"error":format!("{error:#}")}),
        };
        let direct = if camera.known_control_profile {
            match discovery::open_capture(&camera, selector) {
                Ok(dev) => match controls::read_all(&mut V4lControls(&dev)) {
                    Ok(controls) => json!({"controls":controls}),
                    Err(error) => json!({"error":format!("{error:#}")}),
                },
                Err(error) => json!({"error":format!("{error:#}")}),
            }
        } else {
            json!({"error":"Unverified firmware; corrected control mappings are disabled"})
        };
        Ok(Payload::Json(json!({
            "identity":camera,"video":video,"direct":direct,"private":protocol::catalog(),
            "unsupported":["hardware_zoom","software_zoom","image_scaling","recording","software_autofocus","calibration","factory_reset"],
            "warnings":[
                "Never run concurrently with ToupLite.",
                "Direct settings use raw firmware units, not calibrated focus distance or exposure time.",
                "Capture requires exclusive V4L2 buffer ownership; busy cameras cause errors, not forced detach.",
                "Private USB writes require explicit permission to interrupt video.",
                "Capture restores the previous format/frame interval after releasing its own buffers."
            ]
        })))
    }
    pub fn get_controls(&mut self, selector: Option<&str>) -> Result<Payload> {
        let (camera, dev) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"controls":controls::read_all(&mut V4lControls(&dev))?}),
        ))
    }
    pub fn set_controls(&mut self, selector: Option<&str>, changes: &[Change]) -> Result<Payload> {
        let (camera, dev) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"confirmed":controls::set(&mut V4lControls(&dev),changes)?,
            "note":"Checked readback; sequential writes, not a hardware-atomic transaction. Auto/manual mode is unchanged."}),
        ))
    }
    pub fn reset_controls(
        &mut self,
        selector: Option<&str>,
        settings: &[Setting],
    ) -> Result<Payload> {
        let (camera, dev) = Self::direct_device(selector)?;
        Ok(Payload::Json(
            json!({"device":camera.id,"confirmed":controls::reset(&mut V4lControls(&dev),settings)?,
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
        let camera = discovery::resolve(selector)?;
        let dev = discovery::open_capture(&camera, selector)?;
        let frame = capture::capture(&dev, options)?;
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
            allow,
            "Explicit allow_interrupt_stream=true is required after user permission; private controls interrupt video"
        );
        let camera = discovery::resolve(selector)?;
        discovery::require_profile(&camera)?;
        // No V4L2 handle is retained by Hardware or the worker. Discovery handles
        // have already closed before libusb detaches the control interface.
        let report = protocol::execute(&mut RusbTransport::open(&camera)?, changes, allow)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let rediscovered = loop {
            let found = discovery::resolve(Some(&camera.id));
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
            allow,
            "Explicit allow_interrupt_stream=true is required; private defaults interrupt video"
        );
        let changes = protocol::default_changes(settings)?;
        self.private(selector, &changes, allow)
    }
}

fn video_capabilities(dev: &Device) -> Result<Value> {
    let caps = dev.query_caps()?;
    let current = dev.format()?;
    let params = dev.params()?;
    let mut formats = Vec::new();
    for format in dev.enum_formats()? {
        let mut sizes = Vec::new();
        for size in dev.enum_framesizes(format.fourcc)? {
            match size.size {
                FrameSizeEnum::Discrete(size)=>{
                    let intervals=dev.enum_frameintervals(format.fourcc,size.width,size.height)?
                        .into_iter().map(|i|match i.interval {
                            FrameIntervalEnum::Discrete(f)=>json!({"type":"discrete","numerator":f.numerator,"denominator":f.denominator}),
                            FrameIntervalEnum::Stepwise(s)=>json!({"type":"stepwise","min":s.min.to_string(),"max":s.max.to_string(),"step":s.step.to_string()}),
                        }).collect::<Vec<_>>();
                    sizes.push(json!({"type":"discrete","width":size.width,"height":size.height,"frame_intervals_seconds":intervals}));
                }
                FrameSizeEnum::Stepwise(size)=>sizes.push(json!({"type":"stepwise",
                    "min_width":size.min_width,"max_width":size.max_width,"step_width":size.step_width,
                    "min_height":size.min_height,"max_height":size.max_height,"step_height":size.step_height})),
            }
        }
        formats.push(json!({"fourcc":format.fourcc.to_string(),"description":format.description,"sizes":sizes}));
    }
    Ok(json!({"driver":caps.driver,"card":caps.card,"bus":caps.bus,
        "current_format":{"width":current.width,"height":current.height,"fourcc":current.fourcc.to_string(),
            "interval_numerator":params.interval.numerator,"interval_denominator":params.interval.denominator},
        "formats":formats}))
}
