//! Tests for the sketch-side `sdkconfig` inputs (FastLED/fbuild#1880).

use fbuild_core::path::NormalizedPath;

use super::*;

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let project = Self {
            dir: tempfile::TempDir::new().unwrap(),
        };
        for (name, text) in files {
            let path = project.root().join(name);
            std::fs::create_dir_all(path.as_path().parent().unwrap()).unwrap();
            std::fs::write(path.as_path(), text).unwrap();
        }
        project
    }

    fn root(&self) -> NormalizedPath {
        NormalizedPath::new(self.dir.path())
    }

    fn defaults_dir(&self) -> NormalizedPath {
        self.root().join("build").join("defaults")
    }

    fn collect(&self) -> Result<SketchSdkconfig> {
        SketchSdkconfig::collect(&self.root(), "esp32s3", &self.defaults_dir())
    }

    fn error(&self) -> String {
        self.collect().unwrap_err().to_string()
    }
}

/// `SDKCONFIG_DEFAULTS` for `files`, given relative to the project.
fn joined(project: &Project, files: &[&str]) -> String {
    files
        .iter()
        .map(|file| project.root().join(file).to_string())
        .collect::<Vec<_>>()
        .join(";")
}

#[test]
fn a_project_idf_reads_on_its_own_sets_nothing() {
    let project = Project::new(&[
        ("sdkconfig.defaults", "CONFIG_A=y\n"),
        ("main/main.c", "void app_main(void) {}\n"),
    ]);
    assert_eq!(project.collect().unwrap().env_value(None), None);
}

/// Family first, then the files in IDF's order, then the block: a later entry
/// overrides an earlier one.
#[test]
fn the_entries_are_ordered_lowest_precedence_first() {
    let project = Project::new(&[
        ("sdkconfig.defaults", "CONFIG_A=y\n"),
        ("main/sdkconfig.defaults.esp32s3", "CONFIG_B=y\n"),
        (
            "main/main.c",
            "// Demo.\n\n// @sdkconfig\n// CONFIG_FREERTOS_HZ=1000\n//\n// # why\n// # CONFIG_C is not set\n// CONFIG_S=\"a b\"\n// @end-sdkconfig\n#include <stdio.h>\n",
        ),
    ]);
    let family = project.root().join("family");
    assert_eq!(
        project.collect().unwrap().env_value(Some(&family)).unwrap(),
        joined(
            &project,
            &[
                "family",
                "sdkconfig.defaults",
                "main/sdkconfig.defaults.esp32s3",
                "build/defaults/sdkconfig.defaults.sketch",
            ]
        )
    );
    let written =
        std::fs::read_to_string(project.defaults_dir().join(BLOCK_DEFAULTS_FILE).as_path())
            .unwrap();
    let (header, body) = written.split_once('\n').unwrap();
    assert!(header.contains("main.c"), "{header}");
    assert_eq!(
        body,
        "CONFIG_FREERTOS_HZ=1000\n# CONFIG_C is not set\nCONFIG_S=\"a b\"\n"
    );
}

/// Removing the block drops its entry even though the generated file of the
/// previous build is still on disk.
#[test]
fn removing_the_block_drops_its_entry() {
    let project = Project::new(&[(
        "main/main.c",
        "// @sdkconfig\n// CONFIG_FREERTOS_HZ=1000\n// @end-sdkconfig\n",
    )]);
    assert!(project.collect().unwrap().env_value(None).is_some());
    let main = project.root().join("main").join("main.c");
    std::fs::write(main.as_path(), "void app_main(void) {}\n").unwrap();
    assert_eq!(project.collect().unwrap().env_value(None), None);
}

#[test]
fn the_same_defaults_file_in_both_places_is_an_error() {
    let project = Project::new(&[("sdkconfig.defaults", ""), ("main/sdkconfig.defaults", "")]);
    let error = project.error();
    assert!(
        error.contains("sdkconfig.defaults found in both") && error.contains("keep one"),
        "{error}"
    );
}

#[test]
fn blocks_in_two_files_are_an_error_naming_both() {
    let block = "// @sdkconfig\n// @end-sdkconfig\n";
    let project = Project::new(&[("main/a.c", block), ("main/b.ino", block)]);
    let error = project.error();
    assert!(error.contains("a.c") && error.contains("b.ino"), "{error}");
}

#[test]
fn malformed_blocks_name_the_line() {
    for (text, line) in [
        (
            "// @sdkconfig\n// CONFIG_X=y\n// CONFIG_X=n\n// @end-sdkconfig\n",
            3,
        ),
        (
            "// @sdkconfig\n// CONFIG_X=y\n// # CONFIG_X is not set\n// @end-sdkconfig\n",
            3,
        ),
        ("\n// @sdkconfig\n// CONFIG_X=y\n", 2),
        ("// @sdkconfig\nint x;\n// @end-sdkconfig\n", 1),
        ("// @sdkconfig\n// FREERTOS_HZ=1\n// @end-sdkconfig\n", 2),
        ("// @sdkconfig\n// @end-sdkconfig\n// @sdkconfig\n", 3),
    ] {
        let error = Project::new(&[("main/main.c", text)]).error();
        assert!(error.contains(&format!("main.c:{line}:")), "{text}{error}");
    }
}

/// Only the leading comments of a top-level source file count.
#[test]
fn a_block_elsewhere_is_not_read() {
    let block = "// @sdkconfig\n// CONFIG_X=y\n// @end-sdkconfig\n";
    let after_code = format!("int x;\n{block}");
    let project = Project::new(&[
        ("main/main.c", after_code.as_str()),
        ("main/nested/deep.c", block),
        ("main/notes.txt", block),
    ]);
    assert_eq!(project.collect().unwrap().env_value(None), None);
}

/// Another framework warns, even about a block it could not parse.
#[test]
fn another_framework_warns_and_does_not_fail() {
    let project = Project::new(&[
        (
            "src/demo.ino",
            "// @sdkconfig\n// nonsense\nvoid setup() {}\n",
        ),
        ("clean/demo.ino", "void setup() {}\n"),
    ]);
    let warning = ignored_block_warning(project.root().join("src").as_path(), "arduino").unwrap();
    assert!(
        warning.contains("demo.ino") && warning.contains("@sdkconfig ignored: framework=arduino"),
        "{warning}"
    );
    for quiet in ["clean", "absent"] {
        assert_eq!(
            ignored_block_warning(project.root().join(quiet).as_path(), "arduino"),
            None
        );
    }
}
