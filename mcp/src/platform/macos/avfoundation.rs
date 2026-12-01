//! AVFoundation capture. macOS's UVC driver publishes the camera's MJPEG modes
//! only as decoded pixel formats, so frames are decoded by the OS and
//! re-encoded here as JPEG. The original camera bytes are not reachable
//! without detaching Apple's driver, which needs root.
use crate::{
    capture::{CaptureOptions, Frame, MAX_FRAME, SourceTimestamp, jpeg_dimensions},
    discovery::VideoNode,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    AnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, ProtocolObject},
};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat,
    AVCaptureDeviceInput, AVCaptureOutput, AVCaptureSession, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaType, AVMediaTypeVideo,
};
use objc2_core_foundation::{CFNumber, CFString};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    slice,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

pub const PROCESSING: &str = "MJPEG decoded by macOS AVFoundation, then re-encoded as baseline JPEG (quality 92); not the camera's original bytes";
const JPEG_QUALITY: u8 = 92;
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(60);
const DECOMPRESSED_FROM: &str = "com.apple.cmio.format_extension.decompressed_from_format_type";

fn fourcc(code: u32) -> String {
    code.to_be_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// Name of the camera's USB stream codec behind a decoded AVFoundation format.
fn stream_name(code: u32) -> String {
    match &code.to_be_bytes() {
        b"dmb1" | b"jpeg" => "MJPG".into(),
        b"avc1" => "H264".into(),
        _ => fourcc(code),
    }
}

/// One AVFoundation format with its decoded and USB-stream identities.
struct Mode {
    format: Retained<AVCaptureDeviceFormat>,
    width: u32,
    height: u32,
    delivered: String,
    source: String,
    frame_rates: Vec<(f64, f64)>,
    min_frame_duration: Option<CMTime>,
}

fn mode(format: Retained<AVCaptureDeviceFormat>) -> Mode {
    // SAFETY: AVCaptureDeviceFormat getters have no preconditions.
    let description = unsafe { format.formatDescription() };
    // SAFETY: AVCaptureDevice formats are video format descriptions.
    let (dimensions, delivered) = unsafe {
        (
            CMVideoFormatDescriptionGetDimensions(&description),
            description.media_sub_type(),
        )
    };
    let key = CFString::from_static_str(DECOMPRESSED_FROM);
    // SAFETY: valid key; the returned property list is retained.
    let source = unsafe { description.extension(&key) }
        .and_then(|value| value.downcast::<CFNumber>().ok())
        .and_then(|number| number.as_i64())
        .and_then(|code| u32::try_from(code).ok());
    // SAFETY: as above.
    let ranges = unsafe { format.videoSupportedFrameRateRanges() };
    let frame_rates = ranges
        .iter()
        // SAFETY: AVFrameRateRange getters have no preconditions.
        .map(|range| unsafe { (range.minFrameRate(), range.maxFrameRate()) })
        .collect();
    // SAFETY: as above.
    let min_frame_duration = ranges
        .iter()
        .next()
        .map(|r| unsafe { r.minFrameDuration() });
    Mode {
        width: u32::try_from(dimensions.width).unwrap_or(0),
        height: u32::try_from(dimensions.height).unwrap_or(0),
        delivered: fourcc(delivered),
        source: source.map_or_else(|| fourcc(delivered), stream_name),
        frame_rates,
        min_frame_duration,
        format,
    }
}

fn modes(device: &AVCaptureDevice) -> Vec<Mode> {
    // SAFETY: getter without preconditions.
    unsafe { device.formats() }.iter().map(mode).collect()
}

fn find(unique_id: &str) -> Option<Retained<AVCaptureDevice>> {
    // SAFETY: lookup by identifier; returns nil when absent.
    unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(unique_id)) }
}

fn video_media_type() -> &'static AVMediaType {
    // SAFETY: framework constant, initialized when AVFoundation loads.
    unsafe { AVMediaTypeVideo }.expect("AVFoundation defines AVMediaTypeVideo")
}

fn authorization() -> AVAuthorizationStatus {
    // SAFETY: AVMediaTypeVideo is a permitted argument.
    unsafe { AVCaptureDevice::authorizationStatusForMediaType(video_media_type()) }
}

const DENIED: &str = "macOS camera permission is denied for this process. Grant it to the app that launched touptek-mcp under System Settings → Privacy & Security → Camera.";

