use super::*;
use std::thread::{self, JoinHandle};

fn execute_item(item: Item, config: Config) -> Result<Run> {
    let script = item.manual == "linux" || (config.scripts && item.repo.private);
    let guest = (item.manual == "windows").then(windows);
    run_at(&item.repo.name, &item.repo.sha, config.level, script, guest)
}

pub(super) fn run() -> Result<()> {
    let lock = fs::File::create(root().join("worker.lock")).map_err(err)?;
    lock.try_lock()
        .map_err(|e| format!("Cannot acquire worker lock: {e}"))?;
    let c: Config = load("config.json")?;
    let mut b = read_board(&c)?;
    b.recover(now());
    save("board.json", &b)?;
    let mut failures = 0u32;
    let mut job: Option<JoinHandle<Result<Run>>> = None;
    loop {
        if job.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = job
                .take()
                .unwrap()
                .join()
                .map_err(|_| "Job thread stopped")?;
            let item = b.running.take().ok_or("Missing active job")?;
            b.finish(item, result, now());
            save("board.json", &b)?;
        }
        let mut requests = vec![];
        for f in fs::read_dir(root()).map_err(err)?.flatten() {
            let file = f.file_name().to_string_lossy().into_owned();
            if !file.starts_with("request-") {
                continue;
            }
            let (id, p, sha): (String, String, String) = load(&file)?;
            if p != "refresh" && b.running.as_ref().is_some_and(|job| job.repo.id == id) {
                continue;
            }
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
                Ok(scan) if scan.identity == c.identity => {
                    b.apply_scan(scan, now());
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
                b.start(item.clone());
                save("board.json", &b)?;
                let config = c.clone();
                job = Some(thread::spawn(move || execute_item(item, config)));
            }
        }
        thread::sleep(Duration::from_secs(2))
    }
}
