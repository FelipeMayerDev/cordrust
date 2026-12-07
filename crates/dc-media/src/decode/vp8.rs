//! VP8 decoding with libvpx, for the FockyTV publishers whose Discord's WebRTC has no H.264 encoder and publishes VP8
//! instead (LiveKit has no backup codec for VP8, so the viewer has to take it). The handful of `vpx_codec_*` calls are
//! declared here by hand; build.rs says where libvpx comes from.
#![allow(unsafe_code)]

use crate::{Error, Layout, Picture, Result, picture::pack_plane};
use std::ffi::{c_char, c_int, c_long, c_uint, c_void};
use std::ptr;

/// `vpx_codec_ctx_t`.
#[repr(C)]
struct Context {
    name: *const c_char,
    iface: *const c_void,
    err: c_int,
    err_detail: *const c_char,
    init_flags: c_long,
    config: *const c_void,
    private: *mut c_void,
}

/// `vpx_codec_dec_cfg_t`.
#[repr(C)]
struct Config {
    threads: c_uint,
    width: c_uint,
    height: c_uint,
}

/// The head of `vpx_image_t`, as far as the planes' strides; nothing after them is read.
#[repr(C)]
struct Image {
    format: c_int,
    color_space: c_int,
    range: c_int,
    width: c_uint,
    height: c_uint,
    bit_depth: c_uint,
    display_width: c_uint,
    display_height: c_uint,
    render_width: c_uint,
    render_height: c_uint,
    x_chroma_shift: c_uint,
    y_chroma_shift: c_uint,
    planes: [*const u8; 4],
    stride: [c_int; 4],
}

/// `VPX_DECODER_ABI_VERSION` of libvpx 1.x: 3 + `VPX_CODEC_ABI_VERSION` (4 + `VPX_IMAGE_ABI_VERSION`, 5). libvpx
/// refuses to start a decoder for another version, so a libvpx with other structures fails cleanly here.
const DECODER_ABI_VERSION: c_int = 12;
/// `VPX_IMG_FMT_I420`, the only format the VP8 decoder hands out.
const IMG_FMT_I420: c_int = 0x102;

unsafe extern "C" {
    fn vpx_codec_vp8_dx() -> *const c_void;
    fn vpx_codec_dec_init_ver(
        ctx: *mut Context,
        iface: *const c_void,
        cfg: *const Config,
        flags: c_long,
        ver: c_int,
    ) -> c_int;
    fn vpx_codec_decode(
        ctx: *mut Context,
        data: *const u8,
        data_sz: c_uint,
        user_priv: *mut c_void,
        deadline: c_long,
    ) -> c_int;
    fn vpx_codec_get_frame(ctx: *mut Context, iter: *mut *const c_void) -> *const Image;
    fn vpx_codec_destroy(ctx: *mut Context) -> c_int;
}

/// Whether the frame is a keyframe: bit 0 of the frame tag is 0 on one (RFC 6386, 9.1).
pub(super) fn is_keyframe(frame: &[u8]) -> bool {
    frame.first().is_some_and(|tag| tag & 1 == 0)
}

pub(super) struct Vp8 {
    /// Boxed so libvpx's context stays where it was initialised.
    context: Box<Context>,
}

impl Vp8 {
    pub(super) fn new() -> Result<Self> {
        let mut context = Box::new(Context {
            name: ptr::null(),
            iface: ptr::null(),
            err: 0,
            err_detail: ptr::null(),
            init_flags: 0,
            config: ptr::null(),
            private: ptr::null_mut(),
        });
        // Rows of macroblocks decode in parallel: a 1080p60 stream wants more than one core without assembly.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let config = Config {
            threads: threads as c_uint,
            width: 0,
            height: 0,
        };
        // SAFETY: `context` is a zeroed `vpx_codec_ctx_t` that outlives the decoder (it is destroyed in `drop`), and
        // `config` is only read during the call.
        let status = unsafe {
            vpx_codec_dec_init_ver(&mut *context, vpx_codec_vp8_dx(), &config, 0, DECODER_ABI_VERSION)
        };
        if status != 0 {
            return Err(Error::unavailable(format!(
                "libvpx's VP8 decoder could not start (error {status})"
            )));
        }
        Ok(Self { context })
    }

    /// One whole frame. VP8 has no reordering, so a frame gives its picture at once, or none for a frame that is not
    /// shown (an alt-ref).
    pub(super) fn decode(&mut self, frame: &[u8]) -> Result<Option<Picture>> {
        let size = c_uint::try_from(frame.len()).map_err(|_| Error::invalid("VP8 frame too large"))?;
        // SAFETY: the context is initialised, and libvpx only reads `size` bytes of `frame` during the call.
        let status = unsafe { vpx_codec_decode(&mut *self.context, frame.as_ptr(), size, ptr::null_mut(), 0) };
        if status != 0 {
            return Err(Error::failed(format!("libvpx: VP8 decode error {status}")));
        }
        let mut iter = ptr::null();
        // SAFETY: the image libvpx returns is valid until the next decode on this context, and is copied out before.
        let image = unsafe { vpx_codec_get_frame(&mut *self.context, &mut iter).as_ref() };
        image.map(picture).transpose()
    }
}

