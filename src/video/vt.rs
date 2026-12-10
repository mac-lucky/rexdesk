//! Hardware H.264 / HEVC decoding through VideoToolbox into BGRA pixel
//! buffers, and a vImage pass that turns one into the RGBA a Kitty `f=32`
//! image wants, straight into the shared memory the terminal reads.
//!
//! Hand-written bindings for the dozen calls used, instead of the objc2
//! framework crates: the surface is small and stable.

use super::annexb::{Codec, Kind, length_prefixed};
use crate::Result;
use std::ffi::c_void;
use std::ptr;

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CMFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *const c_void;
type CMSampleBufferRef = *const c_void;
type VTDecompressionSessionRef = *const c_void;
type CVPixelBufferRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct CMVideoDimensions {
    width: i32,
    height: i32,
}

type OutputCallback = extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CVPixelBufferRef, CMTime, CMTime);

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    callback: OutputCallback,
    refcon: *mut c_void,
}

#[repr(C)]
struct VImageBuffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryKeyCallBacks;
    static kCFBooleanTrue: CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFNumberCreate(alloc: CFAllocatorRef, the_type: isize, value: *const c_void) -> CFNumberRef;
    fn CFDictionaryCreate(
        alloc: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: isize,
        key_cb: *const CFDictionaryKeyCallBacks,
        value_cb: *const CFDictionaryKeyCallBacks,
    ) -> CFDictionaryRef;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        alloc: CFAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_len: i32,
        out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        alloc: CFAllocatorRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_len: i32,
        extensions: CFDictionaryRef,
        out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetDimensions(desc: CMFormatDescriptionRef) -> CMVideoDimensions;
    fn CMBlockBufferCreateWithMemoryBlock(
        alloc: CFAllocatorRef,
        block: *mut c_void,
        len: usize,
        block_alloc: CFAllocatorRef,
        custom: *const c_void,
        offset: usize,
        data_len: usize,
        flags: u32,
        out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        alloc: CFAllocatorRef,
        data: CMBlockBufferRef,
        desc: CMFormatDescriptionRef,
        num_samples: isize,
        num_timing: isize,
        timing: *const c_void,
        num_sizes: isize,
        sizes: *const usize,
        out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;
    fn VTDecompressionSessionCreate(
        alloc: CFAllocatorRef,
        desc: CMFormatDescriptionRef,
        decoder_spec: CFDictionaryRef,
        image_attrs: CFDictionaryRef,
        callback: *const VTDecompressionOutputCallbackRecord,
        out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample: CMSampleBufferRef,
        flags: u32,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(session: VTDecompressionSessionRef) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    fn VTDecompressionSessionCanAcceptFormatDescription(session: VTDecompressionSessionRef, desc: CMFormatDescriptionRef) -> u8;
    fn VTSessionSetProperty(session: VTDecompressionSessionRef, key: CFStringRef, value: CFTypeRef) -> OSStatus;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferWidthKey: CFStringRef;
    static kCVPixelBufferHeightKey: CFStringRef;
    fn CVPixelBufferLockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: CVPixelBufferRef, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pb: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetWidth(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pb: CVPixelBufferRef) -> usize;
    fn CVPixelBufferCreate(
        alloc: CFAllocatorRef,
        width: usize,
        height: usize,
        format: u32,
        attrs: CFDictionaryRef,
        out: *mut CVPixelBufferRef,
    ) -> i32;
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImagePermuteChannels_ARGB8888(src: *const VImageBuffer, dest: *const VImageBuffer, map: *const u8, flags: u32) -> isize;
    fn vImageScale_ARGB8888(src: *const VImageBuffer, dest: *const VImageBuffer, temp: *mut c_void, flags: u32) -> isize;
}

const K_CF_NUMBER_SINT32: isize = 3;
const PIXEL_FORMAT_BGRA: i32 = 0x4247_5241; // 'BGRA'
const LOCK_READ_ONLY: u64 = 1;

/// Owns one CoreFoundation reference.
struct Cf(CFTypeRef);

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn check(status: OSStatus, what: &str) -> Result<()> {
    if status == 0 { Ok(()) } else { Err(format!("{what} failed: OSStatus {status}").into()) }
}

/// A decoded picture: a retained BGRA pixel buffer.
pub struct Frame(CVPixelBufferRef);

// CVPixelBuffer retain/release and read-only access are thread safe.
unsafe impl Send for Frame {}

impl Frame {
    /// A frame from tightly packed BGRA pixels (`width * height * 4` bytes),
    /// for hosts that send raw frames instead of video; scaled to `out` when given.
    pub fn from_bgra(width: usize, height: usize, bgra: &[u8], out: Option<(usize, usize)>) -> Result<Frame> {
        let len = width.checked_mul(height).and_then(|n| n.checked_mul(4));
        if width == 0 || height == 0 || len != Some(bgra.len()) {
            return Err("raw frame size does not match its dimensions".into());
        }
        let (ow, oh) = out.filter(|&(w, h)| w > 0 && h > 0).unwrap_or((width, height));
        let mut pb: CVPixelBufferRef = ptr::null();
        let st = unsafe { CVPixelBufferCreate(ptr::null(), ow, oh, PIXEL_FORMAT_BGRA as u32, ptr::null(), &mut pb) };
        if st != 0 || pb.is_null() {
            return Err(format!("CVPixelBufferCreate failed: {st}").into());
        }
        let frame = Frame(pb);
        unsafe {
            if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
                return Err("can't lock the pixel buffer".into());
            }
            let base = CVPixelBufferGetBaseAddress(pb).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRow(pb);
            let err = if (ow, oh) == (width, height) {
                for row in 0..height {
                    ptr::copy_nonoverlapping(bgra.as_ptr().add(row * width * 4), base.add(row * stride), width * 4);
                }
                0
            } else {
                let src = VImageBuffer { data: bgra.as_ptr().cast_mut().cast(), height, width, row_bytes: width * 4 };
                let dst = VImageBuffer { data: base.cast(), height: oh, width: ow, row_bytes: stride };
                vImageScale_ARGB8888(&src, &dst, ptr::null_mut(), 0)
            };
            CVPixelBufferUnlockBaseAddress(pb, 0);
            if err != 0 {
                return Err(format!("vImage scale failed: {err}").into());
            }
        }
        Ok(frame)
    }

    pub fn width(&self) -> usize {
        unsafe { CVPixelBufferGetWidth(self.0) }
    }

    pub fn height(&self) -> usize {
        unsafe { CVPixelBufferGetHeight(self.0) }
    }

    /// Writes the picture as tightly packed RGBA into `dst`
    /// (`width * height * 4` bytes).
    pub fn copy_rgba(&self, dst: &mut [u8]) -> Result<()> {
        let (w, h) = (self.width(), self.height());
        if dst.len() < w * h * 4 {
            return Err("destination too small for the frame".into());
        }
        unsafe {
            if CVPixelBufferLockBaseAddress(self.0, LOCK_READ_ONLY) != 0 {
                return Err("can't lock the pixel buffer".into());
            }
            let src = VImageBuffer {
                data: CVPixelBufferGetBaseAddress(self.0),
                height: h,
                width: w,
                row_bytes: CVPixelBufferGetBytesPerRow(self.0),
            };
            let out = VImageBuffer { data: dst.as_mut_ptr().cast(), height: h, width: w, row_bytes: w * 4 };
            let map = [2u8, 1, 0, 3];
            let err = vImagePermuteChannels_ARGB8888(&src, &out, map.as_ptr(), 0);
            CVPixelBufferUnlockBaseAddress(self.0, LOCK_READ_ONLY);
            if err != 0 {
                return Err(format!("vImage permute failed: {err}").into());
            }
        }
        Ok(())
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// What the output callback saw for one sample. A failure reported only here
/// (DecodeFrame itself returned 0) still loses the picture.
struct Out {
    frame: Option<Frame>,
    status: OSStatus,
}

extern "C" fn on_output(_: *mut c_void, slot: *mut c_void, status: OSStatus, _: u32, image: CVPixelBufferRef, _: CMTime, _: CMTime) {
    if slot.is_null() {
        return;
    }
    let out = unsafe { &mut *slot.cast::<Out>() };
    out.status = status;
    if status == 0 && !image.is_null() {
        unsafe { CFRetain(image) };
        out.frame = Some(Frame(image));
    }
}

/// Every unit given to the decoder carries one picture, so a sample that gave
/// none is a lost frame: an error, so the caller asks the host for a keyframe.
fn outcome(status: OSStatus, frame: Option<Frame>) -> Result<Frame> {
    if status != 0 {
        return Err(format!("decoding failed: OSStatus {status} (callback)").into());
    }
    frame.ok_or_else(|| "the decoder returned no picture".into())
}

/// One decoder per stream. Parameter sets in an access unit (re)build the
/// format description; the session is rebuilt only when VideoToolbox cannot
/// take the new one.
pub struct Decoder {
    codec: Codec,
    params: Vec<Vec<u8>>,
    desc: Option<Cf>,
    session: Option<Cf>,
    /// Scale in the decoder to this size (hardware), or keep the stream's.
    out_size: Option<(usize, usize)>,
}

// The session is used from one thread at a time.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(codec: Codec) -> Decoder {
        Decoder { codec, params: Vec::new(), desc: None, session: None, out_size: None }
    }

    pub fn stream_size(&self) -> Option<(usize, usize)> {
        let d = self.desc.as_ref()?;
        let dim = unsafe { CMVideoFormatDescriptionGetDimensions(d.0) };
        Some((dim.width as usize, dim.height as usize))
    }

    /// Output frames at `w` x `h` from now on (VideoToolbox scales them).
    pub fn set_output_size(&mut self, size: Option<(usize, usize)>) {
        if self.out_size != size {
            self.out_size = size;
            self.drop_session();
        }
    }

    fn drop_session(&mut self) {
        if let Some(s) = self.session.take() {
            unsafe {
                VTDecompressionSessionWaitForAsynchronousFrames(s.0);
                VTDecompressionSessionInvalidate(s.0);
            }
        }
    }

    fn update_params(&mut self, au: &[&[u8]]) -> Result<()> {
        let sets: Vec<Vec<u8>> =
            au.iter().filter(|n| matches!(self.codec.kind(n), Kind::Sps | Kind::Pps | Kind::Vps)).map(|n| n.to_vec()).collect();
        if sets.is_empty() || sets == self.params {
            return Ok(());
        }
        // VideoToolbox wants VPS, SPS, PPS in that order.
        let mut ordered = sets.clone();
        ordered.sort_by_key(|n| match self.codec.kind(n) {
            Kind::Vps => 0,
            Kind::Sps => 1,
            _ => 2,
        });
        let ptrs: Vec<*const u8> = ordered.iter().map(|s| s.as_ptr()).collect();
        let sizes: Vec<usize> = ordered.iter().map(|s| s.len()).collect();
        let mut desc: CMFormatDescriptionRef = ptr::null();
        let status = unsafe {
            match self.codec {
                Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut desc,
                ),
                Codec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    ptr::null(),
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    ptr::null(),
                    &mut desc,
                ),
            }
        };
        check(status, "creating the format description")?;
        let desc = Cf(desc);
        if let Some(s) = &self.session
            && unsafe { VTDecompressionSessionCanAcceptFormatDescription(s.0, desc.0) } == 0
        {
            self.drop_session();
        }
        self.desc = Some(desc);
        self.params = sets;
        Ok(())
    }

    fn ensure_session(&mut self) -> Result<()> {
        if self.session.is_some() {
            return Ok(());
        }
        let desc = self.desc.as_ref().ok_or("no parameter sets yet")?.0;
        unsafe {
            let num = |v: i32| Cf(CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32, (&v as *const i32).cast()));
            let mut keys = vec![kCVPixelBufferPixelFormatTypeKey];
            let mut vals = vec![num(PIXEL_FORMAT_BGRA)];
            if let Some((w, h)) = self.out_size {
                keys.push(kCVPixelBufferWidthKey);
                vals.push(num(w as i32));
                keys.push(kCVPixelBufferHeightKey);
                vals.push(num(h as i32));
            }
            let raw_vals: Vec<CFTypeRef> = vals.iter().map(|v| v.0).collect();
            let attrs = Cf(CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                raw_vals.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            ));
            let record = VTDecompressionOutputCallbackRecord { callback: on_output, refcon: ptr::null_mut() };
            let mut session: VTDecompressionSessionRef = ptr::null();
            check(VTDecompressionSessionCreate(ptr::null(), desc, ptr::null(), attrs.0, &record, &mut session), "creating the decoder")?;
            VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
            self.session = Some(Cf(session));
        }
        Ok(())
    }

    /// Decodes one access unit (Annex B NAL units without start codes).
    /// Returns None only while waiting for the first parameter sets or for a
    /// unit without slices; a unit that should have given a picture and did
    /// not is an error.
    pub fn decode(&mut self, au: &[&[u8]]) -> Result<Option<Frame>> {
        self.update_params(au)?;
        let sample = length_prefixed(self.codec, au);
        if sample.is_empty() || self.desc.is_none() {
            return Ok(None);
        }
        self.ensure_session()?;
        let session = self.session.as_ref().map(|s| s.0).ok_or("no decoder")?;
        let desc = self.desc.as_ref().map(|d| d.0).ok_or("no format")?;
        let mut out = Out { frame: None, status: 0 };
        unsafe {
            let mut block: CMBlockBufferRef = ptr::null();
            // kCFAllocatorNull: CoreMedia must not free `sample`, which outlives the
            // synchronous decode below.
            check(
                CMBlockBufferCreateWithMemoryBlock(
                    ptr::null(),
                    sample.as_ptr() as *mut c_void,
                    sample.len(),
                    kCFAllocatorNull,
                    ptr::null(),
                    0,
                    sample.len(),
                    0,
                    &mut block,
                ),
                "wrapping the sample",
            )?;
            let block = Cf(block);
            let mut buf: CMSampleBufferRef = ptr::null();
            let size = sample.len();
            check(CMSampleBufferCreateReady(ptr::null(), block.0, desc, 1, 0, ptr::null(), 1, &size, &mut buf), "creating the sample")?;
            let buf = Cf(buf);
            let mut info = 0u32;
            let status = VTDecompressionSessionDecodeFrame(session, buf.0, 0, (&mut out as *mut Out).cast(), &mut info);
            VTDecompressionSessionWaitForAsynchronousFrames(session);
            if status != 0 {
                // A broken session (e.g. after the display went to sleep) is rebuilt next time.
                self.drop_session();
                return Err(format!("decoding failed: OSStatus {status}").into());
            }
        }
        if out.status != 0 {
            // The callback alone can report a dead session (a decoder reset): rebuild it,
            // or every later keyframe would hit the same session. Errors wait for a
            // keyframe anyway, so the rebuild costs nothing extra.
            self.drop_session();
        }
        outcome(out.status, out.frame).map(Some)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.drop_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::annexb::{access_units, split};

    /// Encodes a short test pattern with ffmpeg (VideoToolbox encoder) and
    /// decodes it back. Skipped when ffmpeg is missing.
    fn roundtrip(codec: Codec, encoder: &str, ext: &str) {
        let dir = std::env::temp_dir().join(format!("rexdesk-vt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("t.{ext}"));
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-t",
                "1",
                "-c:v",
                encoder,
            ])
            .args(["-bf", "0", "-f", ext])
            .arg(&path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("ffmpeg unavailable, skipping");
            return;
        }
        let data = std::fs::read(&path).unwrap();
        let nals = split(&data);
        let aus = access_units(codec, &nals);
        assert!(aus.len() >= 25, "{} access units", aus.len());
        let mut dec = Decoder::new(codec);
        let mut frames = 0;
        let mut rgba = vec![0u8; 320 * 180 * 4];
        for au in &aus {
            if let Some(f) = dec.decode(au).unwrap() {
                assert_eq!((f.width(), f.height()), (320, 180));
                f.copy_rgba(&mut rgba).unwrap();
                frames += 1;
            }
        }
        assert_eq!(frames, aus.len());
        assert!(rgba.chunks(4).all(|p| p[3] == 255));
        // Scaled output.
        dec.set_output_size(Some((160, 90)));
        let f = dec.decode(&aus[0]).unwrap().unwrap();
        assert_eq!((f.width(), f.height()), (160, 90));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_bgra_frames_come_out_as_rgba() {
        // 2x2 BGRA: blue, green, red, white.
        let bgra = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        let f = Frame::from_bgra(2, 2, &bgra, None).unwrap();
        assert_eq!((f.width(), f.height()), (2, 2));
        let mut rgba = [0u8; 16];
        f.copy_rgba(&mut rgba).unwrap();
        assert_eq!(rgba, [0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255]);
        assert!(Frame::from_bgra(2, 2, &bgra[..12], None).is_err());
        assert!(Frame::from_bgra(0, 2, &[], None).is_err());
        assert!(Frame::from_bgra(usize::MAX, 2, &bgra, None).is_err());
        // Scaled: a 4x4 white frame to 2x2 stays white.
        let white = [255u8; 64];
        let s = Frame::from_bgra(4, 4, &white, Some((2, 2))).unwrap();
        assert_eq!((s.width(), s.height()), (2, 2));
        s.copy_rgba(&mut rgba).unwrap();
        assert!(rgba.iter().all(|&b| b == 255));
    }

    #[test]
    fn a_lost_picture_is_an_error() {
        assert!(outcome(0, None).is_err());
        assert!(outcome(-12909, None).is_err());
        // A failure the callback reports reaches decode()'s result.
        let t = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };
        let mut out = Out { frame: None, status: 0 };
        on_output(ptr::null_mut(), (&mut out as *mut Out).cast(), -12909, 0, ptr::null(), t, t);
        assert_eq!(out.status, -12909);
        assert!(out.frame.is_none());
        assert!(outcome(out.status, out.frame).is_err());
        // A null refcon must not be dereferenced.
        on_output(ptr::null_mut(), ptr::null_mut(), -12909, 0, ptr::null(), t, t);
    }

    #[test]
    fn decodes_h264() {
        roundtrip(Codec::H264, "h264_videotoolbox", "h264");
    }

    #[test]
    fn decodes_hevc() {
        roundtrip(Codec::Hevc, "hevc_videotoolbox", "hevc");
    }
}
