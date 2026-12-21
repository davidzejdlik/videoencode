fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/videoencode.ico");

    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("../../assets/icons/videoencode.ico");
            res.set("ProductName", "VideoEncode");
            res.set(
                "FileDescription",
                "VideoEncode - Lossless & Steganographic Video Packer",
            );
            res.compile()
                .expect("Failed to embed Windows icon resource");
        }
    }
}
