use shadow_rs::ShadowBuilder;

fn main() {
    ShadowBuilder::builder()
        .deny_const(Default::default())
        .build()
        .expect("shadow build");

    // This fork ships a single custom cfg: `libei_emulation`, the Linux
    // receiver's only emulation backend. It only applies on non-macOS unix.
    let unix = cfg!(unix);
    let macos = cfg!(target_os = "macos");
    let libei_emulation = cfg!(feature = "libei_emulation") && unix && !macos;

    println!("cargo::rustc-check-cfg=cfg(libei_emulation)");
    if libei_emulation {
        println!("cargo::rustc-cfg=libei_emulation");
    }
}