impl Drop for Vp8 {
    fn drop(&mut self) {
        // SAFETY: initialised in `new` and destroyed only here.
        unsafe { vpx_codec_destroy(&mut *self.context) };
    }
}

/// The image's displayed area as a tightly packed I420 picture, like openh264's.
fn picture(image: &Image) -> Result<Picture> {
    let (width, height) = (image.display_width as usize, image.display_height as usize);
    if image.format != IMG_FMT_I420
        || width == 0
        || height == 0
        || width.saturating_mul(height) > super::MAX_PICTURE_PIXELS
    {
        return Err(Error::failed("libvpx gave an unsupported picture"));
    }
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let mut data = Vec::with_capacity(
        Layout::I420
            .len(width as u32, height as u32)
            .ok_or_else(|| Error::failed("picture size overflows"))?,
    );
    for (plane, (row_bytes, rows)) in [(width, height), (chroma_width, chroma_height), (chroma_width, chroma_height)]
        .into_iter()
        .enumerate()
    {
        let stride = usize::try_from(image.stride[plane])
            .ok()
            .filter(|stride| *stride >= row_bytes && !image.planes[plane].is_null())
            .ok_or_else(|| Error::failed("libvpx gave a plane without a usable stride"))?;
        // SAFETY: libvpx's plane holds `rows` rows of `stride` bytes, the last of them at least `row_bytes` long.
        let source = unsafe { std::slice::from_raw_parts(image.planes[plane], stride * (rows - 1) + row_bytes) };
        pack_plane(&mut data, source, stride, row_bytes, rows)
            .ok_or_else(|| Error::failed("libvpx's planes are shorter than their strides say"))?;
    }
    Ok(Picture::from_bytes(
        width as u32,
        height as u32,
        Layout::I420,
        data,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frames of an IVF file: a 32-byte header, then each frame after a 12-byte header (size, timestamp).
    fn ivf_frames(ivf: &[u8]) -> Vec<&[u8]> {
        let mut frames = Vec::new();
        let mut at = 32;
        while at + 12 <= ivf.len() {
            let size = u32::from_le_bytes(ivf[at..at + 4].try_into().unwrap()) as usize;
            frames.push(&ivf[at + 12..at + 12 + size]);
            at += 12 + size;
        }
        frames
    }

    /// Four frames of a 97x49 gradient, made with `vpxenc --codec=vp8 --kf-max-dist=999`: a keyframe, then deltas.
    /// The odd size checks the chroma rounding.
    #[test]
    fn vp8_frames_decode_to_i420_pictures() {
        let frames = ivf_frames(include_bytes!("vp8-97x49.ivf"));
        assert_eq!(frames.len(), 4);
        assert!(is_keyframe(frames[0]) && !frames[1..].iter().any(|frame| is_keyframe(frame)));
        let mut decoder = super::super::Decoder::vp8().unwrap();
        assert_eq!(
            decoder.decode(frames[1]).unwrap_err(),
            super::super::DecodeError::NeedKeyframe
        );
        for frame in frames {
            let picture = decoder.decode(frame).unwrap().unwrap();
            assert_eq!((picture.width, picture.height, picture.layout), (97, 49, Layout::I420));
            let bytes = picture.cpu_bytes().unwrap();
            assert_eq!(bytes.len(), 97 * 49 + 2 * 49 * 25);
            // The gradient survives: luma rises along the first row.
            assert!(bytes[90] > bytes[2], "{:?}", &bytes[..97]);
        }
        assert!(!decoder.needs_keyframe());
        assert_eq!(
            decoder.decode(&[0x01, 0xff, 0xff]).unwrap_err(),
            super::super::DecodeError::Failed,
            "garbage is refused and a keyframe wanted"
        );
        assert!(decoder.needs_keyframe());
    }
}
