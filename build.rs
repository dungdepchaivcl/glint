fn main() {
    println!("cargo:rerun-if-changed=res");
    embed_resource::compile("res/app.rc", embed_resource::NONE).manifest_required().unwrap();
    // `cargo test` needs the normal runtime; debug builds of the tool itself cannot link anyway.
    if std::env::var("PROFILE").unwrap() != "release" {
        return;
    }
    // No C runtime: we provide the entry point; memcpy & friends come from ntdll.
    for a in [
        "/ENTRY:start",
        "/SUBSYSTEM:WINDOWS",
        "/NODEFAULTLIB",
        "/OPT:REF",
        // Loaded on first use, so an idle process never maps them.
        "delayimp.lib",
        "/DELAYLOAD:gdiplus.dll",
        "/DELAYLOAD:comdlg32.dll",
        "/DELAYLOAD:comctl32.dll",
        "/DELAYLOAD:uxtheme.dll",
        "/DELAYLOAD:dwmapi.dll",
        "/DELAYLOAD:ole32.dll",
        "/DELAYLOAD:mfplat.dll",
        "/DELAYLOAD:mfreadwrite.dll",
        "/DELAYLOAD:dxgi.dll",
        "/DELAYLOAD:d3d11.dll",
        "/OPT:ICF",
        "/MERGE:.rdata=.text",
        "/MERGE:.pdata=.text",
        "/IGNORE:4254",
        "/EMITTOOLVERSIONINFO:NO",
        "/EMITPOGOPHASEINFO",
    ] {
        println!("cargo:rustc-link-arg-bins={a}");
    }
}