/// Camera access is per responsible app (terminal or MCP client). Without it,
/// AVFoundation silently delivers black frames, so refuse instead.
fn ensure_authorized() -> Result<()> {
    let status = authorization();
    if status == AVAuthorizationStatus::Authorized {
        return Ok(());
    }
    ensure!(status == AVAuthorizationStatus::NotDetermined, DENIED);
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |granted: Bool| {
        let _ = sender.send(granted.as_bool());
    });
    // SAFETY: valid media type; the block is retained by AVFoundation.
    unsafe {
        AVCaptureDevice::requestAccessForMediaType_completionHandler(video_media_type(), &handler)
    };
    match receiver.recv_timeout(PERMISSION_TIMEOUT) {
        Ok(true) => Ok(()),
        Ok(false) => bail!(DENIED),
        Err(_) => bail!("macOS camera permission prompt was not answered"),
    }
}

pub fn video_node(unique_id: &str) -> Option<VideoNode> {
    find(unique_id)?;
    let status = authorization();
    Some(VideoNode {
        path: unique_id.into(),
        capture: true,
        metadata: false,
        accessible: status == AVAuthorizationStatus::Authorized,
        error: if status == AVAuthorizationStatus::Authorized {
            None
        } else if status == AVAuthorizationStatus::NotDetermined {
            Some("Camera permission not yet requested; the first capture asks macOS".into())
        } else {
            Some(DENIED.into())
        },
    })
}

pub fn video_capabilities(unique_id: &str) -> Result<Value> {
    let device = find(unique_id).context("AVFoundation capture device not found")?;
    // SAFETY: getters without preconditions.
    let (name, model, active) = unsafe {
        (
            device.localizedName().to_string(),
            device.modelID().to_string(),
            mode(device.activeFormat()),
        )
    };
    let mut formats: BTreeMap<String, (Vec<String>, Vec<Value>)> = BTreeMap::new();
    for mode in modes(&device) {
        let (delivered, sizes) = formats.entry(mode.source.clone()).or_default();
        if !delivered.contains(&mode.delivered) {
            delivered.push(mode.delivered.clone());
        }
        let rates = mode
            .frame_rates
            .iter()
            .map(|(min, max)| json!({"min_fps":min,"max_fps":max}))
            .collect::<Vec<_>>();
        let size =
            json!({"type":"discrete","width":mode.width,"height":mode.height,"frame_rates":rates});
        if !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    let formats = formats
        .into_iter()
        .map(|(source, (delivered, sizes))| {
            json!({"fourcc":source,"delivered_as":delivered,
                "description":"Camera USB stream, delivered decoded by AVFoundation","sizes":sizes})
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"api":"avfoundation","unique_id":unique_id,"name":name,"model_id":model,
        "current_format":{"width":active.width,"height":active.height,
            "fourcc":active.source,"delivered_as":active.delivered},
        "formats":formats}),
    )
}

struct Captured {
    width: usize,
    height: usize,
    bgra: Vec<u8>,
    presentation: CMTime,
}

/// Copy a locked BGRA pixel buffer, removing row padding.
fn copy_frame(sample: &CMSampleBuffer) -> Result<Captured> {
    // SAFETY: the sample buffer is valid for the duration of the callback.
    let buffer = unsafe { sample.image_buffer() }.context("Sample has no image buffer")?;
    ensure!(
        CVPixelBufferGetPixelFormatType(&buffer) == kCVPixelFormatType_32BGRA,
        "AVFoundation delivered an unexpected pixel format"
    );
    // SAFETY: valid pixel buffer; unlocked below on every path.
    let status = unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) };
    ensure!(status == kCVReturnSuccess, "Lock pixel buffer: {status}");
    let copied = (|| {
        let base = CVPixelBufferGetBaseAddress(&buffer).cast::<u8>();
        let (width, height) = (
            CVPixelBufferGetWidth(&buffer),
            CVPixelBufferGetHeight(&buffer),
        );
        let stride = CVPixelBufferGetBytesPerRow(&buffer);
        let row = width.checked_mul(4).context("Frame too wide")?;
        ensure!(
            !base.is_null() && stride >= row,
            "Invalid pixel buffer layout"
        );
        ensure!(
            row.checked_mul(height)
                .is_some_and(|size| size <= 4 * MAX_FRAME),
            "Decoded frame exceeds memory limits"
        );
        let mut bgra = Vec::with_capacity(row * height);
        for y in 0..height {
            // SAFETY: the locked buffer holds `height` rows of `stride` bytes.
            bgra.extend_from_slice(unsafe { slice::from_raw_parts(base.add(y * stride), row) });
        }
        Ok(Captured {
            width,
            height,
            bgra,
            // SAFETY: as above.
            presentation: unsafe { sample.presentation_time_stamp() },
        })
    })();
    // SAFETY: balances the successful lock above.
    unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::ReadOnly) };
    copied
}

