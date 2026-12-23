fn main() {
    println!("cargo:rerun-if-changed=icons/tacnet.ico");
    println!("cargo:rerun-if-changed=icons/tacnet_64.rgba");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("icons/tacnet.ico");
            res.set("ProductName", "TACNET DIRECTOR");
            res.set(
                "FileDescription",
                "Tactical Radio Net Simulator & Desktop DSP Mixer",
            );
            res.set("LegalCopyright", "Copyright (c) 2026 mountaincastle47");
            res.compile()
                .expect("Failed to compile Windows icon resource for tacnet-director.exe");
        }
    }
}
