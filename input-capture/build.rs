fn main() {
    // libei capture (the desktop's InputCapture portal) only compiles on
    // non-macOS unix with the `libei` feature.
    let unix = cfg!(unix);
    let macos = cfg!(target_os = "macos");
    let libei = cfg!(feature = "libei");
    let libei = unix && !macos && libei;

    println!("cargo::rustc-check-cfg=cfg(libei)");
    if libei {
        println!("cargo::rustc-cfg=libei");
    }
}
