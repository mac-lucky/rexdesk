//! GameStream (Moonlight protocol) client for Apollo and Sunshine hosts:
//! moonlight-common-c (vendored, C) streams; the HTTP(S) side, pairing and the
//! session around it are here.

pub mod cli;
pub mod ffi;
pub mod host;
pub mod http;
pub mod identity;
pub mod pair;
pub mod session;
pub mod xml;
