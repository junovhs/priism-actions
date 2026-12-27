use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
const UNIT: &str = "priism-actions.service";
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME required"))
}
fn root() -> PathBuf {
    home().join(".local/state/priism-actions")
}
fn windows() -> PathBuf {
    home().join(".config/priism-actions/windows")
}
fn save<T: Serialize>(name: &str, obj: &T) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(root()).map_err(err)?;
    serde_json::to_writer(&mut f, obj).map_err(|e| e.to_string())?;
    f.as_file().sync_all().map_err(err)?;
    f.persist(root().join(name)).map_err(|e| e.to_string())?;
    Ok(())
}
fn load<T: serde::de::DeserializeOwned + Default>(name: &str) -> Result<T> {
    match fs::read(root().join(name)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("Cannot read {name}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(err(e)),
    }
}
#[derive(Default, Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub scope: String,
    pub level: usize,
    pub scripts: bool,
    identity: String,
}
#[derive(Default, Serialize, Deserialize, Clone, Debug)]
struct Repo {
    id: String,
    name: String,
    sha: String,
    private: bool,
}
#[derive(Default, Serialize, Deserialize, Clone)]
struct Item {
    repo: Repo,
    done: String,
    queued: u64,
    retry: u64,
    attempt: u32,
    manual: String,
}
#[derive(Default, Serialize, Deserialize)]
struct Record {
    name: String,
    platform: String,
    sha: String,
    #[serde(default)]
    stage: Stage,
    passed: bool,
    log: String,
    time: u64,
}
#[derive(Default, Serialize, Deserialize)]
struct Board {
    identity: String,
    scope: String,
    items: BTreeMap<String, Item>,
    history: Vec<Record>,
    last: u64,
    error: String,
    active: String,
    next: u64,
}
impl Board {
    fn reconcile(&mut self, projects: Vec<Repo>, time: u64) {
        let first = self.last == 0;
        let mut old = std::mem::take(&mut self.items);
        for repo in projects {
            let mut item = old.remove(&repo.id).unwrap_or_default();
            if first {
                item.done = repo.sha.clone()
            }
            if item.repo.sha != repo.sha {
                // Manual approvals belong to the selected revision only.
                item.manual.clear();
                item.attempt = 0;
                item.retry = 0;
                if item.done == repo.sha {
                    item.queued = 0
                } else if item.queued == 0 {
                    item.queued = time
                }
            }
            item.repo = repo;
            self.items.insert(item.repo.id.clone(), item);
        }
        self.last = time;
        self.error.clear();
    }
    fn ready(&self, t: u64) -> Option<Item> {
        self.items
            .values()
            .filter(|i| i.queued != 0 && i.retry <= t)
            .min_by_key(|i| (i.manual.is_empty(), i.queued))
            .cloned()
    }
    fn finish(&mut self, item: Item, result: Result<Run>, t: u64) {
        self.active.clear();
        let row = self.items.get_mut(&item.repo.id).unwrap();
        let platform = if item.manual == "windows" {
            "Windows"
        } else {
            "Linux"
        };
        let (stage, passed, log) = match result {
            Ok(r) => (r.stage, r.passed, r.log),
            Err(e) if item.attempt < 3 && platform == "Linux" => {
                row.attempt += 1;
                row.retry = t + 30 * 2u64.pow(item.attempt);
                self.error = format!("{} · {e} Retrying shortly.", item.repo.name);
                return;
            }
            Err(e) => (Stage::Setup, false, e),
        };
        row.done = item.repo.sha.clone();
        row.queued = 0;
        row.retry = 0;
        row.attempt = 0;
        row.manual.clear();
        self.history.insert(
            0,
            Record {
                name: item.repo.name,
                sha: item.repo.sha,
                stage,
                passed,
                log,
                time: t,
                platform: platform.into(),
            },
        );
        self.history.truncate(12);
    }
}
fn discover(scope: &str) -> Result<(String, Vec<Repo>)> {
    let owner = scope.split('/').next().unwrap_or_default();
    if !valid(&format!("{owner}/x")) || (scope.contains('/') && !valid(scope)) {
        return Err("Enter a GitHub owner or owner/repository.".into());
    }
    let mut cursor = String::new();
    let mut projects = vec![];
    let mut identity = String::new();
    loop {
        let mut cmd = Command::new("timeout");
        cmd.args([
            "45",
            "gh",
            "api",
            "--hostname",
            "github.com",
            "graphql",
            "-f",
            &format!("query={}", include_str!("discover.graphql")),
            "-f",
            &format!("owner={owner}"),
        ]);
        if !cursor.is_empty() {
            cmd.args(["-f", &format!("cursor={cursor}")]);
        }
        let out = cmd.output().map_err(err)?;
        if !out.status.success() {
            return Err(
                "Cannot list repositories. Check GitHub access, owner and connection.".into(),
            );
        }
        let doc: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
        let viewer = doc["data"]["viewer"]["login"]
            .as_str()
            .ok_or("Sign in again")?;
        let account = &doc["data"]["repositoryOwner"];
        if !viewer.eq_ignore_ascii_case(owner) && account["viewerIsAMember"] != true {
            return Err("Choose your own account or an organization you belong to.".into());
        }
        let key = format!(
            "{viewer}/{}",
            account["id"].as_str().ok_or("Unknown owner")?
        );
        if !identity.is_empty() && identity != key {
            return Err("Account changed during discovery.".into());
        }
        identity = key;
        let page = &account["repositories"];
        for n in page["nodes"]
            .as_array()
            .ok_or("Incomplete repository list")?
        {
            let Some(sha) = n["defaultBranchRef"]["target"]["oid"].as_str() else {
                continue;
            };
            let name = n["nameWithOwner"].as_str().ok_or("Invalid repository")?;
            if n["viewerPermission"] != "ADMIN"
                || !valid(name)
                || !name.split('/').next().unwrap().eq_ignore_ascii_case(owner)
                || (scope.contains('/') && !scope.eq_ignore_ascii_case(name))
            {
                continue;
            }
            projects.push(Repo {
                id: n["id"].as_str().ok_or("Missing repository ID")?.into(),
                name: name.into(),
                sha: sha.into(),
                private: n["isPrivate"] == true,
            });
        }
        if page["pageInfo"]["hasNextPage"] != true {
            break;
        }
        cursor = page["pageInfo"]["endCursor"]
            .as_str()
            .ok_or("Missing GitHub page")?
            .to_owned();
    }
    if projects.is_empty() {
        return Err("No active, non-fork repositories with admin access found.".into());
    }
    Ok((identity, projects))
}
fn ctl(args: &[&str]) -> Result<()> {
    let result = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(err)?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).trim().into());
    }
    Ok(())
}
fn init() -> Result<()> {
    fs::create_dir_all(root()).map_err(err)?;
    fs::set_permissions(root(), fs::Permissions::from_mode(0o700)).map_err(err)
}
fn enable(scope: String, level: usize, scripts: bool) -> Result<()> {
    if level > 2 {
        return Err("Invalid budget".into());
    }
    init()?;
    let (identity, projects) = discover(&scope)?;
    let config = Config {
        scope,
        identity,
        level,
        scripts,
    };
    let exe = std::env::current_exe().map_err(err)?;
    let path = exe.to_str().ok_or("Invalid install path")?;
    if path.contains(['\n', '\r', '"', '%', '$', '\\']) {
        return Err("Unsupported installation path".into());
    }
    let units = home().join(".config/systemd/user");
    fs::create_dir_all(&units).map_err(err)?;
    let file = units.join(UNIT);
    if file.exists()
        && !fs::read_to_string(&file)
            .map_err(err)?
            .contains("# Managed by Priism Actions")
    {
        return Err("A different service already uses this name.".into());
    }
    if file.exists() {
        ctl(&["stop", UNIT])?
    }
    let mut board = read_board(&config)?;
    if board
        .items
        .values()
        .any(|i| i.manual == "windows" && board.active == i.repo.name)
    {
        if let Some(item) = board
            .items
            .values()
            .find(|i| i.repo.name == board.active)
            .cloned()
        {
            board.finish(
                item,
                Err("Windows job interrupted. Review the guest before running again.".into()),
                now(),
            );
        }
    }
    board.reconcile(projects, now());
    board.active.clear();
    save("board.json", &board)?;
    save("config.json", &config)?;
    fs::write(file,format!("# Managed by Priism Actions\n[Unit]\nDescription=Priism Actions background checks\n[Service]\nExecStart=\"{path}\" --worker\nRestart=on-failure\nRestartSec=15\nUMask=0077\n[Install]\nWantedBy=default.target\n")).map_err(err)?;
    ctl(&["daemon-reload"])?;
    ctl(&["enable", "--now", UNIT])
}
fn read_board(config: &Config) -> Result<Board> {
    let mut board: Board = load("board.json")?;
    if board.identity != config.identity || board.scope != config.scope {
        board = Board {
            scope: config.scope.clone(),
            identity: config.identity.clone(),
            ..Board::default()
        }
    }
    Ok(board)
}
fn request(id: &str, platform: &str) -> Result<()> {
    if !matches!(platform, "linux" | "windows" | "refresh") {
        return Err("Invalid platform".into());
    }
    if platform == "windows" && !windows().is_file() {
        return Err("Windows adapter missing".into());
    }
    let (id, expected) = id.split_once(':').unwrap_or((id, ""));
    let mut sha = String::new();
    if platform != "refresh" {
        let b: Board = load("board.json")?;
        let item = b.items.get(id).ok_or("Refresh your repository list.")?;
        sha = item.repo.sha.clone();
        if !expected.is_empty() && expected != sha {
            return Err("Commit changed. Review the new revision.".into());
        }
    }
    if ctl(&["is-active", "--quiet", UNIT]).is_err() {
        return Err("Go online first.".into());
    }
    save(
        &format!(
            "request-{}-{platform}",
            if platform == "refresh" { "all" } else { id }
        ),
        &(id, platform, sha),
    )
}
fn worker() -> Result<()> {
    let c: Config = load("config.json")?;
    let mut b = read_board(&c)?;
    if let Some(item) = b
        .items
        .values()
        .find(|i| i.manual == "windows" && i.repo.name == b.active)
        .cloned()
    {
        b.finish(
            item,
            Err("Interrupted. Check the guest before running again.".into()),
            now(),
        );
    }
    b.active.clear();
    b.next = 0;
    save("board.json", &b)?;
    let mut failures = 0u32;
    loop {
        let mut requests = vec![];
        for f in fs::read_dir(root()).map_err(err)?.flatten() {
            let file = f.file_name().to_string_lossy().into_owned();
            if !file.starts_with("request-") {
                continue;
            }
            let (id, p, sha): (String, String, String) = load(&file)?;
            if p == "refresh" {
                b.next = 0
            } else if let Some(i) = b.items.get_mut(&id).filter(|i| i.repo.sha == sha) {
                if !i.manual.is_empty() && i.manual != p {
                    continue;
                }
                i.manual = p;
                i.retry = 0;
                i.queued = now();
                i.attempt = 0;
            }
            requests.push(f.path());
        }
        if !requests.is_empty() {
            save("board.json", &b)?;
            for path in requests {
                fs::remove_file(path).map_err(err)?
            }
        }
        if now() >= b.next {
            match discover(&c.scope) {
                Ok((identity, repos)) if identity == c.identity => {
                    b.reconcile(repos, now());
                    failures = 0;
                    b.next = now() + 60
                }
                e => {
                    failures = (failures + 1).min(5);
                    b.error = e
                        .err()
                        .unwrap_or_else(|| "Account changed. Reconnect to continue.".into());
                    b.next = now() + 15 * 2u64.pow(failures)
                }
            }
            save("board.json", &b)?;
        }
        if failures == 0 {
            if let Some(item) = b.ready(now()) {
                b.active = item.repo.name.clone();
                b.error.clear();
                save("board.json", &b)?;
                let script = item.manual == "linux" || (c.scripts && item.repo.private);
                let result = run_at(
                    &item.repo.name,
                    &item.repo.sha,
                    c.level,
                    script,
                    if item.manual == "windows" {
                        Some(windows())
                    } else {
                        None
                    },
                );
                b.finish(item, result, now());
                save("board.json", &b)?;
                continue;
            }
        }
        std::thread::sleep(Duration::from_secs(2))
    }
}
#[tauri::command]
pub async fn status() -> Result<Value> {
    let c: Config = load("config.json")?;
    let b = read_board(&c)?;
    Ok(
        serde_json::json!({"config":c,"board":b,"online":ctl(&["is-active","--quiet",UNIT]).is_ok(),"windows":windows().is_file()}),
    )
}
#[tauri::command]
pub async fn control(action: String, scope: String, level: usize, scripts: bool) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || match action.as_str() {
        "start" => enable(scope, level, scripts),
        "stop" => ctl(&["disable", "--now", UNIT]),
        p => request(&scope, p),
    })
    .await
    .map_err(|e| e.to_string())?
}
pub fn cli(args: &[String]) -> Option<Result<()>> {
    match args.first()?.as_str() {
        "--worker" => Some(worker()),
        "--enable" => Some(enable(args.get(1).cloned().unwrap_or_default(), 0, true)),
        "--pause" => Some(ctl(&["disable", "--now", UNIT])),
        "--queue" => Some((|| {
            let b: Board = load("board.json")?;
            let item = b
                .items
                .values()
                .find(|i| Some(&i.repo.name) == args.get(1))
                .ok_or("Unknown project")?;
            request(
                &item.repo.id,
                args.get(2).map(String::as_str).unwrap_or("linux"),
            )
        })()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn repo(id: &str, sha: &str) -> Repo {
        Repo {
            id: id.into(),
            name: format!("owner/{id}"),
            sha: sha.into(),
            private: true,
        }
    }
    #[test]
    fn baseline_then_latest_only() {
        let mut b = Board::default();
        b.reconcile((0..250).map(|i| repo(&i.to_string(), "old")).collect(), 1);
        assert!(b.ready(2).is_none());
        b.reconcile(vec![repo("4", "next"), repo("2", "old")], 3);
        b.reconcile(vec![repo("4", "latest"), repo("2", "old")], 4);
        assert_eq!(b.items.len(), 2);
        let queued = b.ready(5).unwrap();
        assert_eq!(queued.repo.sha, "latest");
        assert_eq!(queued.queued, 3);
        b.finish(
            queued,
            Ok(Run {
                stage: Stage::Tests,
                passed: false,
                log: "test failed".into(),
                sha: "latest".into(),
            }),
            6,
        );
        b.reconcile(vec![repo("4", "latest")], 7);
        assert!(b.ready(7).is_none());
        assert_eq!(b.history[0].stage, Stage::Tests);
        assert!(!b.history[0].passed);
        let mut legacy = serde_json::to_value(&b.history[0]).unwrap();
        legacy.as_object_mut().unwrap().remove("stage");
        let restored: Record = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.stage, Stage::Unknown);
    }
    #[test]
    fn restart_retries_then_recovers() {
        let mut b = Board::default();
        b.reconcile(vec![repo("a", "1")], 1);
        b.reconcile(vec![repo("b", "1")], 2);
        b.finish(b.ready(2).unwrap(), Err("offline".into()), 2);
        let mut b: Board = serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap();
        assert!(b.ready(20).is_none());
        assert!(b.ready(32).is_some());
        b.reconcile(vec![repo("b", "2")], 22);
        assert_eq!(b.ready(22).unwrap().attempt, 0)
    }
    #[test]
    fn trust_is_revision_specific() {
        let mut b = Board::default();
        b.reconcile(vec![repo("a", "1")], 1);
        let i = b.items.get_mut("a").unwrap();
        i.queued = 2;
        i.manual = "windows".into();
        b.reconcile(vec![repo("a", "2")], 3);
        assert!(b.ready(3).unwrap().manual.is_empty());
        b.reconcile(vec![repo("a", "1")], 4);
        assert!(b.ready(4).is_none());
    }
}
