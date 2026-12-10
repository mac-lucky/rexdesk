//! Hand-written bindings for the parts of moonlight-common-c's Limelight.h
//! rexdesk uses (vendor/moonlight-common-c/src/Limelight.h). Layouts must match
//! the header exactly; the size tests below catch a drifted struct.

#![allow(non_camel_case_types, non_snake_case, dead_code, clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_int, c_short, c_uint, c_void};

pub const STREAM_CFG_LOCAL: c_int = 0;
pub const STREAM_CFG_REMOTE: c_int = 1;
pub const STREAM_CFG_AUTO: c_int = 2;

pub const COLORSPACE_REC_709: c_int = 1;
pub const COLOR_RANGE_LIMITED: c_int = 0;
pub const ENCFLG_ALL: c_int = -1; // 0xFFFFFFFF

pub const AUDIO_CONFIGURATION_STEREO: c_int = (0x3 << 16) | (2 << 8) | 0xCA;

pub const VIDEO_FORMAT_H264: c_int = 0x0000_0001;
pub const VIDEO_FORMAT_H265: c_int = 0x0000_0100;
pub const VIDEO_FORMAT_MASK_H264: c_int = 0x0000_000F;
pub const VIDEO_FORMAT_MASK_H265: c_int = 0x0000_0F00;

pub const SCM_H264: c_int = 0x0000_0001;

pub const CAPABILITY_PULL_RENDERER: c_int = 0x20;

pub const DR_OK: c_int = 0;
pub const DR_NEED_IDR: c_int = -1;

pub const FRAME_TYPE_IDR: c_int = 1;

pub const BUTTON_ACTION_PRESS: c_char = 0x07;
pub const BUTTON_ACTION_RELEASE: c_char = 0x08;
pub const BUTTON_LEFT: c_int = 1;
pub const BUTTON_MIDDLE: c_int = 2;
pub const BUTTON_RIGHT: c_int = 3;

pub const KEY_ACTION_DOWN: c_char = 0x03;
pub const KEY_ACTION_UP: c_char = 0x04;
pub const MODIFIER_EXTENDED: c_char = 0x10;

pub const ML_ERROR_GRACEFUL_TERMINATION: c_int = 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct STREAM_CONFIGURATION {
    pub width: c_int,
    pub height: c_int,
    pub fps: c_int,
    pub bitrate: c_int,
    pub packetSize: c_int,
    pub streamingRemotely: c_int,
    pub audioConfiguration: c_int,
    pub supportedVideoFormats: c_int,
    pub clientRefreshRateX100: c_int,
    pub colorSpace: c_int,
    pub colorRange: c_int,
    pub encryptionFlags: c_int,
    pub remoteInputAesKey: [c_char; 16],
    pub remoteInputAesIv: [c_char; 16],
}

#[repr(C)]
pub struct LENTRY {
    pub next: *mut LENTRY,
    pub data: *mut c_char,
    pub length: c_int,
    pub bufferType: c_int,
}

#[repr(C)]
pub struct DECODE_UNIT {
    pub frameNumber: c_int,
    pub frameType: c_int,
    pub frameHostProcessingLatency: u16,
    pub receiveTimeUs: u64,
    pub enqueueTimeUs: u64,
    pub presentationTimeUs: u64,
    pub rtpTimestamp: u32,
    pub fullLength: c_int,
    pub bufferList: *mut LENTRY,
    pub hdrActive: bool,
    pub colorspace: u8,
}

pub type DecoderRendererSetup = Option<extern "C" fn(c_int, c_int, c_int, c_int, *mut c_void, c_int) -> c_int>;
pub type VoidFn = Option<extern "C" fn()>;
pub type DecoderRendererSubmitDecodeUnit = Option<extern "C" fn(*mut DECODE_UNIT) -> c_int>;

#[repr(C)]
pub struct DECODER_RENDERER_CALLBACKS {
    pub setup: DecoderRendererSetup,
    pub start: VoidFn,
    pub stop: VoidFn,
    pub cleanup: VoidFn,
    pub submitDecodeUnit: DecoderRendererSubmitDecodeUnit,
    pub capabilities: c_int,
}

