//! Platform build orchestrators (arm family) — FastLED/fbuild#1008.
//!
//! Re-exports the whole `fbuild-build-engine` surface at the crate root so the
//! platform modules' `crate::<engine_mod>` paths resolve unchanged, then declares
//! the platform modules. Re-exported by the `fbuild-build` facade.
pub use fbuild_build_engine::*;

pub mod apollo3;
pub mod generic_arm;
pub mod nrf51;
pub mod nrf52;
pub mod nxplpc;
pub mod renesas;
pub mod rp2040;
pub mod sam;
pub mod silabs;
pub mod stm32;
pub mod teensy;

#[cfg(test)]
fn assert_archive_group(linker: &impl linker::Linker) {
    use fbuild_core::path::NormalizedPath;
    use std::path::Path;

    let args = linker.link_command(
        &[NormalizedPath::new("sketch.o").into_path_buf()],
        &[
            NormalizedPath::new("lib_a.a").into_path_buf(),
            NormalizedPath::new("lib_b.a").into_path_buf(),
        ],
        Path::new("out"),
        &linker::LinkExtraArgs {
            libs: vec!["-luser".to_owned()],
            ..Default::default()
        },
    );
    let start = "-Wl,--start-group";
    let end = "-Wl,--end-group";
    assert_eq!(
        args.iter().filter(|arg| *arg == start).count(),
        1,
        "{args:?}"
    );
    assert_eq!(args.iter().filter(|arg| *arg == end).count(), 1, "{args:?}");
    // FastLED/fbuild#2657: the map alone is not enough — without `--cref`
    // the map has no Cross Reference Table, so `referenced_by` is empty.
    assert!(
        args.iter().any(|arg| arg.starts_with("-Wl,-Map=")),
        "every linker must emit -Wl,-Map= ({args:?})"
    );
    let cref = linker::CREF_FLAG;
    assert!(
        args.iter().any(|arg| arg == cref),
        "every linker must emit {cref} ({args:?})"
    );
    let start_index = args.iter().position(|arg| arg == start).unwrap();
    let end_index = args.iter().position(|arg| arg == end).unwrap();
    assert!(
        args[..start_index].iter().any(|arg| arg == "sketch.o"),
        "{args:?}"
    );
    for lib in ["lib_a.a", "lib_b.a", "-lm", "-luser"] {
        assert!(
            args[start_index + 1..end_index]
                .iter()
                .any(|arg| arg == lib),
            "{args:?}"
        );
    }
}
