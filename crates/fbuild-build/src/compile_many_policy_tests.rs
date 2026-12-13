use super::*;

#[test]
fn sketch_build_params_keep_compile_many_policies() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = SketchBuildInputs {
        sketch: dir.path().to_path_buf(),
        env_name: "uno".into(),
        platform: Platform::AtmelAvr,
        profile: BuildProfile::Release,
        jobs: 1,
        verbose: false,
        stage: Stage::Stage1Framework,
        pio_env: HashMap::new(),
        shrink: crate::shrink::ShrinkMode::Off,
        prebuilt_libs: crate::prebuilt::PrebuiltPolicy::Disabled,
    };
    let params = sketch_build_params(&inputs);
    assert_eq!(params.shrink, inputs.shrink);
    assert_eq!(params.prebuilt_libs, inputs.prebuilt_libs);
}
