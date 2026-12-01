fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("TARGET").is_ok_and(|target| target.ends_with("-windows-msvc")) {
        // GPUI imports TaskDialogIndirect from Common Controls v6 at startup.
        println!("cargo:rustc-link-arg-bin=daw-ai=/MANIFEST:EMBED");
        println!(concat!(
            "cargo:rustc-link-arg-bin=daw-ai=/MANIFESTDEPENDENCY:",
            "type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' ",
            "processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'",
        ));
    }
}