#[repr(C)]
pub struct CONNECTION_LISTENER_CALLBACKS {
    pub stageStarting: Option<extern "C" fn(c_int)>,
    pub stageComplete: Option<extern "C" fn(c_int)>,
    pub stageFailed: Option<extern "C" fn(c_int, c_int)>,
    pub connectionStarted: VoidFn,
    pub connectionTerminated: Option<extern "C" fn(c_int)>,
    /// C-variadic: only `rexdesk_log_shim` from csrc/shim.c fits here.
    pub logMessage: Option<unsafe extern "C" fn(*const c_char, ...)>,
    pub rumble: *const c_void,
    pub connectionStatusUpdate: Option<extern "C" fn(c_int)>,
    pub setHdrMode: *const c_void,
    pub rumbleTriggers: *const c_void,
    pub setMotionEventState: *const c_void,
    pub setControllerLED: *const c_void,
    pub setAdaptiveTriggers: *const c_void,
}

#[repr(C)]
pub struct SERVER_INFORMATION {
    pub address: *const c_char,
    pub serverInfoAppVersion: *const c_char,
    pub serverInfoGfeVersion: *const c_char,
    pub rtspSessionUrl: *const c_char,
    pub serverCodecModeSupport: c_int,
}

pub type VIDEO_FRAME_HANDLE = *mut c_void;

unsafe extern "C" {
    pub fn rexdesk_log_shim(fmt: *const c_char, ...);

    pub fn LiInitializeStreamConfiguration(cfg: *mut STREAM_CONFIGURATION);
    pub fn LiInitializeVideoCallbacks(cb: *mut DECODER_RENDERER_CALLBACKS);
    pub fn LiInitializeConnectionCallbacks(cb: *mut CONNECTION_LISTENER_CALLBACKS);
    pub fn LiInitializeServerInformation(si: *mut SERVER_INFORMATION);
    pub fn LiGetLaunchUrlQueryParameters() -> *const c_char;
    pub fn LiGetStageName(stage: c_int) -> *const c_char;

    pub fn LiStartConnection(
        server: *mut SERVER_INFORMATION,
        config: *mut STREAM_CONFIGURATION,
        cl: *mut CONNECTION_LISTENER_CALLBACKS,
        dr: *mut DECODER_RENDERER_CALLBACKS,
        ar: *mut c_void,
        render_ctx: *mut c_void,
        dr_flags: c_int,
        audio_ctx: *mut c_void,
        ar_flags: c_int,
    ) -> c_int;
    pub fn LiStopConnection();
    pub fn LiInterruptConnection();

    pub fn LiWaitForNextVideoFrame(handle: *mut VIDEO_FRAME_HANDLE, du: *mut *mut DECODE_UNIT) -> bool;
    pub fn LiWakeWaitForVideoFrame();
    pub fn LiCompleteVideoFrame(handle: VIDEO_FRAME_HANDLE, status: c_int);
    pub fn LiRequestIdrFrame();

    pub fn LiSendMousePositionEvent(x: c_short, y: c_short, ref_w: c_short, ref_h: c_short) -> c_int;
    pub fn LiSendMouseButtonEvent(action: c_char, button: c_int) -> c_int;
    pub fn LiSendHighResScrollEvent(amount: c_short) -> c_int;
    pub fn LiSendHighResHScrollEvent(amount: c_short) -> c_int;
    pub fn LiSendKeyboardEvent(key: c_short, action: c_char, modifiers: c_char) -> c_int;
    pub fn LiSendUtf8TextEvent(text: *const c_char, len: c_uint) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn layouts_match_limelight_h() {
        // 12 ints + 2 x 16 bytes.
        assert_eq!(size_of::<STREAM_CONFIGURATION>(), 80);
        // next, data, length, bufferType.
        assert_eq!(size_of::<LENTRY>(), 24);
        // int, int, u16 (+pad), 3 x u64, u32, int, ptr, bool, u8 (+pad).
        assert_eq!(size_of::<DECODE_UNIT>(), 64);
        assert_eq!(size_of::<DECODER_RENDERER_CALLBACKS>(), 48);
        assert_eq!(size_of::<CONNECTION_LISTENER_CALLBACKS>(), 13 * 8);
        assert_eq!(size_of::<SERVER_INFORMATION>(), 40);
    }

    #[test]
    fn library_links_and_reports_launch_params() {
        let p = unsafe { std::ffi::CStr::from_ptr(LiGetLaunchUrlQueryParameters()) };
        assert_eq!(p.to_str().unwrap(), "&corever=1");
    }
}
