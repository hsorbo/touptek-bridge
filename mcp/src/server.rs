use crate::{
    backend::{Hardware, Payload},
    capture::CaptureOptions,
    controls::{Change, Setting},
    protocol::{PrivateChange, PrivateSetting},
};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars::{self, JsonSchema},
    tool, tool_handler, tool_router,
};
use serde::Deserialize;
use std::{path::PathBuf, thread};
use tokio::sync::{mpsc, oneshot};

type Operation = Box<dyn FnOnce(&mut Hardware) -> Result<Payload> + Send>;
enum Job {
    Run(Operation, oneshot::Sender<Result<Payload>>),
    Stop(oneshot::Sender<()>),
}

/// Exactly one dedicated thread owns and executes hardware operations.
#[derive(Clone)]
pub struct Worker {
    tx: mpsc::Sender<Job>,
}
impl Worker {
    pub fn start(image_dir: Option<PathBuf>) -> Result<(Self, thread::JoinHandle<()>)> {
        let mut hardware = Hardware::new(image_dir)?;
        let (tx, mut rx) = mpsc::channel::<Job>(8);
        let handle = thread::Builder::new()
            .name("touptek-hardware".into())
            .spawn(move || {
                while let Some(job) = rx.blocking_recv() {
                    match job {
                        Job::Run(operation, reply) => {
                            if reply.is_closed() {
                                continue;
                            } // Cancelled before touching hardware.
                            // Cancellation after this point cannot skip native cleanup.
                            let result =
                                Hardware::lock().and_then(|_lock| operation(&mut hardware));
                            let _ = reply.send(result);
                        }
                        Job::Stop(reply) => {
                            let _ = reply.send(());
                            break;
                        }
                    }
                }
            })?;
        Ok((Self { tx }, handle))
    }
    async fn call(
        &self,
        operation: impl FnOnce(&mut Hardware) -> Result<Payload> + Send + 'static,
    ) -> Result<Payload> {
        let (reply, receive) = oneshot::channel();
        self.tx
            .send(Job::Run(Box::new(operation), reply))
            .await
            .map_err(|_| anyhow::anyhow!("Hardware worker stopped; restart server"))?;
        receive
            .await
            .context("Hardware worker stopped during operation")?
    }
    pub async fn shutdown(&self) {
        let (reply, receive) = oneshot::channel();
        if self.tx.send(Job::Stop(reply)).await.is_ok() {
            let _ = receive.await;
        }
    }
}

