fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=../icon.ico");
        if let Err(e) = winres::WindowsResource::new()
            .set_icon("../icon.ico")
            .compile()
        {
            println!("cargo:warning=Could not embed icon: {e}");
        }
    }
}
