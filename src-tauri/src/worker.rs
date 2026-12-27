use super::*;
use std::thread::{self, JoinHandle};

fn execute_item(item: Item, config: Config) -> Result<Run> {
    let script =
        item.manual == "linux" || (item.manual.is_empty() && config.trust.allows(&item.repo));
    let guest = (item.manual == "windows").then(windows);
    run_at(&item.repo.name, &item.repo.sha, config.level, script, guest)
}

pub(super) fn run() -> Result<()> {
    let lock = fs::File::create(root().join("worker.lock")).map_err(err)?;
    lock.try_lock()
        .map_err(|e| format!("Cannot acquire worker lock: {e}"))?;
    let mut c: Config = load("config.json")?;
    let mut b = read_board(&c)?;
    b.recover(now());
    // A new session invalidates request files left by an earlier worker.
    let marker = tempfile::NamedTempFile::new_in(root()).map_err(err)?;
    b.session = marker
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    save("board.json", &b)?;
    let mut failures = 0u32;
    let mut job: Option<JoinHandle<Result<Run>>> = None;
    loop {
        #[cfg(not(target_os = "linux"))]
        if service::stop_requested() && job.is_none() {
            return Ok(());
        }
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
            if file == "request-all-refresh" {
                b.next = 0;
            } else {
                let bytes = fs::read(f.path()).map_err(err)?;
                let approval = serde_json::from_slice::<Request>(&bytes)
                    .map_err(|_| "Outdated request. Review the revision again.".to_string())
                    .and_then(|request| b.approve(request, now()));
                if let Err(message) = approval {
                    b.approval_notice = message;
                }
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
                    if c.trust.revoke_missing(&scan) {
                        save("config.json", &c)?;
                        b.approval_notice =
                            "Repository access changed. Review trusted repositories.".into();
                    }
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
        if b.expire_approvals(now()) {
            save("board.json", &b)?;
        }
        #[cfg(not(target_os = "linux"))]
        if service::stop_requested() {
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        if failures == 0 {
            if let Some(item) = b.ready(now()) {
                let Some(slot) = job_slot()? else {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                };
                b.start(item.clone());
                save("board.json", &b)?;
                let config = c.clone();
                job = Some(thread::spawn(move || {
                    let _slot = slot;
                    execute_item(item, config)
                }));
            }
        }
        thread::sleep(Duration::from_secs(2))
    }
}
