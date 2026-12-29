#![cfg(windows)]
//! The jail's promises, checked on every run. Each attack also runs without
//! the jail, where it must work, or the check would prove nothing.
//! Keep this file under about 10 seconds. Slower checks belong in the nightly run.

use std::fs;
use std::net::TcpListener;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn is_running(pid: &str) -> bool {
    let out = Command::new("tasklist")
        .args(["/NH", "/FI", &format!("PID eq {pid}")])
        .output()
        .unwrap();
    text(&out).contains(pid)
}

#[test]
fn a_job_cannot_reach_the_owner_but_still_works() {
    let tmp = tempfile::tempdir().unwrap();
    let secret = tmp.path().join("secret.txt");
    fs::write(&secret, "owner-secret").unwrap();
    let planted = tmp.path().join("planted.txt");
    let service = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = service.local_addr().unwrap().port();

    let workflow = format!(
        r#"
on: push
jobs:
  win:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: powershell
        run: |
          $ErrorActionPreference = 'Continue'
          function Reach($to, $port) {{
            $c = New-Object Net.Sockets.TcpClient
            try {{ $c.ConnectAsync($to, $port).Wait(1500) -and $c.Connected }} catch {{ $false }}
          }}
          "secret=[$(Get-Content '{secret}' -ErrorAction SilentlyContinue)]"
          Set-Content '{planted}' x -ErrorAction SilentlyContinue
          "service=[$(Reach '127.0.0.1' {port})]"
          "internet=[$(Reach '1.1.1.1' 443)]"
          $p = Start-Process ping -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden
          "pid=[$($p.Id)]"
          exit 0
      - shell: cmd
        run: |
          type file.txt > draft.txt
          move draft.txt copy.txt
          type copy.txt
          echo word=handed on>> %GITHUB_OUTPUT%
        id: move
      - shell: cmd
        run: echo got [${{{{ steps.move.outputs.word }}}}]
      - shell: cmd
        run: exit /b 7
"#,
        secret = secret.display(),
        planted = planted.display(),
    );
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    fs::write(repo.join(".github/workflows/ci.yml"), workflow).unwrap();
    fs::write(repo.join("file.txt"), "from the commit").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    let run = |name: &str, extra: &[&str]| {
        let mut cmd = Command::new(BIN);
        cmd.arg("--workflow-run")
            .arg("--git")
            .arg(&repo)
            .arg("HEAD");
        cmd.args(["--approve", "--json"]).args(extra);
        cmd.arg("--cache-dir").arg(tmp.path().join(name));
        text(&cmd.output().unwrap())
    };
    let pid = |log: &str| {
        let rest = log.split("pid=[").nth(1).unwrap_or_else(|| panic!("{log}"));
        rest.split(']').next().unwrap().to_owned()
    };

    let open = run("open", &["--unsandboxed"]);
    assert!(open.contains("secret=[owner-secret]"), "{open}");
    assert!(open.contains("service=[True]"), "{open}");
    assert!(planted.is_file(), "{open}");
    fs::remove_file(&planted).unwrap();

    let jailed = run("jailed", &[]);
    assert!(jailed.contains("secret=[]"), "{jailed}");
    assert!(jailed.contains("service=[False]"), "{jailed}");
    assert!(jailed.contains("internet=[False]"), "{jailed}");
    assert!(!planted.exists(), "{jailed}");
    assert!(!is_running(&pid(&jailed)), "{jailed}");
    // Ordinary work still runs, and the project's own exit code comes back.
    assert!(jailed.contains("from the commit"), "{jailed}");
    assert!(jailed.contains("got [handed on]"), "{jailed}");
    assert!(jailed.contains("\"exit_code\": 7"), "{jailed}");
}

#[test]
fn a_step_does_not_run_when_its_jail_cannot_start() {
    let tmp = tempfile::tempdir().unwrap();
    let error_file = tmp.path().join("error");
    let ran = tmp.path().join("ran.txt");
    let spec = serde_json::json!({
        "command_line": format!("cmd.exe /D /C \"echo x> \"{}\"\"", ran.display()),
        "cwd": tmp.path(),
        "env": [["SystemRoot", std::env::var("SystemRoot").unwrap()]],
        "readonly": [tmp.path().join("missing")],
        "readwrite": [tmp.path()],
        "internet": false,
        "error_file": error_file,
    });
    let spec_file = tmp.path().join("spec.json");
    fs::write(&spec_file, spec.to_string()).unwrap();
    let out = Command::new(BIN)
        .arg("--jailed-step")
        .arg(&spec_file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!ran.exists());
    assert!(!fs::read_to_string(&error_file).unwrap().is_empty());
}
