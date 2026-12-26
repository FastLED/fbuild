//! Which ELF and which environment are chosen (FastLED/fbuild#2660).

use std::path::Path;

use fbuild_core::path::{NormalizedPath, canonicalize_existing};
use serde_json::{Value, json};

use super::{BuildInfoFile, find_build_info, find_project_elf};

/// `<dir>/<fbuild's build directory>/<below>`
fn built(dir: &Path, below: &str) -> NormalizedPath {
    NormalizedPath::new(
        dir.join(fbuild_paths::FBUILD_DIR_NAME)
            .join(fbuild_paths::BUILD_DIR_NAME)
            .join(below),
    )
}

fn write(path: &Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn write_info(path: &Path, info: Value) {
    write(path, info.to_string().as_bytes());
}

fn env(prog_path: &Path, nm: &str) -> Value {
    json!({"prog_path": NormalizedPath::new(prog_path).display_slash(), "aliases": {"nm": nm}})
}

/// A project as `fbuild build -e uno` leaves it, seen from where it was built.
fn uno_project(dir: &Path, built_in: &Path) -> NormalizedPath {
    let elf = built(dir, "uno/release/firmware.elf");
    write(&elf, b"\x7fELF");
    write(&elf.with_extension("hex"), b":00000001FF");
    let info = json!({"uno": env(&built(built_in, "uno/release/firmware.hex"), "avr-nm")});
    write_info(&dir.join("build_info.json"), info.clone());
    write_info(&dir.join("build_info_uno.json"), info);
    elf
}

async fn same_file(a: &Path, b: &Path) -> bool {
    canonicalize_existing(a).await.unwrap() == canonicalize_existing(b).await.unwrap()
}

#[tokio::test]
async fn a_project_directory_gives_the_elf_of_its_last_build() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = uno_project(tmp.path(), tmp.path());
    write(&tmp.path().join("decoy.elf"), b"newer");

    let found = find_project_elf(tmp.path(), None).await.unwrap();
    assert!(same_file(&found.elf, &elf).await, "{}", found.elf);
    assert_eq!(found.environment.as_deref(), Some("uno"));
    assert_eq!(found.notes, Vec::<String>::new());
}

#[tokio::test]
async fn a_copied_project_gives_its_own_elf_not_the_original() {
    let tmp = tempfile::tempdir().unwrap();
    let (original, copy) = (tmp.path().join("original"), tmp.path().join("copy"));
    uno_project(&original, &original);
    let elf = uno_project(&copy, &original);

    let found = find_project_elf(&copy, None).await.unwrap();
    assert!(same_file(&found.elf, &elf).await, "{}", found.elf);
    assert_eq!(found.environment.as_deref(), Some("uno"));

    // With the ELF as input, the environment is known without the original.
    let info_file = find_build_info(&elf, None).unwrap().unwrap();
    assert_eq!(
        info_file,
        NormalizedPath::new(copy.join("build_info_uno.json"))
    );
    let info = BuildInfoFile::read(&info_file).await.unwrap();
    assert!(info.environment_of(&elf, None).await.is_ok());
}

#[tokio::test]
async fn a_project_from_windows_is_found_by_the_end_of_its_path() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = tmp.path().join("out/uno/firmware.elf");
    write(&elf, b"\x7fELF");
    write(&tmp.path().join("out/due/firmware.elf"), b"newer");
    write_info(
        &tmp.path().join("build_info.json"),
        json!({"uno": {"prog_path": r"C:\work\blink\out\uno\firmware.hex"}}),
    );
    let found = find_project_elf(tmp.path(), None).await.unwrap();
    assert!(same_file(&found.elf, &elf).await, "{}", found.elf);
}

#[tokio::test]
async fn an_elf_outside_the_directory_is_the_last_choice_and_is_announced() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let outside = tmp.path().join("elsewhere/firmware.elf");
    write(&outside, b"\x7fELF");
    write_info(
        &project.join("build_info.json"),
        json!({"uno": env(&outside, "avr-nm")}),
    );
    let found = find_project_elf(&project, None).await.unwrap();
    assert!(same_file(&found.elf, &outside).await);
    assert!(found.notes[0].starts_with("WARNING: using "), "{found:?}");

    let own = project.join(".pio/build/uno/other.elf");
    write(&own, b"\x7fELF");
    let found = find_project_elf(&project, None).await.unwrap();
    assert!(same_file(&found.elf, &own).await);
    assert!(found.notes[0].contains("which is outside"), "{found:?}");
}

