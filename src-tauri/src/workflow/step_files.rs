//! The files a step writes to hand values on: `GITHUB_OUTPUT`, `GITHUB_ENV`,
//! `GITHUB_PATH` and `GITHUB_STEP_SUMMARY`.
//!
//! A step controls everything here, so the runner only follows plain files in the
//! folder it made for that one step, and only up to a size limit.
//!
//! The approach follows wrkflw (https://github.com/bahdotsh/wrkflw), MIT License,
//! Copyright (c) 2025 Gokul. See NOTICE.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const MAX_BYTES: u64 = 1024 * 1024;

/// The variable that names each file, and the file.
pub const FILES: [(&str, &str); 4] = [
    ("GITHUB_OUTPUT", "output"),
    ("GITHUB_ENV", "env"),
    ("GITHUB_PATH", "path"),
    ("GITHUB_STEP_SUMMARY", "summary"),
];

/// What a step handed on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepUpdates {
    pub outputs: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub path: Vec<String>,
    pub summary: String,
}

/// A new folder for each step. Its random name means an earlier step cannot have put a
/// link in its place.
pub struct StepFiles {
    dir: TempDir,
}

impl StepFiles {
    pub fn create(parent: &Path) -> Result<Self, String> {
        let fail = |e: std::io::Error| format!("Failed to create the step's files: {e}");
        let dir = tempfile::Builder::new()
            .prefix("step-files-")
            .tempdir_in(parent)
            .map_err(fail)?;
        for (_, file) in FILES {
            fs::write(dir.path().join(file), "").map_err(fail)?;
        }
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Reads the files once the step has ended. An error is the step's own mistake.
    pub fn read(self) -> Result<StepUpdates, String> {
        let mut env = parse_values(&self.text("GITHUB_ENV", "env")?, "GITHUB_ENV")?;
        // The runner's own variables stay as they are, as on GitHub.
        env.retain(|name, _| {
            let name = name.to_ascii_uppercase();
            !name.starts_with("GITHUB_") && !name.starts_with("RUNNER_") && name != "NODE_OPTIONS"
        });
        Ok(StepUpdates {
            outputs: parse_values(&self.text("GITHUB_OUTPUT", "output")?, "GITHUB_OUTPUT")?,
            env,
            path: self
                .text("GITHUB_PATH", "path")?
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
            summary: self.text("GITHUB_STEP_SUMMARY", "summary")?,
        })
    }

    fn text(&self, variable: &str, file: &str) -> Result<String, String> {
        let path = self.dir.path().join(file);
        let plain = |p: &PathBuf| {
            // A link anywhere on the way would lead to a file the job cannot read itself.
            let parent = fs::symlink_metadata(self.dir.path()).ok()?;
            let real = fs::canonicalize(p).ok()?;
            let expected = fs::canonicalize(self.dir.path().parent()?)
                .ok()?
                .join(self.dir.path().file_name()?)
                .join(file);
            let meta = fs::symlink_metadata(p).ok()?;
            (parent.is_dir() && meta.is_file() && real == expected).then_some(meta.len())
        };
        let Some(size) = plain(&path) else {
            // Deleting the file hands nothing on.
            return match fs::symlink_metadata(&path) {
                Err(_) => Ok(String::new()),
                Ok(_) => Err(format!("{variable} was replaced by something else.")),
            };
        };
        if size > MAX_BYTES {
            return Err(format!("{variable} is larger than 1 MiB."));
        }
        let mut text = Vec::new();
        fs::File::open(&path)
            .and_then(|f| f.take(MAX_BYTES).read_to_end(&mut text))
            .map_err(|e| format!("Failed to read {variable}: {e}"))?;
        let text = String::from_utf8(text).map_err(|_| format!("{variable} is not UTF-8 text."))?;
        Ok(text.trim_start_matches('\u{feff}').to_owned())
    }
}

/// `name=value` lines, and `name<<END` blocks that run up to a line that says `END`.
fn parse_values(text: &str, variable: &str) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.is_empty() {
            continue;
        }
        let block = line.find("<<");
        let equals = line.find('=');
        let (name, value) = match (equals, block) {
            (Some(e), b) if b.is_none_or(|b| e < b) => (&line[..e], line[e + 1..].to_owned()),
            (_, Some(b)) => {
                let end = &line[b + 2..];
                let mut body = Vec::new();
                loop {
                    match lines.next() {
                        Some(l) if l == end => break,
                        Some(l) => body.push(l),
                        None => {
                            return Err(format!(
                                "{variable} has a value that never ends: '{end}' is missing."
                            ))
                        }
                    }
                }
                (&line[..b], body.join("\n"))
            }
            _ => return Err(format!("{variable} has a line without '=': '{line}'.")),
        };
        if name.is_empty() {
            return Err(format!("{variable} has a value without a name."));
        }
        values.insert(name.to_owned(), value);
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_as_github_does() {
        let parent = tempfile::tempdir().unwrap();
        let files = StepFiles::create(parent.path()).unwrap();
        let text = "a=1=2\n\nmy-list<<END\none\ntwo=2\nEND\nb=x<<y\n";
        fs::write(files.path().join("output"), text).unwrap();
        fs::write(files.path().join("env"), "OK=1\nGITHUB_SHA=fake\n").unwrap();
        let updates = files.read().unwrap();
        assert_eq!(updates.outputs["a"], "1=2");
        assert_eq!(updates.outputs["my-list"], "one\ntwo=2");
        assert_eq!(updates.outputs["b"], "x<<y");
        assert_eq!(updates.env.into_keys().collect::<Vec<_>>(), ["OK"]);
        assert!(parse_values("a<<END\n1\n", "X").is_err());
        assert!(parse_values("just words\n", "X").is_err());
    }

    /// Otherwise a jailed step could have the runner read the owner's files for it.
    #[test]
    fn never_follows_a_link_out() {
        let parent = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        fs::write(private.path().join("output"), "key=secret").unwrap();
        let files = StepFiles::create(parent.path()).unwrap();
        fs::remove_dir_all(files.path()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(private.path(), files.path()).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([files.path(), private.path()])
            .output()
            .unwrap()
            .status
            .success());
        assert!(files.read().is_err());
        assert!(private.path().join("output").exists());
    }
}
