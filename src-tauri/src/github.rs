//! One bounded GitHub CLI transport shared by discovery and archive downloads.
use super::{err, Result};
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub fn command() -> Command {
    #[cfg(target_os = "macos")]
    for path in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        if std::path::Path::new(path).is_file() {
            return Command::new(path);
        }
    }
    // An app that was open during the install still has the old PATH.
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("ProgramFiles") {
        let path = std::path::Path::new(&dir).join(r"GitHub CLI\gh.exe");
        if path.is_file() {
            return Command::new(path);
        }
    }
    Command::new("gh")
}

const ACTIONS_RUN_JSON_FIELDS: &str =
    "databaseId,workflowName,event,headSha,headBranch,status,conclusion,createdAt,updatedAt,startedAt,url,jobs";

pub fn api(args: &[&str], timeout: u64) -> Result<Vec<u8>> {
    download(args, timeout, 8 << 20, Vec::new())
}

pub fn view_actions_run(repo: &str, run_id: u64) -> Result<Vec<u8>> {
    if !super::valid(repo) {
        return Err("Invalid repository. Expected owner/repository.".into());
    }
    let run_id_str = run_id.to_string();
    let args = [
        "run",
        "view",
        run_id_str.as_str(),
        "--repo",
        repo,
        "--json",
        ACTIONS_RUN_JSON_FIELDS,
    ];
    run_bounded(&args, 30, 8 << 20, Vec::new())
}

pub fn download<W: Write + Send + 'static>(
    args: &[&str],
    seconds: u64,
    limit: u64,
    destination: W,
) -> Result<W> {
    let mut full_args = Vec::with_capacity(args.len() + 3);
    full_args.extend_from_slice(&["api", "--hostname", "github.com"]);
    full_args.extend_from_slice(args);
    run_bounded(&full_args, seconds, limit, destination)
}

fn run_bounded<W: Write + Send + 'static>(
    args: &[&str],
    seconds: u64,
    limit: u64,
    mut destination: W,
) -> Result<W> {
    let mut cmd = command();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW for background calls.
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "GitHub CLI is not installed.".to_string(),
            _ => format!("Cannot start GitHub CLI. {e}"),
        })?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut bounded = (&mut stdout).take(limit);
        io::copy(&mut bounded, &mut destination).map_err(err)?;
        if stdout.read(&mut [0]).map_err(err)? != 0 {
            return Err("GitHub response exceeded the size limit.".into());
        }
        Ok(destination)
    });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result
                    .err()
                    .map(err)
                    .unwrap_or_else(|| "GitHub request timed out.".into()));
            }
        }
    };
    let output = reader.join().map_err(|_| "Cannot read GitHub response.")?;
    if !status.success() {
        return Err("GitHub unavailable. Check sign-in, access and connection.".into());
    }
    output
}