struct SinkIvars {
    skip: Mutex<u32>,
    sender: Mutex<Option<mpsc::SyncSender<Result<Captured>>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; FrameSink has no Drop.
    #[unsafe(super(NSObject))]
    #[name = "TouptekBridgeFrameSink"]
    #[ivars = SinkIvars]
    struct FrameSink;

    unsafe impl NSObjectProtocol for FrameSink {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for FrameSink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            self.receive(sample);
        }
    }
);

impl FrameSink {
    fn new(warmup_frames: u32, sender: mpsc::SyncSender<Result<Captured>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SinkIvars {
            skip: Mutex::new(warmup_frames),
            sender: Mutex::new(Some(sender)),
        });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
    /// Runs on the capture queue. Must not panic: unwinding into Objective-C aborts.
    fn receive(&self, sample: &CMSampleBuffer) {
        {
            let mut skip = self.ivars().skip.lock().unwrap_or_else(|e| e.into_inner());
            if *skip > 0 {
                *skip -= 1;
                return;
            }
        }
        let sender = self
            .ivars()
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(copy_frame(sample));
        }
    }
}

/// One capture session. Stops it and restores the device's previous format
/// on every path, including drop.
struct Session {
    device: Retained<AVCaptureDevice>,
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    // Kept alive while the output may still call into the delegate.
    _sink: Retained<FrameSink>,
    _queue: DispatchRetained<DispatchQueue>,
    previous: Retained<AVCaptureDeviceFormat>,
    previous_min_frame_duration: CMTime,
    configuring: bool,
    locked: bool,
    running: bool,
    format_changed: bool,
}

// SAFETY (all unsafe blocks in this impl): AVFoundation calls on objects this
// session owns, from the single hardware worker thread. Configuration is
// bracketed by begin/commitConfiguration and lock/unlockForConfiguration, both
// balanced by finish().
impl Session {
    fn new(device: Retained<AVCaptureDevice>, sink: Retained<FrameSink>) -> Result<Self> {
        let pixel_format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
        // SAFETY: CFString is toll-free bridged to NSString; the key is a static constant.
        let key: &NSString =
            unsafe { &*(kCVPixelBufferPixelFormatTypeKey as *const CFString).cast() };
        let value: &AnyObject = &pixel_format;
        let settings = NSDictionary::from_slices(&[key], &[value]);
        let queue = DispatchQueue::new("touptek-bridge.capture", None);
        // SAFETY: see impl comment; the delegate and queue outlive the output's use of them.
        let (session, output, previous, previous_min_frame_duration) = unsafe {
            let session = AVCaptureSession::new();
            let output = AVCaptureVideoDataOutput::new();
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*sink)),
                Some(&queue),
            );
            (
                session,
                output,
                device.activeFormat(),
                device.activeVideoMinFrameDuration(),
            )
        };
        Ok(Self {
            device,
            session,
            output,
            _sink: sink,
            _queue: queue,
            previous,
            previous_min_frame_duration,
            configuring: false,
            locked: false,
            running: false,
            format_changed: false,
        })
    }
    fn lock(&mut self) -> Result<()> {
        // SAFETY: see impl comment.
        unsafe { self.device.lockForConfiguration() }
            .map_err(|e| anyhow!("Lock capture device: {}", e.localizedDescription()))?;
        self.locked = true;
        Ok(())
    }
    fn unlock(&mut self) {
        if self.locked {
            // SAFETY: matches the successful lock.
            unsafe { self.device.unlockForConfiguration() };
            self.locked = false;
        }
    }
    /// Attach the device and start streaming in `mode`. The format must be
    /// set after the output is attached, with the lock held through
    /// startRunning, or the session reverts to its 1080p preset.
    fn start(&mut self, mode: &Mode) -> Result<()> {
        // SAFETY: see impl comment.
        let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&self.device) }
            .map_err(|e| anyhow!("Open capture device: {}", e.localizedDescription()))?;
        // SAFETY: see impl comment.
        unsafe { self.session.beginConfiguration() };
        self.configuring = true;
        // SAFETY: see impl comment.
        unsafe {
            ensure!(
                self.session.canAddInput(&input),
                "Capture device is busy or unavailable"
            );
            self.session.addInput(&input);
            ensure!(
                self.session.canAddOutput(&self.output),
                "Cannot attach video output"
            );
            self.session.addOutput(&self.output);
        }
        self.lock()?;
        self.format_changed = true;
        // SAFETY: see impl comment; the device is locked for configuration.
        unsafe {
            self.device.setActiveFormat(&mode.format);
            if let Some(duration) = mode.min_frame_duration {
                self.device.setActiveVideoMinFrameDuration(duration);
            }
            self.session.commitConfiguration();
        }
        self.configuring = false;
        // SAFETY: see impl comment.
        unsafe { self.session.startRunning() };
        self.running = true;
        self.unlock();
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        if self.configuring {
            // SAFETY: balances beginConfiguration.
            unsafe { self.session.commitConfiguration() };
            self.configuring = false;
        }
        self.unlock();
        if self.running {
            // SAFETY: see impl comment.
            unsafe { self.session.stopRunning() };
            self.running = false;
        }
        // SAFETY: see impl comment.
        unsafe { self.output.setSampleBufferDelegate_queue(None, None) };
        if self.format_changed {
            self.lock()?;
            // SAFETY: see impl comment; the device is locked for configuration.
            unsafe {
                self.device.setActiveFormat(&self.previous);
                self.device
                    .setActiveVideoMinFrameDuration(self.previous_min_frame_duration);
            }
            self.unlock();
            // SAFETY: see impl comment.
            let active = unsafe { self.device.activeFormat() };
            ensure!(
                active.isEqual(Some(&self.previous)),
                "AVFoundation did not restore the previous capture format"
            );
            self.format_changed = false;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("Capture session recovery failed: {error:#}");
        }
    }
}

