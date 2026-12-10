//! This Mac's clipboard through AppKit (pbpaste cannot tell a concealed copy
//! from any other). Hand-written bindings like video/vt.rs: each objc_msgSend
//! is called through its exact function type, as arm64 requires.

use std::ffi::{CStr, c_char, c_void};

type Id = *mut c_void;
type Sel = *const c_void;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypeString: Id;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// What a password manager marks its copies with (nspasteboard.org); this
/// Mac clears them after a while, the host would keep them.
const CONCEALED: &CStr = c"org.nspasteboard.ConcealedType";

/// The most text one clipboard or paste message carries (the agent reads up
/// to 1 MiB) and the most a Moonlight host is made to type in one go.
pub const MAX_TEXT: usize = 512 << 10;

pub struct Clip {
    pub count: isize,
    pub concealed: bool,
    /// Not read when concealed.
    pub text: Option<Vec<u8>>,
}

unsafe fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn msg<F>() -> F {
    // Every F used below is an `unsafe extern "C" fn` pointer.
    unsafe { std::mem::transmute_copy(&(objc_msgSend as unsafe extern "C" fn())) }
}

unsafe fn id(obj: Id, name: &CStr) -> Id {
    unsafe { msg::<unsafe extern "C" fn(Id, Sel) -> Id>()(obj, sel(name)) }
}

unsafe fn nsstring(s: &CStr) -> Id {
    let f = unsafe { msg::<unsafe extern "C" fn(Id, Sel, *const c_char) -> Id>() };
    unsafe { f(objc_getClass(c"NSString".as_ptr()), sel(c"stringWithUTF8String:"), s.as_ptr()) }
}

unsafe fn count_of(pb: Id) -> isize {
    unsafe { msg::<unsafe extern "C" fn(Id, Sel) -> isize>()(pb, sel(c"changeCount")) }
}

unsafe fn general() -> Id {
    unsafe { id(objc_getClass(c"NSPasteboard".as_ptr()), c"generalPasteboard") }
}

/// Runs `f` inside an autorelease pool (nothing here runs one for us).
fn pooled<T>(f: impl FnOnce() -> T) -> T {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let out = f();
    unsafe { objc_autoreleasePoolPop(pool) };
    out
}

/// `pb`'s change count, whether it is concealed, and its text otherwise.
unsafe fn read_from(pb: Id) -> Clip {
    unsafe {
        let count = count_of(pb);
        let types = id(pb, c"types");
        let contains = msg::<unsafe extern "C" fn(Id, Sel, Id) -> u8>();
        let concealed = !types.is_null() && contains(types, sel(c"containsObject:"), nsstring(CONCEALED)) != 0;
        let mut text = None;
        if !concealed {
            let s = msg::<unsafe extern "C" fn(Id, Sel, Id) -> Id>()(pb, sel(c"stringForType:"), NSPasteboardTypeString);
            let utf8 = if s.is_null() { std::ptr::null() } else { id(s, c"UTF8String") as *const c_char };
            if !utf8.is_null() {
                let b = CStr::from_ptr(utf8).to_bytes();
                text = (!b.is_empty()).then(|| b.to_vec());
            }
        }
        Clip { count, concealed, text }
    }
}

/// The change count alone (reads no content).
pub fn change_count() -> Option<isize> {
    pooled(|| unsafe {
        let pb = general();
        (!pb.is_null()).then(|| count_of(pb))
    })
}

pub fn read() -> Option<Clip> {
    pooled(|| unsafe {
        let pb = general();
        (!pb.is_null()).then(|| read_from(pb))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pasteboard of its own, never the user's clipboard.
    #[test]
    fn reads_text_and_keeps_concealed_unread() {
        pooled(|| unsafe {
            let pb = id(objc_getClass(c"NSPasteboard".as_ptr()), c"pasteboardWithUniqueName");
            if pb.is_null() {
                eprintln!("no pasteboard server: skipped");
                return;
            }
            let set = msg::<unsafe extern "C" fn(Id, Sel, Id, Id) -> u8>();
            let clear = || msg::<unsafe extern "C" fn(Id, Sel) -> isize>()(pb, sel(c"clearContents"));
            clear();
            set(pb, sel(c"setString:forType:"), nsstring(c"zażółć"), NSPasteboardTypeString);
            let c = read_from(pb);
            assert_eq!((c.concealed, c.text.as_deref()), (false, Some("zażółć".as_bytes())));
            clear();
            set(pb, sel(c"setString:forType:"), nsstring(c"not a secret"), NSPasteboardTypeString);
            set(pb, sel(c"setString:forType:"), nsstring(c""), nsstring(CONCEALED));
            let d = read_from(pb);
            assert!(d.concealed && d.text.is_none() && d.count != c.count);
            id(pb, c"releaseGlobally");
        });
    }
}
