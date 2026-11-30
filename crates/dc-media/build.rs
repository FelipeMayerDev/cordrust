//! Links libvpx for the VP8 decoder (src/decode/vp8.rs). `VPX_LIB_DIR` names a folder with a static `libvpx.a` built
//! for the target (the Windows cross-build: ~/.cache/gravecord-fockytv/bin/build-libvpx.sh makes one); without it, the
//! system's libvpx, through pkg-config.
fn main() {
    println!("cargo:rerun-if-env-changed=VPX_LIB_DIR");
    if let Ok(dir) = std::env::var("VPX_LIB_DIR") {
        println!("cargo:rustc-link-search=native={dir}");
        println!("cargo:rustc-link-lib=static=vpx");
    } else if let Err(error) = pkg_config::probe_library("vpx") {
        panic!("libvpx not found ({error}): install it, or set VPX_LIB_DIR to a folder with a static libvpx.a");
    }
}
