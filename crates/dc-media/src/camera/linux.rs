//! Linux camera capture through Video4Linux. Devices are queried without starting their streams.

use super::format::{letterbox, yuv_rgb};
use super::{CameraDevice, DeviceRef, NOT_FOUND, Target};
use crate::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use v4l::buffer::{Flags as BufferFlags, Type};
use v4l::capability::Flags as Capabilities;
use v4l::io::traits::CaptureStream;
use v4l::prelude::{Device, MmapStream};
use v4l::video::Capture;
use v4l::video::capture::Parameters;
use v4l::{Format, FourCC, Fraction};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

const FORMATS: [[u8; 4]; 3] = [*b"YUYV", *b"MJPG", *b"RGB3"];
const MAX_WIDTH: usize = 1920;
const MAX_HEIGHT: usize = 1080;
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn devices() -> Result<Vec<CameraDevice>> {
    Ok(capture_devices()?
        .into_iter()
        .map(|(index, name)| CameraDevice {
            id: format!("v4l2:{index}"),
            name,
        })
        .collect())
}

fn capture_devices() -> Result<Vec<(usize, String)>> {
    let entries = std::fs::read_dir("/dev")
        .map_err(|error| Error::unavailable(format!("Could not list cameras: {error}")))?;
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let filename = entry.file_name();
        let Some(index) = filename
            .to_str()
            .and_then(|name| name.strip_prefix("video"))
            .and_then(|index| index.parse::<usize>().ok())
        else {
            continue;
        };
        let Ok(device) = Device::with_path(entry.path()) else {
            continue;
        };
        let Ok(caps) = device.query_caps() else {
            continue;
        };
        if caps
            .capabilities
            .contains(Capabilities::VIDEO_CAPTURE | Capabilities::STREAMING)
            && device.enum_formats().is_ok_and(|formats| {
                formats
                    .iter()
                    .any(|format| FORMATS.contains(&format.fourcc.repr))
            })
        {
            devices.push((index, caps.card));
        }
    }
    devices.sort_unstable_by_key(|(index, _)| *index);
    Ok(devices)
}

pub(super) fn run(
    stop: &AtomicBool,
    device: Option<DeviceRef<'_>>,
    target: Target,
    opened: &mut impl FnMut(),
    frame: &mut impl FnMut(Vec<u8>) -> Result<()>,
) -> Result<()> {
    let index = match device {
        Some(DeviceRef::Video4Linux(index)) => index,
        Some(_) => return Err(NOT_FOUND.into()),
        None => capture_devices()?.first().ok_or(NOT_FOUND)?.0,
    };
    let device = Device::new(index).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => NOT_FOUND.into(),
        _ => Error::unavailable(format!("Could not open /dev/video{index}: {error}")),
    })?;
    let format = configure(&device, target)?;
    // Some cameras expose a fixed frame rate. The capture loop still limits delivery to the encoder's budget.
    let _ = device.set_params(&Parameters::new(Fraction::new(1, target.fps)));

    let mut stream =
        MmapStream::with_buffers(&device, Type::VideoCapture, 4).map_err(capture_error)?;
    stream.set_timeout(FRAME_TIMEOUT);
    let period = Duration::from_nanos(1_000_000_000 / u64::from(target.fps));
    let mut last_good = Instant::now();
    let mut next_frame = last_good;
    let mut started = false;
    while !stop.load(Ordering::Acquire) {
        let (bytes, metadata) = stream.next().map_err(capture_error)?;
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        if metadata.flags.contains(BufferFlags::ERROR) {
            if now.duration_since(last_good) >= FRAME_TIMEOUT {
                return Err(Error::failed("The camera stopped returning usable frames"));
            }
            continue;
        }
        if now < next_frame {
            continue;
        }
        let bytes = bytes
            .get(..metadata.bytesused as usize)
            .ok_or_else(|| Error::failed("Invalid camera frame length"))?;
        let rgba = rgba(bytes, &format, target)?;
        if !started {
            opened();
            started = true;
        }
        frame(rgba)?;
        last_good = now;
        next_frame = (next_frame + period).max(now);
    }
    Ok(())
}

fn capture_error(error: std::io::Error) -> Error {
    Error::unavailable(format!("Video4Linux camera capture: {error}"))
}