#[derive(Clone)]
pub struct TouptekServer {
    tool_router: ToolRouter<Self>,
    worker: Worker,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeviceArgs {
    /// USB port id or video source path from list_microscopes. Omit only when one microscope is connected.
    device: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetArgs {
    device: Option<String>,
    changes: Vec<Change>,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResetArgs {
    device: Option<String>,
    /// Explicit selection only. Resetting focus physically moves the lens.
    settings: Vec<Setting>,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CaptureArgs {
    device: Option<String>,
    #[serde(default)]
    options: CaptureOptions,
    /// Also save the returned JPEG bytes to the server's configured capture directory.
    #[serde(default)]
    save: bool,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PrivateArgs {
    device: Option<String>,
    changes: Vec<PrivateChange>,
    /// Required on platforms where private writes interrupt video (Linux), and only after user permission. Never use with ToupLite.
    #[serde(default)]
    allow_interrupt_stream: bool,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResetPrivateArgs {
    device: Option<String>,
    /// Only names with recorded Defaults-button values; unknown defaults are rejected.
    settings: Vec<PrivateSetting>,
    #[serde(default)]
    allow_interrupt_stream: bool,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OnceArgs {
    device: Option<String>,
    /// Permit focus movement; on Linux also permits detaching uvcvideo, interrupting active capture.
    #[serde(default)]
    allow_interrupt_stream: bool,
}

impl TouptekServer {
    pub fn new(worker: Worker) -> Self {
        Self {
            tool_router: Self::tool_router(),
            worker,
        }
    }
    async fn execute(
        &self,
        operation: impl FnOnce(&mut Hardware) -> Result<Payload> + Send + 'static,
    ) -> CallToolResult {
        match self.worker.call(operation).await.and_then(contents) {
            Ok(contents) => CallToolResult::success(contents),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))]),
        }
    }
}

fn contents(payload: Payload) -> Result<Vec<ContentBlock>> {
    Ok(match payload {
        Payload::Json(value) => vec![ContentBlock::text(serde_json::to_string_pretty(&value)?)],
        Payload::Image {
            frame,
            device,
            saved_path,
        } => vec![
            ContentBlock::text(serde_json::to_string(&serde_json::json!({
                "device":device,"frame":frame,"saved_path":saved_path,
                "processing":frame.processing
            }))?),
            ContentBlock::image(STANDARD.encode(&frame.jpeg), "image/jpeg"),
        ],
    })
}

#[tool_router]
impl TouptekServer {
    #[tool(
        description = "Discover connected a547:000b microscopes, USB ids, firmware revisions, serials and native video sources (V4L2 nodes on Linux, AVFoundation device ids on macOS). Includes devices with unbound drivers or inaccessible sources. Read-only.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_microscopes(&self) -> CallToolResult {
        self.execute(Hardware::list).await
    }
    #[tool(
        description = "Read microscope capabilities natively: platform backend, actual control mappings and values/ranges, camera formats/resolutions/frame rates, private command catalog, whether private commands interrupt video on this platform, known defaults, unsupported features and caveats. No writes, detach or streaming.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_capabilities(&self, Parameters(args): Parameters<DeviceArgs>) -> CallToolResult {
        self.execute(move |h| h.capabilities(args.device.as_deref()))
            .await
    }
    #[tool(
        description = "Read actual focus, exposure_time, gain, wb_red, wb_green and wb_blue natively (V4L2 ioctls on Linux, UVC class requests over libusb on macOS). Includes raw-unit ranges and device-advertised defaults. Corrected firmware-specific meanings, not nominal UVC names.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn get_controls(&self, Parameters(args): Parameters<DeviceArgs>) -> CallToolResult {
        self.execute(move |h| h.get_controls(args.device.as_deref()))
            .await
    }
    #[tool(
        description = "Set selected actual microscope controls natively, without detaching the video driver or interrupting video. Focus physically moves the lens. Values use raw firmware units. Validates the entire batch and checks readback; attempts rollback on failure. Sequential, not hardware-atomic. Does not switch automatic/manual modes."
    )]
    async fn set_controls(&self, Parameters(args): Parameters<SetArgs>) -> CallToolResult {
        self.execute(move |h| h.set_controls(args.device.as_deref(), &args.changes))
            .await
    }
    #[tool(
        description = "Reset explicitly selected direct microscope controls to device-advertised GET_DEF values, with checked readback. These may differ from ToupLite UI defaults. Resetting focus moves the lens. No implicit reset-all, calibration or factory reset."
    )]
    async fn reset_controls(&self, Parameters(args): Parameters<ResetArgs>) -> CallToolResult {
        self.execute(move |h| h.reset_controls(args.device.as_deref(), &args.settings))
            .await
    }
    #[tool(
        description = "Capture an actual microscope image at an exact advertised MJPEG resolution, without cropping or scaling. Linux: original camera JPEG bytes via V4L2 mmap. macOS: AVFoundation-decoded frame re-encoded as JPEG (the metadata's processing field says which). Default 1920x1080. Optionally save with save=true if server has --capture-dir. Close other capture apps; busy devices error rather than being evicted. Restores the previous format afterwards."
    )]
    async fn capture_image(&self, Parameters(args): Parameters<CaptureArgs>) -> CallToolResult {
        self.execute(move |h| h.capture(args.device.as_deref(), &args.options, args.save))
            .await
    }
    #[tool(
        description = "Native private USB controls: flips, actual brightness/contrast/gamma/saturation/sharpness, denoise, exposure target/auto, WB/AF modes, antiflicker, color mode and bitrate. Serialized command-select/data writes. Linux: INTERRUPTS VIDEO by detaching then reattaching uvcvideo; explicit allow_interrupt_stream=true is required after user permission. macOS: shares the control pipe with Apple's UVC driver, video continues, the flag is not required. No verified readback or private rollback; partial changes may remain. See get_capabilities for conservative limits and unresolved semantics. Never run with ToupLite."
    )]
    async fn set_private_controls(
        &self,
        Parameters(args): Parameters<PrivateArgs>,
    ) -> CallToolResult {
        self.execute(move |h| {
            h.private(
                args.device.as_deref(),
                &args.changes,
                args.allow_interrupt_stream,
            )
        })
        .await
    }
    #[tool(
        description = "Reset selected private controls to Defaults-button values actually captured from ToupLite: exposure_target=6, denoise=10, auto_exposure=1, sharpness=20, saturation=50, gamma=10, brightness=50, bitrate=20. Unknown defaults are rejected. On Linux INTERRUPTS VIDEO and requires explicit allow_interrupt_stream=true. Native libusb only. No calibration, factory reset, complete UI-group replay or verified readback."
    )]
    async fn reset_private_controls(
        &self,
        Parameters(args): Parameters<ResetPrivateArgs>,
    ) -> CallToolResult {
        self.execute(move |h| {
            h.reset_private(
                args.device.as_deref(),
                &args.settings,
                args.allow_interrupt_stream,
            )
        })
        .await
    }
    #[tool(
        description = "Send the observed Once autofocus command (private 0x22 <- 3) natively over USB. Moves focus. On Linux INTERRUPTS VIDEO by detaching then reattaching uvcvideo, and requires explicit allow_interrupt_stream=true after user permission. USB success does not prove optical focus success; state-dependent firmware behavior remains incompletely verified. No calibration."
    )]
    async fn autofocus_once(&self, Parameters(args): Parameters<OnceArgs>) -> CallToolResult {
        self.execute(move |h| {
            h.private(
                args.device.as_deref(),
                &[PrivateChange {
                    setting: PrivateSetting::AfMode,
                    value: 3,
                }],
                args.allow_interrupt_stream,
            )
        })
        .await
    }
}

#[tool_handler(router=self.tool_router)]
impl ServerHandler for TouptekServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("touptek-mcp",env!("CARGO_PKG_VERSION")))
            .with_instructions("Native X5FCAM4K8MPA microscope server. Start with list_microscopes and get_capabilities. Actual controls have corrected firmware-specific names and raw units. capture_image returns a camera frame, not a desktop screenshot: original JPEG bytes on Linux, an AVFoundation-decoded and re-encoded JPEG on macOS. No zoom, scaling, recording, calibration or subprocess tools. Obtain explicit user permission before private USB operations that interrupt video (Linux). Never run with ToupLite. Once started, hardware operations retain ownership through request cancellation to complete cleanup; SIGKILL or unplugging cannot guarantee recovery.")
    }
}
