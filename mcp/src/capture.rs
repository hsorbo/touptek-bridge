//! Native V4L2 mmap capture for ToupTek devices. Camera JPEG bytes are never transformed.
use crate::native;
use anyhow::{Context, Result, bail, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::{
    ffi::c_void,
    io, mem, ptr, slice,
    time::{Duration, Instant},
};
use v4l::{
    Device, Format, FourCC,
    framesize::FrameSizeEnum,
    v4l_sys as sys, v4l2,
    video::{Capture, capture::Parameters},
};

const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_MAPPED: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureOptions {
    /// Exact advertised MJPEG source resolution. No scaling. Default 1920.
    pub width: u32,
    /// Default 1080.
    pub height: u32,
    /// Discard 0..10 startup frames. Default 4.
    pub warmup_frames: u32,
    /// Overall dequeue deadline, 100..30000ms. Default 10000.
    pub timeout_ms: u64,
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            warmup_frames: 4,
            timeout_ms: 10000,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Frame {
    #[serde(skip)]
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: &'static str,
    pub bytes: usize,
    pub sequence: u32,
    pub v4l2_timestamp_seconds: i64,
    pub v4l2_timestamp_microseconds: i64,
    pub v4l2_timestamp_flags: u32,
    pub previous_format_restored: bool,
}

pub fn validate_options(options: &CaptureOptions) -> Result<()> {
    ensure!(
        options.width > 0 && options.height > 0 && options.width <= 7680 && options.height <= 4320,
        "Specify an advertised source resolution"
    );
    ensure!(options.warmup_frames <= 10, "warmup_frames must be 0..10");
    ensure!(
        (100..=30000).contains(&options.timeout_ms),
        "timeout_ms must be 100..30000"
    );
    Ok(())
}

fn supported(dev: &Device, options: &CaptureOptions) -> Result<bool> {
    for entry in dev.enum_framesizes(FourCC::new(b"MJPG"))? {
        if let FrameSizeEnum::Discrete(size) = entry.size
            && size.width == options.width
            && size.height == options.height
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct RestoreFormat<'a> {
    dev: &'a Device,
    format: Format,
    params: Parameters,
    armed: bool,
}
impl RestoreFormat<'_> {
    fn restore(&mut self) -> Result<()> {
        if !self.armed {
            return Ok(());
        }
        let actual = self
            .dev
            .set_format(&self.format)
            .context("Restore previous capture format")?;
        ensure!(
            actual.width == self.format.width
                && actual.height == self.format.height
                && actual.fourcc == self.format.fourcc,
            "Driver did not restore previous capture format exactly"
        );
        let params = self
            .dev
            .set_params(&self.params)
            .context("Restore previous frame interval")?;
        ensure!(
            u64::from(params.interval.numerator) * u64::from(self.params.interval.denominator)
                == u64::from(self.params.interval.numerator)
                    * u64::from(params.interval.denominator),
            "Driver did not restore previous frame interval"
        );
        self.armed = false;
        Ok(())
    }
}
impl Drop for RestoreFormat<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Capture format recovery failed: {e:#}");
        }
    }
}

