use std::path::Path;

fn main() {
    // Reserve Mach-O header padding so `nub compile`'s libsui section injection can
    // add the `__SUI` load command WITHOUT shifting `__TEXT`. libsui's arm64
    // `build()` copies the post-load-command data from `sizeofcmds + header_size`,
    // which grows when the injected segment command is added; without spare header
    // pad it skips `seg.cmdsize` bytes of code and the result traps (SIGILL). A
    // compact optimized binary has no natural slack, so reserve it explicitly.
    // 0x1000 comfortably exceeds the injected command size (~152 bytes).
    // A build script's own `cfg(target_os)` describes the HOST running this
    // script, not the launcher TARGET. Cargo exposes the latter explicitly.
    let target = |key| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-headerpad,0x1000");
    }
    // The payload goes behind the notes of the segment this one gets, and a musl link has
    // no other.
    if target("CARGO_CFG_TARGET_OS") == "linux" {
        println!("cargo:rustc-link-arg=-Wl,--build-id");
    }

    let library = Path::new(&target("OUT_DIR")).join("libatomic.so.1");
    let (os, env) = (
        target("CARGO_CFG_TARGET_OS"),
        target("CARGO_CFG_TARGET_ENV"),
    );
    if os == "linux" && env == "gnu" {
        build_libatomic(&library);
    } else {
        std::fs::write(library, "").unwrap();
    }
}

/// See `src/libatomic.c`.
fn build_libatomic(library: &Path) {
    let (source, versions) = ("src/libatomic.c", "src/libatomic.map");
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-changed={versions}");
    let mut compile = cc::Build::new()
        // These would be calls into a library of the compiler's.
        .flag_if_supported("-mno-outline-atomics")
        .get_compiler()
        .to_command();
    compile.args(["-shared", "-nostdlib", "-fno-strict-aliasing", "-s"]);
    // It depends on nothing. The last one keeps it at a few KB on arm64, where a page can
    // have 64.
    compile.args(["-Wl,-soname,libatomic.so.1", "-Wl,-z,defs,-z,norelro"]);
    compile.arg(format!("-Wl,--version-script={versions}"));
    let built = compile.arg("-o").arg(library).arg(source).status();
    assert!(
        built.is_ok_and(|status| status.success()),
        "could not build libatomic.so.1: {compile:?}"
    );
}
