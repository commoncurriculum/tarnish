fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rustc-link-lib=framework=JavaScriptCore");
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("cargo:rustc-link-lib=javascriptcoregtk-6.0");
    }
}
