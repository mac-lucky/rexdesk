//! Builds the vendored moonlight-common-c (with enet and nanors) and the log
//! shim. OpenSSL headers come from openssl-sys (vendored), which also links
//! libcrypto.

use std::path::Path;

fn main() {
    let m = Path::new("vendor/moonlight-common-c");
    let mut b = cc::Build::new();
    for e in std::fs::read_dir(m.join("src")).expect("vendor/moonlight-common-c/src") {
        let p = e.expect("dir entry").path();
        if p.extension().is_some_and(|x| x == "c") {
            b.file(&p);
        }
    }
    for f in ["nanors/rs.c", "nanors/deps/obl/oblas_common.c", "nanors/deps/obl/oblas_lite.c"] {
        b.file(m.join(f));
    }
    for f in ["callbacks", "compress", "host", "list", "packet", "peer", "protocol", "unix"] {
        b.file(m.join(format!("enet/{f}.c")));
    }
    b.include(m.join("src"))
        .include(m.join("enet/include"))
        .include(m.join("nanors"))
        .include(m.join("nanors/deps"))
        .include(m.join("nanors/deps/obl"))
        .include(std::env::var("DEP_OPENSSL_INCLUDE").expect("openssl-sys exports its include dir"))
        .define("HAS_SOCKLEN_T", None)
        .define("NDEBUG", None)
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-sign-compare")
        .warnings(false)
        .file("csrc/shim.c");
    b.compile("moonlight_common_c");
    println!("cargo:rerun-if-changed=vendor/moonlight-common-c");
    println!("cargo:rerun-if-changed=csrc/shim.c");
}
