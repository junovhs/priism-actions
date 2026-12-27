use super::{err, valid, Repo, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

#[derive(Default)]
pub(super) struct Scan {
    pub identity: String,
    pub projects: Vec<Repo>,
    pub excluded: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    id: String,
    name_with_owner: String,
    is_archived: bool,
    is_fork: bool,
    is_private: bool,
    viewer_permission: Option<String>,
    default_branch_ref: Option<Branch>,
}

#[derive(Deserialize)]
struct Branch {
    target: Target,
}

#[derive(Deserialize)]
struct Target {
    oid: String,
}

impl Project {
    fn exclusion(&self) -> Option<&'static str> {
        if self.is_archived {
            Some("Archived")
        } else if self.is_fork {
            Some("Fork")
        } else if self.viewer_permission.as_deref() != Some("ADMIN") {
            Some("Admin access required")
        } else if self.default_branch_ref.is_none() {
            Some("No default branch")
        } else {
            None
        }
    }
}

pub(super) fn discover(scope: &str) -> Result<Scan> {
    scan_pages(scope, |owner, cursor| {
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
        if let Some(cursor) = cursor {
            cmd.args(["-f", &format!("cursor={cursor}")]);
        }
        let out = cmd.output().map_err(err)?;
        if !out.status.success() {
            return Err(
                "Cannot list repositories. Check GitHub access, owner and connection.".into(),
            );
        }
        serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
    })
}