fn encode(frame: &Captured) -> Result<Vec<u8>> {
    let width = u16::try_from(frame.width).context("Frame too wide for JPEG")?;
    let height = u16::try_from(frame.height).context("Frame too tall for JPEG")?;
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, JPEG_QUALITY)
        .encode(&frame.bgra, width, height, jpeg_encoder::ColorType::Bgra)
        .context("Encode JPEG")?;
    Ok(jpeg)
}

fn timestamp(time: CMTime) -> SourceTimestamp {
    let (seconds, microseconds) = if time.timescale > 0 {
        let scale = i64::from(time.timescale);
        (
            time.value.div_euclid(scale),
            time.value.rem_euclid(scale) * 1_000_000 / scale,
        )
    } else {
        (0, 0)
    };
    SourceTimestamp {
        clock: "cmtime_host",
        seconds,
        microseconds,
        flags: None,
    }
}

pub fn capture(unique_id: &str, options: &CaptureOptions) -> Result<Frame> {
    ensure_authorized()?;
    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
    let device = find(unique_id).context("AVFoundation capture device not found")?;
    let mode = modes(&device)
        .into_iter()
        .find(|m| m.source == "MJPG" && m.width == options.width && m.height == options.height)
        .context("Requested resolution is not an advertised discrete MJPEG mode")?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let mut session = Session::new(device, FrameSink::new(options.warmup_frames, sender))?;
    let captured = session.start(&mode).and_then(|()| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        receiver.recv_timeout(remaining).map_err(|_| {
            anyhow!("Capture timed out waiting for a frame; close other camera applications")
        })?
    });
    let restored = session.finish();
    drop(session);
    let captured = captured?;
    restored.context("Restore previous capture format")?;
    ensure!(
        (captured.width, captured.height) == (options.width as usize, options.height as usize),
        "AVFoundation delivered {}x{}; refusing silently resized capture",
        captured.width,
        captured.height
    );
    let jpeg = encode(&captured)?;
    ensure!(jpeg.len() <= MAX_FRAME, "Encoded frame exceeds 32 MiB");
    let (width, height) = jpeg_dimensions(&jpeg)?;
    Ok(Frame {
        width,
        height,
        pixel_format: "MJPG",
        bytes: jpeg.len(),
        sequence: None,
        timestamp: timestamp(captured.presentation),
        previous_format_restored: true,
        processing: PROCESSING,
        jpeg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_media::CMTimeFlags;
    #[test]
    fn stream_codecs_are_named_like_v4l2() {
        assert_eq!(stream_name(u32::from_be_bytes(*b"dmb1")), "MJPG");
        assert_eq!(stream_name(u32::from_be_bytes(*b"avc1")), "H264");
        assert_eq!(fourcc(u32::from_be_bytes(*b"420v")), "420v");
    }
    fn time(value: i64, timescale: i32) -> CMTime {
        CMTime {
            value,
            timescale,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        }
    }
    #[test]
    fn timestamps_split_without_float_rounding() {
        let stamp = timestamp(time(1_500_250, 1_000_000));
        assert_eq!((stamp.seconds, stamp.microseconds), (1, 500_250));
        assert_eq!(timestamp(time(5, 0)).seconds, 0);
    }
    #[test]
    fn encoded_frames_pass_structural_validation() {
        let frame = Captured {
            width: 16,
            height: 8,
            bgra: vec![128; 16 * 8 * 4],
            presentation: time(0, 1),
        };
        assert_eq!(jpeg_dimensions(&encode(&frame).unwrap()).unwrap(), (16, 8));
    }
}
