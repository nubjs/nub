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
    // The payload goes into the file at the address it is loaded at, so a gap between two
    // segments becomes zeros in every compiled program. The binutils in `cross`'s images
    // aligns x86-64 segments to 2 MB, and that was 2 MB in each `--smol` program, which
    // Node then read at every start. x86-64 pages are 4 KB; arm64 keeps its 64 KB, which
    // some arm64 kernels use as their page.
    if target("CARGO_CFG_TARGET_OS") == "linux" && target("CARGO_CFG_TARGET_ARCH") == "x86_64" {
        println!("cargo:rustc-link-arg=-Wl,-z,max-page-size=4096");
    }
}
