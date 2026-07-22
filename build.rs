use shadow_rs::ShadowBuilder;

fn main() {
    ShadowBuilder::builder()
        .deny_const(Default::default())
        .build()
        .expect("shadow build");

    // Two custom cfgs, both Linux-only (the desktop receiver): `libei_capture`
    // (desktop->Mac capture) and `libei_emulation` (Mac->desktop emulation).
    let unix = cfg!(unix);
    let macos = cfg!(target_os = "macos");
    let libei_capture = cfg!(feature = "libei_capture") && unix && !macos;
    let libei_emulation = cfg!(feature = "libei_emulation") && unix && !macos;
    // Clipboard sync via the GNOME Clipboard portal rides on the same ashpd /
    // RemoteDesktop stack that `libei_emulation` pulls in, so it's available
    // exactly on the Linux receiver build.
    let clipboard_portal = libei_emulation;

    println!("cargo::rustc-check-cfg=cfg(libei_capture)");
    println!("cargo::rustc-check-cfg=cfg(libei_emulation)");
    println!("cargo::rustc-check-cfg=cfg(clipboard_portal)");
    if libei_capture {
        println!("cargo::rustc-cfg=libei_capture");
    }
    if libei_emulation {
        println!("cargo::rustc-cfg=libei_emulation");
    }
    if clipboard_portal {
        println!("cargo::rustc-cfg=clipboard_portal");
    }
}
