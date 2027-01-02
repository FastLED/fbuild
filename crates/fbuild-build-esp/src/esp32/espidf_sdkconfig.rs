//! Sketch-side `sdkconfig` inputs of the delegated ESP-IDF build
//! (FastLED/fbuild#1880). Both are fbuild extensions, not PlatformIO behaviour:
//!
//! - `sdkconfig.defaults` and `sdkconfig.defaults.<chip>` may live in the
//!   project root or beside the sketch, in the `main` component directory.
//! - One source file directly in that directory may open with an
//!   `// @sdkconfig` ... `// @end-sdkconfig` comment block.
//!
//! Neither writes to a user file: fbuild passes them to IDF through
//! `SDKCONFIG_DEFAULTS`, whose last assignment of an option wins.

use std::path::Path;

use fbuild_core::path::NormalizedPath;
use fbuild_core::{FbuildError, Result};

const BLOCK_START: &str = "@sdkconfig";
const BLOCK_END: &str = "@end-sdkconfig";
const SOURCE_EXTENSIONS: [&str; 3] = ["ino", "c", "cpp"];
/// The generated `SDKCONFIG_DEFAULTS` entry holding the block's options.
const BLOCK_DEFAULTS_FILE: &str = "sdkconfig.defaults.sketch";

/// The user's `SDKCONFIG_DEFAULTS` entries, lowest precedence first.
#[derive(Debug, Default)]
pub(super) struct SketchSdkconfig {
    files: Vec<NormalizedPath>,
    /// True when IDF would not find these files on its own.
    explicit: bool,
}

impl SketchSdkconfig {
    /// Collect the defaults files, and write the sketch's block into
    /// `defaults_dir` when it has one.
    pub(super) fn collect(
        project_dir: &NormalizedPath,
        chip: &str,
        defaults_dir: &NormalizedPath,
    ) -> Result<Self> {
        let sketch_dir = project_dir.join("main");
        let mut found = Self::default();
        for name in [
            "sdkconfig.defaults".to_string(),
            format!("sdkconfig.defaults.{chip}"),
        ] {
            let root = project_dir.join(&name);
            let sketch = sketch_dir.join(&name);
            match (root.as_path().is_file(), sketch.as_path().is_file()) {
                (true, true) => {
                    return Err(FbuildError::ConfigError(format!(
                        "{name} found in both {project_dir} and {sketch_dir}; keep one"
                    )));
                }
                (true, false) => found.files.push(root),
                (false, true) => {
                    found.files.push(sketch);
                    found.explicit = true;
                }
                (false, false) => {}
            }
        }
        if let Some((source, options)) = find_block(sketch_dir.as_path())? {
            let path = defaults_dir.join(BLOCK_DEFAULTS_FILE);
            let text = format!(
                "# Written by fbuild from {source}.\n{}\n",
                options.join("\n")
            );
            std::fs::create_dir_all(defaults_dir.as_path())
                .and_then(|()| std::fs::write(path.as_path(), text))
                .map_err(|error| FbuildError::Other(format!("writing {path}: {error}")))?;
            found.files.push(path);
            found.explicit = true;
        }
        Ok(found)
    }

    /// The `SDKCONFIG_DEFAULTS` value, or `None` when IDF's own lookup already
    /// finds everything.
    ///
    /// Setting the variable replaces that lookup, and IDF aborts on an entry
    /// that does not exist, so the list is complete and holds existing files.
    /// `family` is fbuild's silicon-family entry; it goes first so the user's
    /// files outrank it.
    pub(super) fn env_value(&self, family: Option<&NormalizedPath>) -> Option<String> {
        (self.explicit || family.is_some()).then(|| {
            family
                .into_iter()
                .chain(&self.files)
                .map(NormalizedPath::to_string)
                .collect::<Vec<_>>()
                .join(";")
        })
    }
}

/// The warning for a sketch whose block this build does not read. Sketches are
/// shared across boards, so a block is never an error outside ESP-IDF.
pub(super) fn ignored_block_warning(sketch_dir: &Path, framework: &str) -> Option<String> {
    let source = sources(sketch_dir)
        .ok()?
        .into_iter()
        .find(|(_, text)| leading_comments(text).any(|(_, comment)| comment == BLOCK_START))?
        .0;
    Some(format!(
        "{source}: {BLOCK_START} ignored: framework={framework}"
    ))
}

