//! Which toolchain is used for an ELF (FastLED/fbuild#428, #2614, #2660).

use serde_json::json;

use super::*;

#[derive(clap::Parser)]
struct Args {
    #[command(flatten)]
    input: AnalysisInput,
}

fn parse(args: &[&str]) -> AnalysisInput {
    use clap::Parser;
    Args::try_parse_from([&["test"], args].concat())
        .unwrap()
        .input
}

struct Project {
    dir: tempfile::TempDir,
    elf: NormalizedPath,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let elf = NormalizedPath::new(dir.path().join(".pio/build/uno/firmware.elf"));
        std::fs::create_dir_all(elf.parent().unwrap()).unwrap();
        std::fs::write(&elf, b"\x7fELF").unwrap();
        Self { dir, elf }
    }

    /// The tools of a toolchain with this prefix.
    fn toolchain(&self, prefix: &str) -> Tools {
        let tool = |name| {
            let path = self.path(&format!("{prefix}{name}"));
            std::fs::write(&path, b"x").unwrap();
            Some(path)
        };
        tool("nm");
        Tools {
            nm: None,
            cppfilt: tool("c++filt"),
            objdump: tool("objdump"),
        }
    }

    fn path(&self, name: &str) -> NormalizedPath {
        NormalizedPath::new(self.dir.path().join(name))
    }

    fn info(&self, name: &str, json: serde_json::Value) -> String {
        let path = self.path(name);
        std::fs::write(&path, json.to_string()).unwrap();
        path.display_slash()
    }

    async fn tools(&self, args: &[&str]) -> Result<(Tools, Vec<String>)> {
        let input = parse(args);
        input
            .resolve_tools(&self.elf, input.environment.as_deref())
            .await
    }
}

#[tokio::test]
async fn the_tools_come_from_the_build_info_of_the_elfs_environment() {
    let project = Project::new();
    let (avr, xtensa) = (project.toolchain("avr-"), project.toolchain("xtensa-"));
    let env =
        |prefix: &str| json!({"nm_path": project.path(&format!("{prefix}nm")).display_slash()});
    project.info("build_info.json", json!({"esp": env("xtensa-")}));
    project.info("build_info_esp.json", json!({"esp": env("xtensa-")}));
    project.info("build_info_uno.json", json!({"uno": env("avr-")}));

    let (tools, notes) = project.tools(&[]).await.unwrap();
    assert_eq!(tools, avr);
    assert_eq!(notes, Vec::<String>::new());

    let both = project.info(
        "both.json",
        json!({"uno": env("avr-"), "esp": env("xtensa-")}),
    );
    let explicit = project.tools(&["--build-info", &both]).await.unwrap();
    assert_eq!(explicit.0, avr);
    let chosen = project
        .tools(&["-e", "esp", "--build-info", &both])
        .await
        .unwrap();
    assert_eq!(chosen.0, xtensa);

    let foreign = project.info("foreign.json", json!({"esp": env("xtensa-")}));
    let error = project.tools(&["--build-info", &foreign]).await.err();
    assert!(
        error
            .unwrap()
            .to_string()
            .contains("no environment matches")
    );
    std::fs::write(project.path("broken.json"), "not json").unwrap();
    let broken = project.path("broken.json").display_slash();
    assert!(project.tools(&["--build-info", &broken]).await.is_err());
}

#[tokio::test]
async fn tools_given_by_name_win_over_siblings_and_must_exist() {
    let project = Project::new();
    project.toolchain("avr-");
    let special = project.toolchain("special-");
    let nm = project.path("avr-nm").display_slash();
    let named = |name: &str| project.path(&format!("special-{name}")).display_slash();
    let info = json!({"uno": {
        "aliases": {"nm": nm, "c++filt": named("c++filt"), "objdump": named("objdump")}
    }});
    project.info("build_info.json", info);
    assert_eq!(project.tools(&[]).await.unwrap().0, special);

    // A toolchain that was removed: say so, and look beside nm.
    std::fs::remove_file(special.cppfilt.as_ref().unwrap()).unwrap();
    let (tools, notes) = project.tools(&[]).await.unwrap();
    assert_eq!(tools.cppfilt, Some(project.path("avr-c++filt")));
    assert_eq!(tools.objdump, special.objdump);
    assert!(
        notes[0].starts_with("WARNING: c++filt is not at"),
        "{notes:?}"
    );

    let error = project.tools(&["--cppfilt", "/gone/c++filt"]).await.err();
    assert!(error.unwrap().to_string().contains("--cppfilt"));
}

#[tokio::test]
async fn an_explicit_nm_selects_its_whole_toolchain() {
    let project = Project::new();
    let avr = project.toolchain("avr-");
    let wrong = json!({"uno": {"aliases": {"nm": "x-nm", "objdump": "x-objdump"}}});
    let info = project.info("build_info.json", wrong);
    let nm = project.path("avr-nm");
    let (tools, notes) = project
        .tools(&["--nm", &nm.display_slash(), "--build-info", &info])
        .await
        .unwrap();
    assert_eq!(
        tools,
        Tools {
            nm: Some(nm),
            ..avr
        }
    );
    assert_eq!(notes, Vec::<String>::new());

    let error = project.tools(&["--nm", "/gone/nm"]).await.err().unwrap();
    assert!(error.to_string().contains("--nm"), "{error}");
}

#[test]
fn the_current_directory_is_the_default_input() {
    assert_eq!(parse(&[]).input, ".");
    assert_eq!(parse(&["-e", "uno", "blink"]).input, "blink");
}
