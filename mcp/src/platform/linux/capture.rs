//! Native V4L2 mmap capture. Camera JPEG bytes are never transformed.
use super::v4l2 as native;
use crate::capture::{
    CaptureOptions, Frame, MAX_FRAME, SourceTimestamp, jpeg_dimensions, validate_options,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    ffi::c_void,
    io, mem, ptr, slice,
    time::{Duration, Instant},
};
use v4l::{
    Device, Format, FourCC,
    frameinterval::FrameIntervalEnum,
    framesize::FrameSizeEnum,
    v4l_sys as sys, v4l2,
    video::{Capture, capture::Parameters},
};

const MAX_MAPPED: usize = 128 * 1024 * 1024;
pub const PROCESSING: &str = "none; original JPEG bytes from the microscope's MJPEG stream";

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
                        sequence: Some(buffer.sequence),
                        timestamp: SourceTimestamp {
                            clock: "v4l2",
                            seconds: buffer.timestamp.tv_sec,
                            microseconds: buffer.timestamp.tv_usec,
                            flags: Some(buffer.flags & sys::V4L2_BUF_FLAG_TIMESTAMP_MASK),
                        },
                        previous_format_restored: false,
                        processing: PROCESSING,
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

/// Advertised formats, sizes and frame intervals of a V4L2 capture node.
pub fn video_capabilities(dev: &Device) -> Result<Value> {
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
    Ok(
        json!({"api":"v4l2","driver":caps.driver,"card":caps.card,"bus":caps.bus,
        "current_format":{"width":current.width,"height":current.height,"fourcc":current.fourcc.to_string(),
            "interval_numerator":params.interval.numerator,"interval_denominator":params.interval.denominator},
        "formats":formats}),
    )
}
