//! Embeds the application icon in the Windows executable so the taskbar and window show Freehand's mark.
fn main() {
    println!("cargo:rerun-if-changed=assets/handfree.ico");
    println!("cargo:rerun-if-changed=assets/handfree.rc");
    #[cfg(target_os = "windows")]
    let _ = embed_resource::compile("assets/handfree.rc", embed_resource::NONE);
}
