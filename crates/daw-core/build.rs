fn main() {
    #[cfg(feature = "nam")]
    build_nam();
}

#[cfg(feature = "nam")]
fn build_nam() {
    use std::path::PathBuf;

    println!("cargo:rerun-if-env-changed=DAW_NAM_CORE");
    println!("cargo:rerun-if-changed=src/audio/nam_bridge.cpp");
    let upstream = std::env::var_os("DAW_NAM_CORE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/nam-core"));
    let upstream = upstream.canonicalize().expect(
        "NAM source missing. See docs/guitar-amp.md to prepare NeuralAmpModelerCore v0.6.0",
    );
    println!("cargo:rerun-if-changed={}", upstream.join("NAM").display());
    println!(
        "cargo:rerun-if-changed={}",
        upstream.join("Dependencies").display()
    );
    println!(
        "cargo:rustc-env=DAW_NAM_EXAMPLES={}",
        upstream.join("example_models").display()
    );

    let dsp = upstream.join("NAM");
    let deps = upstream.join("Dependencies");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++20")
        .opt_level(3)
        .debug(false)
        .warnings(false)
        .define("NAM_SAMPLE_FLOAT", None)
        .define("NAM_ENABLE_A2_FAST", None)
        .define("NOMINMAX", None)
        .include(&dsp)
        .include(deps.join("eigen"))
        .include(deps.join("nlohmann"))
        .include(deps.join("AudioDSPTools/dsp"))
        .file("src/audio/nam_bridge.cpp")
        // Each architecture registers its parser from its own translation unit.
        .link_lib_modifier("+whole-archive");
    for directory in [&dsp, &dsp.join("wavenet")] {
        let mut sources: Vec<_> = std::fs::read_dir(directory)
            .expect("read NeuralAmpModelerCore sources")
            .map(|entry| entry.expect("read NAM source entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "cpp"))
            .collect();
        sources.sort();
        build.files(sources);
    }
    build.compile("daw_nam");
}