fn scan_pages(
    scope: &str,
    mut fetch: impl FnMut(&str, Option<&str>) -> Result<Value>,
) -> Result<Scan> {
    let owner = scope.split('/').next().unwrap_or_default();
    if !valid(&format!("{owner}/x")) || (scope.contains('/') && !valid(scope)) {
        return Err("Enter a GitHub owner or owner/repository.".into());
    }
    let mut scan = Scan::default();
    let mut seen = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut cursor = None;
    loop {
        let doc = fetch(owner, cursor.as_deref())?;
        if !doc["errors"].is_null() {
            return Err("GitHub returned an incomplete scan. Retrying later.".into());
        }
        let viewer = doc["data"]["viewer"]["login"]
            .as_str()
            .ok_or("Sign in again")?;
        let account = &doc["data"]["repositoryOwner"];
        let login = account["login"].as_str().ok_or("Unknown owner")?;
        if !owner.eq_ignore_ascii_case(login) {
            return Err("Owner changed. Review the new owner before reconnecting.".into());
        }
        if !viewer.eq_ignore_ascii_case(owner) && account["viewerIsAMember"] != true {
            return Err("Choose your own account or an organization you belong to.".into());
        }
        let identity = format!(
            "{viewer}/{}",
            account["id"].as_str().ok_or("Unknown owner")?
        );
        if !scan.identity.is_empty() && scan.identity != identity {
            return Err("Account changed during discovery.".into());
        }
        scan.identity = identity;
        let page = &account["repositories"];
        let nodes = page["nodes"]
            .as_array()
            .ok_or("Incomplete repository list")?;
        for node in nodes {
            let project =
                Project::deserialize(node).map_err(|_| "Incomplete repository details")?;
            let name = &project.name_with_owner;
            if !seen.insert(project.id.clone()) {
                return Err("Repository list changed during discovery. Retrying.".into());
            }
            if !valid(name) || !name.split('/').next().unwrap().eq_ignore_ascii_case(owner) {
                return Err("Unexpected repository owner or name. Retrying.".into());
            }
            if scope.contains('/') && !scope.eq_ignore_ascii_case(name) {
                continue;
            }
            if let Some(reason) = project.exclusion() {
                scan.excluded.insert(name.clone(), reason.into());
                continue;
            }
            let sha = project
                .default_branch_ref
                .ok_or("Missing default branch")?
                .target
                .oid;
            scan.projects.push(Repo {
                id: project.id,
                name: project.name_with_owner,
                sha,
                private: project.is_private,
            });
        }
        if !page["pageInfo"]["hasNextPage"]
            .as_bool()
            .ok_or("Incomplete pagination")?
        {
            return Ok(scan);
        }
        let next = page["pageInfo"]["endCursor"]
            .as_str()
            .ok_or("Missing GitHub page")?;
        if next.is_empty() || !cursors.insert(next.to_owned()) {
            return Err("GitHub pagination stalled. Retrying.".into());
        }
        cursor = Some(next.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Board;
    use serde_json::json;

    fn project(id: usize) -> Value {
        json!({"id":id.to_string(),"nameWithOwner":format!("team/repo-{id}"),
            "isArchived":false,"isFork":false,"isPrivate":true,"viewerPermission":"ADMIN",
            "defaultBranchRef":{"target":{"oid":"first"}}})
    }

    fn page(nodes: Vec<Value>, next: Option<&str>) -> Value {
        json!({"data":{"viewer":{"login":"person"},"repositoryOwner":{
            "login":"team","id":"org","viewerIsAMember":true,"repositories":{
                "nodes":nodes,"pageInfo":{"hasNextPage":next.is_some(),"endCursor":next}}}}})
    }

    #[test]
    fn paginated_inventory_and_exclusions() {
        let scan = scan_pages("team", |_, cursor| match cursor {
            None => Ok(page((0..100).map(project).collect(), Some("second"))),
            Some("second") => {
                let mut nodes: Vec<_> = (100..125).map(project).collect();
                nodes[0]["isArchived"] = json!(true);
                nodes[1]["isFork"] = json!(true);
                nodes[2]["viewerPermission"] = json!("READ");
                nodes[3]["defaultBranchRef"] = Value::Null;
                Ok(page(nodes, None))
            }
            _ => panic!("unexpected cursor"),
        })
        .unwrap();
        let ids: Vec<_> = scan
            .projects
            .iter()
            .map(|r| r.id.parse::<usize>().unwrap())
            .collect();
        assert_eq!(ids, (0..100).chain(104..125).collect::<Vec<_>>());
        assert_eq!(scan.excluded.len(), 4);
        assert_eq!(scan.excluded["team/repo-102"], "Admin access required");
    }

    #[test]
    fn incomplete_or_mixed_pages_are_never_applied() {
        for fault in ["rate", "identity", "cursor", "duplicate", "missing"] {
            let result = scan_pages("team", |_, cursor| {
                if cursor.is_none() {
                    return Ok(page(vec![project(0)], Some("next")));
                }
                let mut response = page(vec![project(1)], None);
                match fault {
                    "rate" => response["errors"] = json!([{"type":"RATE_LIMITED"}]),
                    "identity" => response["data"]["viewer"]["login"] = json!("other"),
                    "cursor" => response = page(vec![project(1)], Some("next")),
                    "duplicate" => response = page(vec![project(0)], None),
                    _ => {
                        response["data"]["repositoryOwner"]["repositories"]["pageInfo"] =
                            Value::Null
                    }
                }
                Ok(response)
            });
            assert!(result.is_err(), "{fault}");
        }
    }

    #[test]
    fn rename_visibility_access_loss_and_return() {
        let mut board = Board::default();
        let scan =
            |node: Value| scan_pages("team", |_, _| Ok(page(vec![node.clone()], None))).unwrap();
        let mut node = project(1);
        board.apply_scan(scan(node.clone()), 1);
        node["nameWithOwner"] = json!("team/renamed");
        board.apply_scan(scan(node.clone()), 2);
        assert!(board.ready(2).is_none());
        let item = board.items.get_mut("1").unwrap();
        item.manual = "windows".into();
        item.queued = 3;
        node["isPrivate"] = json!(false);
        board.apply_scan(scan(node.clone()), 4);
        assert!(board.ready(4).is_none());
        assert!(board.items["1"].manual.is_empty());
        node["viewerPermission"] = json!("READ");
        board.apply_scan(scan(node), 5);
        assert!(board.items.is_empty());
        board.apply_scan(scan(project(1)), 6);
        assert!(board.ready(6).unwrap().manual.is_empty());
        board.apply_scan(
            scan_pages("team", |_, _| Ok(page(vec![], None))).unwrap(),
            7,
        );
        assert!(board.items.is_empty());
    }

    #[test]
    fn transferred_repo_cannot_keep_an_approval() {
        let mut board = Board::default();
        let initial = scan_pages("team", |_, _| Ok(page(vec![project(1)], None))).unwrap();
        board.apply_scan(initial, 1);
        board.items.get_mut("1").unwrap().manual = "windows".into();
        let mut moved = project(1);
        moved["nameWithOwner"] = json!("other/repo-1");
        assert!(scan_pages("team", |_, _| Ok(page(vec![moved.clone()], None))).is_err());
        board.apply_scan(
            scan_pages("team", |_, _| Ok(page(vec![], None))).unwrap(),
            2,
        );
        board.apply_scan(
            scan_pages("team", |_, _| Ok(page(vec![project(1)], None))).unwrap(),
            3,
        );
        assert!(board.ready(3).unwrap().manual.is_empty());
    }

    #[test]
    #[ignore = "read-only GitHub comparison, requires authenticated gh"]
    fn compare_inventory() {
        let (owner, endpoint) = match std::env::var("PRIISM_TEST_ORG") {
            Ok(org) => (org.clone(), format!("orgs/{org}/repos?per_page=100")),
            Err(_) => (
                crate::api("user", ".login").unwrap(),
                "user/repos?affiliation=owner&per_page=100".into(),
            ),
        };
        let scan = discover(&owner).unwrap();
        let inventory = Command::new("gh")
            .args([
                "api",
                "--hostname",
                "github.com",
                "--paginate",
                "--slurp",
                &endpoint,
            ])
            .output()
            .unwrap();
        assert!(inventory.status.success());
        let pages: Vec<Vec<Value>> = serde_json::from_slice(&inventory.stdout).unwrap();
        let mut expected = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        for repo in pages.into_iter().flatten() {
            let name = repo["full_name"].as_str().unwrap();
            if repo["archived"] == true
                || repo["fork"] == true
                || repo["permissions"]["admin"] != true
            {
                excluded.insert(name.to_string());
                continue;
            }
            // REST reports a default branch name even for some empty repositories.
            if repo["size"] == 0 {
                let count =
                    crate::api(&format!("repos/{name}/branches?per_page=1"), "length").unwrap();
                if count == "0" {
                    excluded.insert(name.to_string());
                    continue;
                }
            }
            expected.insert(repo["node_id"].as_str().unwrap().to_string());
        }
        let eligible: BTreeSet<_> = scan.projects.iter().map(|p| p.id.clone()).collect();
        println!(
            "REST total {}, eligible {}, excluded {}",
            expected.len() + excluded.len(),
            eligible.len(),
            scan.excluded.len()
        );
        assert!(eligible == expected, "Eligible repository IDs differ");
        assert!(
            scan.excluded.keys().eq(excluded.iter()),
            "Excluded repositories differ"
        );
    }
}