fn configure(device: &Device, target: Target) -> Result<Format> {
    let advertised = device.enum_formats().map_err(capture_error)?;
    let mut error = Error::unavailable("The camera has no supported video format");
    for fourcc in &FORMATS {
        if !advertised.iter().any(|mode| &mode.fourcc.repr == fourcc) {
            continue;
        }
        let request = Format::new(target.width as u32, target.height as u32, FourCC::new(fourcc));
        match device.set_format(&request) {
            Ok(format) if supported(&format) => return Ok(format),
            Ok(_) => {}
            Err(failure) => error = capture_error(failure),
        }
    }
    Err(error)
}

fn supported(format: &Format) -> bool {
    let (width, height) = (format.width as usize, format.height as usize);
    (1..=MAX_WIDTH).contains(&width)
        && (1..=MAX_HEIGHT).contains(&height)
        && FORMATS.contains(&format.fourcc.repr)
        && (&format.fourcc.repr != b"YUYV" || width.is_multiple_of(2))
}

fn rgba(bytes: &[u8], format: &Format, target: Target) -> Result<Vec<u8>> {
    let (width, height) = (format.width as usize, format.height as usize);
    let stride = format.stride as usize;
    match &format.fourcc.repr {
        b"YUYV" => {
            validate_rows(bytes, stride, width * 2, height)?;
            let hd = matches!(format.colorspace, v4l::format::Colorspace::Rec709);
            Ok(letterbox(width, height, target, |x, y| {
                let pair = y * stride + (x & !1) * 2;
                yuv_rgb(
                    bytes[y * stride + x * 2],
                    bytes[pair + 1],
                    bytes[pair + 3],
                    hd,
                )
            }))
        }
        b"RGB3" => {
            validate_rows(bytes, stride, width * 3, height)?;
            Ok(letterbox(width, height, target, |x, y| {
                let at = y * stride + x * 3;
                [bytes[at], bytes[at + 1], bytes[at + 2]]
            }))
        }
        b"MJPG" => jpeg_rgba(bytes, target),
        _ => Err(Error::failed("Invalid camera frame format")),
    }
}

fn validate_rows(bytes: &[u8], stride: usize, row: usize, height: usize) -> Result<()> {
    let needed = height
        .checked_sub(1)
        .and_then(|rows| stride.checked_mul(rows))
        .and_then(|n| n.checked_add(row));
    if row == 0 || stride < row || needed.is_none_or(|needed| bytes.len() < needed) {
        return Err(Error::failed("Camera frame does not match its row stride"));
    }
    Ok(())
}

fn jpeg_rgba(bytes: &[u8], target: Target) -> Result<Vec<u8>> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_WIDTH)
        .set_max_height(MAX_HEIGHT)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut jpeg = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    let rgb = jpeg
        .decode()
        .map_err(|error| Error::failed(format!("Invalid camera JPEG: {error}")))?;
    let info = jpeg
        .info()
        .ok_or_else(|| Error::failed("Camera JPEG has no dimensions"))?;
    let (width, height) = (usize::from(info.width), usize::from(info.height));
    validate_rows(&rgb, width * 3, width * 3, height)?;
    Ok(letterbox(width, height, target, |x, y| {
        let at = (y * width + x) * 3;
        [rgb[at], rgb[at + 1], rgb[at + 2]]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_yuyv_respects_stride_and_rejects_truncated_frames() {
        let mut format = Format::new(2, 2, FourCC::new(b"YUYV"));
        format.stride = 8;
        let bytes = [16, 128, 235, 128, 0, 0, 0, 0, 235, 128, 16, 128];
        let target = Target { width: 640, height: 480, fps: 30 };
        let picture = rgba(&bytes, &format, target).unwrap();
        let pixel = |x, y| {
            let at = (y * target.width + x) * 4;
            &picture[at..at + 4]
        };
        assert_eq!(pixel(80, 0), &[0, 0, 0, 255]);
        assert_eq!(pixel(559, 0), &[255, 255, 255, 255]);
        assert_eq!(pixel(80, 479), &[255, 255, 255, 255]);
        assert!(rgba(&bytes[..11], &format, target).is_err());
    }
}