struct Mapping {
    pointer: *mut c_void,
    length: usize,
}
impl Mapping {
    fn unmap(&mut self) -> Result<()> {
        if self.pointer.is_null() {
            return Ok(());
        }
        // SAFETY: pointer/length are the exact live mapping returned by mmap.
        if unsafe { libc::munmap(self.pointer, self.length) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        self.pointer = ptr::null_mut();
        Ok(())
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        if let Err(e) = self.unmap() {
            eprintln!("munmap cleanup failed: {e:#}");
        }
    }
}

/// Owns only resources allocated on this request's descriptor. Never resets USB.
struct Stream<'a> {
    dev: &'a Device,
    mappings: Vec<Mapping>,
    allocated: bool,
    streaming: bool,
}
impl<'a> Stream<'a> {
    fn buffer(index: u32) -> sys::v4l2_buffer {
        // SAFETY: v4l2_buffer is a C UAPI struct valid with zero fields.
        let mut buffer: sys::v4l2_buffer = unsafe { mem::zeroed() };
        buffer.type_ = sys::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buffer.memory = sys::v4l2_memory_V4L2_MEMORY_MMAP;
        buffer.index = index;
        buffer
    }
    fn request(count: u32) -> sys::v4l2_requestbuffers {
        // SAFETY: v4l2_requestbuffers is valid with zero fields.
        let mut request: sys::v4l2_requestbuffers = unsafe { mem::zeroed() };
        request.type_ = sys::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_CAPTURE;
        request.memory = sys::v4l2_memory_V4L2_MEMORY_MMAP;
        request.count = count;
        request
    }
    fn open(dev: &'a Device) -> Result<Self> {
        let mut stream = Self {
            dev,
            mappings: Vec::new(),
            allocated: false,
            streaming: false,
        };
        let mut request = Self::request(4);
        // SAFETY: REQBUFS takes this initialized requestbuffers struct.
        unsafe { native::ioctl(dev, v4l2::vidioc::VIDIOC_REQBUFS, &mut request) }
            .context("Allocate capture buffers; close other capture applications if busy")?;
        stream.allocated = true;
        ensure!(
            (1..=8).contains(&request.count),
            "Driver returned unexpected buffer count {}",
            request.count
        );
        let mut mapped = 0usize;
        for index in 0..request.count {
            let mut buffer = Self::buffer(index);
            // SAFETY: QUERYBUF takes this exact UAPI struct, MMAP single-planar mode.
            unsafe { native::ioctl(dev, v4l2::vidioc::VIDIOC_QUERYBUF, &mut buffer) }?;
            let length = buffer.length as usize;
            ensure!(
                length > 0 && length <= MAX_FRAME && mapped + length <= MAX_MAPPED,
                "Capture buffer exceeds memory limits"
            );
            // SAFETY: QUERYBUF initialized m.offset for MMAP; fd remains live.
            let offset = unsafe { buffer.m.offset };
            // SAFETY: kernel supplies mmap offset/length; returned pointer is checked before use.
            let pointer = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    length,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    dev.handle().fd(),
                    i64::from(offset),
                )
            };
            ensure!(
                pointer != libc::MAP_FAILED,
                "mmap failed: {}",
                io::Error::last_os_error()
            );
            stream.mappings.push(Mapping { pointer, length });
            mapped += length;
            stream.queue(index)?;
        }
        let mut kind = sys::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_CAPTURE;
        // SAFETY: STREAMON takes an integer v4l2_buf_type.
        unsafe { native::ioctl(dev, v4l2::vidioc::VIDIOC_STREAMON, &mut kind) }
            .context("Start capture stream; device may be busy")?;
        stream.streaming = true;
        Ok(stream)
    }
    fn queue(&self, index: u32) -> Result<()> {
        let mut buffer = Self::buffer(index);
        // SAFETY: QBUF takes initialized single-planar MMAP buffer with an allocated index.
        unsafe { native::ioctl(self.dev, v4l2::vidioc::VIDIOC_QBUF, &mut buffer) }?;
        Ok(())
    }
    fn dequeue(&self, deadline: Instant) -> Result<sys::v4l2_buffer> {
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("Capture timed out")?;
            let mut poll = libc::pollfd {
                fd: self.dev.handle().fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            // SAFETY: poll points to one live pollfd; descriptor is owned by Device.
            let status = unsafe { libc::poll(&mut poll, 1, millis) };
            if status < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            ensure!(status != 0, "Capture timed out waiting for a frame");
            ensure!(
                poll.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0,
                "Capture device disconnected or stream failed (poll flags {:#x})",
                poll.revents
            );
            let mut buffer = Self::buffer(0);
            // SAFETY: DQBUF fills this exact single-planar MMAP UAPI struct.
            match unsafe { native::ioctl(self.dev, v4l2::vidioc::VIDIOC_DQBUF, &mut buffer) } {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Err(error.into()),
                Ok(()) => {}
            }
            ensure!(
                (buffer.index as usize) < self.mappings.len(),
                "Driver returned invalid buffer index"
            );
            ensure!(
                (buffer.bytesused as usize) <= self.mappings[buffer.index as usize].length,
                "Driver reported bytesused beyond mapped buffer"
            );
            return Ok(buffer);
        }
    }
    fn frame(&self, options: &CaptureOptions) -> Result<Frame> {
        let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
        let mut last_error = String::new();
        for index in 0..options.warmup_frames + 16 {
            let buffer = self.dequeue(deadline)?;
            if index < options.warmup_frames
                || buffer.flags & sys::V4L2_BUF_FLAG_ERROR != 0
                || buffer.bytesused == 0
            {
                self.queue(buffer.index)?;
                continue;
            }
            let mapping = &self.mappings[buffer.index as usize];
            // SAFETY: the dequeued buffer is CPU-owned until requeue, and bytesused
            // was checked against its live mapping. No reference survives this method.
            let data = unsafe {
                slice::from_raw_parts(mapping.pointer.cast::<u8>(), buffer.bytesused as usize)
            };
            match jpeg_dimensions(data) {
                Ok((width, height)) if width == options.width && height == options.height => {
                    return Ok(Frame {
                        jpeg: data.to_vec(),
                        width,
                        height,
                        pixel_format: "MJPG",
                        bytes: data.len(),
                        sequence: buffer.sequence,
                        v4l2_timestamp_seconds: buffer.timestamp.tv_sec,
                        v4l2_timestamp_microseconds: buffer.timestamp.tv_usec,
                        v4l2_timestamp_flags: buffer.flags & sys::V4L2_BUF_FLAG_TIMESTAMP_MASK,
                        previous_format_restored: false,
                    });
                }
                Ok(dimensions) => {
                    last_error =
                        format!("JPEG dimensions {dimensions:?} differ from negotiated resolution")
                }
                Err(error) => last_error = error.to_string(),
            }
            self.queue(buffer.index)?;
        }
        bail!("No complete matching JPEG after bounded startup frames: {last_error}")
    }
    fn cleanup(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        if self.streaming {
            let mut kind = sys::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_CAPTURE;
            // SAFETY: STREAMOFF takes this integer buffer type on our own fd.
            match unsafe { native::ioctl(self.dev, v4l2::vidioc::VIDIOC_STREAMOFF, &mut kind) } {
                Ok(()) => self.streaming = false,
                Err(error) => errors.push(format!("STREAMOFF: {error}")),
            }
        }
        for mut mapping in self.mappings.drain(..) {
            if let Err(e) = mapping.unmap() {
                errors.push(format!("munmap: {e:#}"));
            }
        }
        if self.allocated {
            let mut request = Self::request(0);
            // SAFETY: REQBUFS count=0 releases buffers on our descriptor, after unmapping.
            match unsafe { native::ioctl(self.dev, v4l2::vidioc::VIDIOC_REQBUFS, &mut request) } {
                Ok(()) => self.allocated = false,
                Err(error) => errors.push(format!("release buffers: {error}")),
            }
        }
        ensure!(
            errors.is_empty(),
            "Capture cleanup failed: {}",
            errors.join("; ")
        );
        Ok(())
    }
}
impl Drop for Stream<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("{error:#}");
        }
    }
}

