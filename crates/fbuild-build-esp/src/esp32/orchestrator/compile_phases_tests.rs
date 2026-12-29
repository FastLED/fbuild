//! Phase accounting for the concurrent core/sketch compile region
//! (FastLED/fbuild#1414 item 2).

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use fbuild_core::BuildLog;
use fbuild_core::path::NormalizedPath;
use tokio::sync::Semaphore;

use super::*;
use crate::compiler::CompileResult;

/// Compiler that fabricates a success for every TU after `delay`, so the test
/// measures the region's bookkeeping rather than a toolchain.
struct SlowCompiler {
    gcc: NormalizedPath,
    delay: Duration,
}

#[async_trait::async_trait]
impl Compiler for SlowCompiler {
    async fn compile_one(
        &self,
        _compiler_path: &Path,
        _source: &Path,
        output: &Path,
        _flags: &[String],
        _extra_flags: &[String],
    ) -> Result<CompileResult> {
        tokio::time::sleep(self.delay).await;
        std::fs::write(output, "obj").unwrap();
        Ok(CompileResult {
            success: true,
            object_file: output.to_path_buf(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: 0,
        })
    }

    fn gcc_path(&self) -> &Path {
        self.gcc.as_path()
    }

    fn gxx_path(&self) -> &Path {
        self.gcc.as_path()
    }

    fn c_flags(&self) -> Vec<String> {
        Vec::new()
    }

    fn cpp_flags(&self) -> Vec<String> {
        Vec::new()
    }

    fn rebuild_signature(&self, source: &Path, _extra: &[String], _out: &Path) -> String {
        source.to_string_lossy().into_owned()
    }
}

/// `(core_sources, sketch_sources)` on disk under a fresh temp tree.
fn fixture(
    core: usize,
    sketch: usize,
) -> (tempfile::TempDir, Vec<NormalizedPath>, Vec<NormalizedPath>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("core")).unwrap();
    std::fs::create_dir_all(root.join("sketch")).unwrap();
    let write = |set: &str, name: &str| {
        let path = root.join(set).join(name);
        std::fs::write(&path, "int x;").unwrap();
        NormalizedPath::new(path)
    };
    let core_sources = (0..core)
        .map(|i| write("core", &format!("core{i}.cpp")))
        .collect();
    let sketch_sources = (0..sketch)
        .map(|i| write("sketch", &format!("sketch{i}.cpp")))
        .collect();
    (dir, core_sources, sketch_sources)
}