/// The one block among the source files directly in `sketch_dir`.
fn find_block(sketch_dir: &Path) -> Result<Option<(NormalizedPath, Vec<String>)>> {
    let mut found: Option<(NormalizedPath, Vec<String>)> = None;
    for (path, text) in sources(sketch_dir)? {
        let Some(options) = parse_block(&text, &path)? else {
            continue;
        };
        if let Some((first, _)) = &found {
            return Err(FbuildError::ConfigError(format!(
                "{BLOCK_START} blocks in both {first} and {path}; keep one"
            )));
        }
        found = Some((path, options));
    }
    Ok(found)
}

/// The top-level source files of `sketch_dir` in name order. A project without
/// that directory has none.
fn sources(sketch_dir: &Path) -> Result<Vec<(NormalizedPath, String)>> {
    if !sketch_dir.is_dir() {
        return Ok(Vec::new());
    }
    let read_error = |path: &Path, error: std::io::Error| {
        FbuildError::Other(format!("reading {}: {error}", path.display()))
    };
    let mut files = Vec::new();
    for entry in std::fs::read_dir(sketch_dir).map_err(|e| read_error(sketch_dir, e))? {
        let path = entry.map_err(|e| read_error(sketch_dir, e))?.path();
        let is_source = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| SOURCE_EXTENSIONS.contains(&extension));
        if is_source && path.is_file() {
            // Comments may hold any encoding; the options themselves are ASCII.
            let bytes = std::fs::read(&path).map_err(|e| read_error(&path, e))?;
            files.push((
                NormalizedPath::new(&path),
                String::from_utf8_lossy(&bytes).into_owned(),
            ));
        }
    }
    files.sort_by_key(|(path, _)| path.to_string());
    Ok(files)
}

/// The `//` comments before the first line of code, with their line numbers
/// and with the marker and one space removed.
fn leading_comments(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .take_while(|(_, line)| line.is_empty() || line.starts_with("//"))
        .filter_map(|(line, text)| {
            let comment = text.strip_prefix("//")?;
            Some((line, comment.strip_prefix(' ').unwrap_or(comment)))
        })
}

/// The options of the file's block, as Kconfig text.
fn parse_block(text: &str, path: &NormalizedPath) -> Result<Option<Vec<String>>> {
    let error =
        |line: usize, message: &str| FbuildError::ConfigError(format!("{path}:{line}: {message}"));
    let mut comments = leading_comments(text);
    let Some((start, _)) = comments.find(|(_, comment)| *comment == BLOCK_START) else {
        return Ok(None);
    };
    let mut keys = std::collections::HashSet::new();
    let mut options = Vec::new();
    loop {
        let Some((line, body)) = comments.next() else {
            return Err(error(start, "@sdkconfig without @end-sdkconfig"));
        };
        if body == BLOCK_END {
            break;
        }
        if let Some(key) = option_key(body) {
            if !keys.insert(key) {
                return Err(error(line, &format!("{key} is set twice")));
            }
            options.push(body.to_string());
        } else if !body.is_empty() && !body.starts_with('#') {
            return Err(error(
                line,
                "expected CONFIG_NAME=value or # CONFIG_NAME is not set",
            ));
        }
    }
    if let Some((line, _)) = comments.find(|(_, comment)| *comment == BLOCK_START) {
        return Err(error(line, "a second @sdkconfig block; keep one"));
    }
    Ok(Some(options))
}

/// The option a Kconfig line sets or unsets.
fn option_key(line: &str) -> Option<&str> {
    let key = match line.strip_prefix("# ") {
        Some(unset) => unset.strip_suffix(" is not set")?,
        None => line.split_once('=')?.0,
    };
    let name = key.strip_prefix("CONFIG_")?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then_some(key)
}

#[cfg(test)]
#[path = "espidf_sdkconfig_tests.rs"]
mod espidf_sdkconfig_tests;