/// FastLED/fbuild#1144: `prog_path` is the flashable image.
#[tokio::test]
async fn the_elf_is_found_beside_the_image_that_prog_path_names() {
    for (image, elf) in [
        ("firmware.bin", "firmware.elf"),
        ("app.bin", "app.elf"),
        ("app.bin", "firmware.elf"),
        ("firmware.elf", "firmware.elf"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let release = tmp.path().join("release");
        write(&release.join(image), b"image");
        write(&release.join(elf), b"\x7fELF");
        for info in [
            json!({"esp32c6": env(&release.join(image), "nm")}),
            env(&release.join(image), "nm"),
        ] {
            write_info(&tmp.path().join("build_info.json"), info);
            let found = find_project_elf(tmp.path(), None).await.unwrap();
            assert!(
                same_file(&found.elf, &release.join(elf)).await,
                "{image}: {}",
                found.elf
            );
        }
    }
}

#[tokio::test]
async fn several_environments_are_a_choice_the_user_makes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut both = serde_json::Map::new();
    for name in ["uno", "due"] {
        let elf = built(dir, &format!("{name}/release/firmware.elf"));
        write(&elf, b"\x7fELF");
        both.insert(name.into(), env(&elf, &format!("{name}-nm")));
    }
    let generic = dir.join("build_info.json");
    write_info(&generic, Value::Object(both.clone()));

    let error = find_project_elf(dir, None).await.unwrap_err().to_string();
    for part in ["uno", "due", "-e <environment>"] {
        assert!(error.contains(part), "{error}");
    }
    let found = find_project_elf(dir, Some("due")).await.unwrap();
    assert!(found.elf.display_slash().contains("/due/"), "{found:?}");

    // As fbuild writes them: one file each, and the last build in both.
    for (name, info) in &both {
        write_info(
            &dir.join(format!("build_info_{name}.json")),
            json!({name: info}),
        );
    }
    write_info(&generic, json!({"uno": both["uno"]}));
    let found = find_project_elf(dir, None).await.unwrap();
    assert_eq!(found.environment.as_deref(), Some("uno"));
    assert!(
        found.notes[0].contains("-e selects another: due"),
        "{found:?}"
    );
    let found = find_project_elf(dir, Some("due")).await.unwrap();
    assert_eq!(found.environment.as_deref(), Some("due"));
    assert_eq!(found.notes, Vec::<String>::new());

    let error = find_project_elf(dir, Some("esp")).await.unwrap_err();
    assert!(error.to_string().contains("for environment esp"), "{error}");
    assert!(error.to_string().contains("uno (prog_path"), "{error}");
}

#[tokio::test]
async fn without_build_info_the_newest_elf_is_used_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let error = find_project_elf(tmp.path(), None).await.unwrap_err();
    assert!(error.to_string().contains("no ELF found"), "{error}");

    let loose = tmp.path().join("firmware.elf");
    write(&loose, b"\x7fELF");
    let found = find_project_elf(tmp.path(), None).await.unwrap();
    assert!(same_file(&found.elf, &loose).await);
    assert_eq!(found.environment, None);

    let old = built(tmp.path(), "uno/firmware.elf");
    let new = built(tmp.path(), "due/firmware.elf");
    write(&old, b"\x7fELF");
    write(&new, b"\x7fELF");
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(&old).unwrap();
    file.set_modified(past).unwrap();
    // After a cache clean, `prog_path` names a directory that is gone.
    write_info(
        &tmp.path().join("build_info.json"),
        json!({"due": env(&tmp.path().join("staged/firmware.bin"), "nm")}),
    );
    // `staged/firmware.bin` has a loose namesake in the project directory.
    std::fs::remove_file(&loose).unwrap();
    let found = find_project_elf(tmp.path(), None).await.unwrap();
    assert!(same_file(&found.elf, &new).await, "{found:?}");
    assert!(found.notes[0].contains("2 ELF files"), "{found:?}");
}

/// A profile directory right under `build` is not an environment, and the only
/// environment is used even if it names another path.
#[tokio::test]
async fn a_sole_environment_is_accepted_for_an_elf_in_a_profile_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let elf = built(tmp.path(), "release/firmware.elf");
    write(&elf, b"\x7fELF");
    let generic = tmp.path().join("build_info.json");
    write_info(
        &generic,
        json!({"uno": env(Path::new("/gone/blink.hex"), "avr-nm")}),
    );
    let info = BuildInfoFile::read(&generic).await.unwrap();
    let (uno, note) = info.environment_of(&elf, None).await.unwrap();
    assert_eq!(uno.tool("nm"), Some(NormalizedPath::new("avr-nm")));
    let note = note.unwrap();
    assert!(
        note.contains("/gone/blink.hex") && note.contains("uno"),
        "{note}"
    );

    // A directory named after another environment is not a guess to make.
    let other = built(tmp.path(), "due/release/firmware.elf");
    let error = info.environment_of(&other, None).await.unwrap_err();
    for part in [
        "uno (prog_path /gone/blink.hex)",
        "-e",
        "--build-info",
        "--nm",
    ] {
        assert!(error.to_string().contains(part), "{error}");
    }
    assert!(info.environment_of(&other, Some("uno")).await.is_ok());
    assert!(info.environment_of(&elf, Some("due")).await.is_err());
}