pub fn capture(dev: &Device, options: &CaptureOptions) -> Result<Frame> {
    validate_options(options)?;
    ensure!(
        supported(dev, options)?,
        "Requested resolution is not an advertised discrete MJPEG mode"
    );
    let mut restore = RestoreFormat {
        dev,
        format: dev.format()?,
        params: dev.params()?,
        armed: false,
    };
    let actual = dev
        .set_format(&Format::new(
            options.width,
            options.height,
            FourCC::new(b"MJPG"),
        ))
        .context("Set MJPEG capture format; close other capture applications if busy")?;
    restore.armed = true;
    let operation = (|| -> Result<Frame> {
        ensure!(
            actual.width == options.width
                && actual.height == options.height
                && actual.fourcc == FourCC::new(b"MJPG"),
            "Driver substituted a different format; refusing silently resized capture"
        );
        ensure!(
            actual.size as usize <= MAX_FRAME,
            "Negotiated frame size exceeds 32 MiB"
        );
        let mut stream = Stream::open(dev)?;
        let frame = stream.frame(options);
        let cleanup = stream.cleanup();
        match (frame, cleanup) {
            (Ok(frame), Ok(())) => Ok(frame),
            (frame, cleanup) => bail!("Capture: {:?}; cleanup: {cleanup:?}", frame.as_ref().err()),
        }
    })();
    let cleanup = restore.restore();
    match (operation, cleanup) {
        (Ok(mut frame), Ok(())) => {
            frame.previous_format_restored = true;
            Ok(frame)
        }
        (operation, cleanup) => bail!(
            "Capture: {:?}; restore previous format: {cleanup:?}",
            operation.as_ref().err()
        ),
    }
}

/// Structural validation only, not a decoder. Does not alter the JPEG bytes.
pub fn jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    ensure!(
        bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]),
        "Incomplete JPEG (SOI/EOI missing)"
    );
    let mut pos = 2usize;
    while pos < bytes.len() - 2 {
        ensure!(bytes[pos] == 0xff, "Invalid JPEG marker");
        while pos < bytes.len() && bytes[pos] == 0xff {
            pos += 1;
        }
        let marker = *bytes.get(pos).context("Truncated JPEG marker")?;
        pos += 1;
        ensure!(
            marker != 0xda && marker != 0xd9,
            "JPEG has no frame header before scan/end"
        );
        if marker == 0x01 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        let length_bytes = bytes.get(pos..pos + 2).context("Truncated JPEG segment")?;
        let length = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        ensure!(
            length >= 2 && pos + length <= bytes.len(),
            "Invalid JPEG segment length"
        );
        if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
            ensure!(length >= 8, "Truncated JPEG frame header");
            let height = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
            ensure!(width > 0 && height > 0, "Invalid JPEG dimensions");
            return Ok((width, height));
        }
        pos += length;
    }
    bail!("JPEG frame header missing")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_options_before_io() {
        assert!(validate_options(&CaptureOptions::default()).is_ok());
        assert!(
            validate_options(&CaptureOptions {
                warmup_frames: 11,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_options(&CaptureOptions {
                timeout_ms: 0,
                ..Default::default()
            })
            .is_err()
        );
    }
    #[test]
    fn validates_jpeg_headers_without_image_processing() {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 4, 56, 7, 128, 1, 1, 0x11, 0, 0xff, 0xd9,
        ];
        assert_eq!(jpeg_dimensions(&jpeg).unwrap(), (1920, 1080));
        assert!(jpeg_dimensions(&jpeg[..jpeg.len() - 1]).is_err());
        assert!(jpeg_dimensions(&[0xff, 0xd8, 0xff, 0xe0, 0xff, 0xff, 0xff, 0xd9]).is_err());
        assert!(jpeg_dimensions(&[]).is_err());
    }
}