/// A hydrated core cache compiles zero core TUs. The core leg must then
/// record ~0 ms instead of inheriting the sketch's compile time from the
/// region both share.
///
/// Every bound here is measured against the fake's own delay, not against the
/// clock: on an oversubscribed runner both legs inherit the same additive
/// scheduler wait `w`, so a ratio between them (`core * 3 < sketch`) is not
/// load-free -- `w = 180 ms` reds a correct build at `180 vs 382`, while the
/// bug still reads 1:1. The invariant that survives any `w` is the DELAY the
/// sketch pays and the empty leg cannot inherit: a correct build leaves
/// `sketch - core >= 200 ms - jitter`, the bug leaves `sketch - core ~= 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_core_leg_does_not_inherit_the_sketch_time() {
    let (dir, core_sources, sketch_sources) = fixture(0, 1);
    let root = dir.path();
    let compiler = SlowCompiler {
        gcc: NormalizedPath::new(root.join("gcc")),
        delay: Duration::from_millis(200),
    };
    let overlay = LanguageExtraFlags::default();
    let build_log = Mutex::new(BuildLog::new());
    let gate = Arc::new(Semaphore::new(4));
    let mut perf = PerfTimer::new("compile-phases-test");
    perf.activate();

    let (core, sketch) = compile_core_and_sketch(
        &compiler,
        &compiler,
        &mut perf,
        &gate,
        CompileTarget {
            sources: &core_sources,
            build_dir: &root.join("core"),
            overlay: &overlay,
            pch_ino_cpp: None,
            pch_overlay: None,
        },
        CompileTarget {
            sources: &sketch_sources,
            build_dir: &root.join("sketch"),
            overlay: &overlay,
            pch_ino_cpp: None,
            pch_overlay: None,
        },
        &build_log,
    )
    .await
    .unwrap();

    let core_phase = perf
        .recorded("compile-core")
        .expect("compile-core recorded");
    let sketch_phase = perf
        .recorded("compile-sketch")
        .expect("compile-sketch recorded");
    let region = perf
        .recorded("compile-core-variant")
        .expect("region recorded");

    assert!(core.objects.is_empty(), "no core TU was compiled");
    assert_eq!(sketch.objects.len(), 1);
    // The sketch pays the fake's 200 ms delay; the empty core leg has no TU to
    // run it on. A 100 ms margin absorbs the per-leg scheduler jitter, which is
    // one-sided and has been measured up to 180 ms on a starved runner -- the
    // bug (core inheriting the sketch) still lands at 0 ms of separation.
    let delay_margin = Duration::from_millis(100);
    assert!(
        core_phase + delay_margin < sketch_phase,
        "an empty core leg must not inherit the sketch's time; got core {core_phase:?} vs sketch {sketch_phase:?}"
    );
    assert!(
        sketch_phase >= Duration::from_millis(40),
        "the sketch TU compiles against the fake's 200 ms delay; got {sketch_phase:?}"
    );
    // The region is opened after the two futures are built, while the sketch is
    // measured from its submission, so the region always leads by that
    // bookkeeping window. A fixed 10 ms slack red a correct build at
    // `region 210 ms / sketch 232 ms` (2026-12-22, `linux / Check` on
    // `88a99e73`); the window scales with the leg, so bound it as a fraction of
    // it -- a region that reports only the core leg still fails.
    let span_slack = std::cmp::max(Duration::from_millis(10), sketch_phase / 5);
    assert!(
        region >= sketch_phase.saturating_sub(span_slack),
        "the region must span the sketch leg; region {region:?} sketch {sketch_phase:?}"
    );
}

/// With core TUs present, the core leg is its own measurable cost and both
/// legs are recorded independently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn core_leg_is_recorded_independently_of_the_sketch() {
    let (dir, core_sources, sketch_sources) = fixture(2, 1);
    let root = dir.path();
    let compiler = SlowCompiler {
        gcc: NormalizedPath::new(root.join("gcc")),
        delay: Duration::from_millis(40),
    };
    let overlay = LanguageExtraFlags::default();
    let build_log = Mutex::new(BuildLog::new());
    let gate = Arc::new(Semaphore::new(4));
    let mut perf = PerfTimer::new("compile-phases-test");
    perf.activate();

    let (core, sketch) = compile_core_and_sketch(
        &compiler,
        &compiler,
        &mut perf,
        &gate,
        CompileTarget {
            sources: &core_sources,
            build_dir: &root.join("core"),
            overlay: &overlay,
            pch_ino_cpp: None,
            pch_overlay: None,
        },
        CompileTarget {
            sources: &sketch_sources,
            build_dir: &root.join("sketch"),
            overlay: &overlay,
            pch_ino_cpp: None,
            pch_overlay: None,
        },
        &build_log,
    )
    .await
    .unwrap();

    let core_phase = perf
        .recorded("compile-core")
        .expect("compile-core recorded");
    let sketch_phase = perf
        .recorded("compile-sketch")
        .expect("compile-sketch recorded");

    assert_eq!(core.objects.len(), 2);
    assert_eq!(sketch.objects.len(), 1);
    assert!(
        core_phase >= Duration::from_millis(30),
        "two core TUs each take 40 ms; got {core_phase:?}"
    );
    assert!(
        sketch_phase >= Duration::from_millis(30),
        "the sketch TU takes 40 ms; got {sketch_phase:?}"
    );
}
