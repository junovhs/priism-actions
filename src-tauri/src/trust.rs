use super::{discovery::Scan, Repo, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Trust {
    #[default]
    Safe,
    Selected {
        repositories: BTreeMap<String, bool>,
    },
    Owner,
}

impl Trust {
    pub(super) fn validate(&self, scope: &str, identity: &str, scan: &Scan) -> Result<()> {
        if matches!(self, Self::Safe) {
            return Ok(());
        }
        if scan.identity != identity {
            return Err("Account changed. Review automatic scripts again.".into());
        }
        match self {
            Self::Owner if scope.contains('/') => {
                Err("Choose an owner to trust all repositories.".into())
            }
            Self::Selected { repositories } => {
                let count = scan
                    .projects
                    .iter()
                    .filter(|repo| self.allows(repo))
                    .count();
                if count == 0 || count != repositories.len() {
                    return Err(
                        "Repository access or visibility changed. Review your selection.".into(),
                    );
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn allows(&self, repo: &Repo) -> bool {
        match self {
            Self::Safe => false,
            Self::Owner => true,
            Self::Selected { repositories } => repositories.get(&repo.id) == Some(&repo.private),
        }
    }

    pub(super) fn revoke_missing(&mut self, scan: &Scan) -> bool {
        let Self::Selected { repositories } = self else {
            return false;
        };
        let before = repositories.len();
        let eligible: BTreeMap<_, _> = scan
            .projects
            .iter()
            .map(|repo| (&repo.id, repo.private))
            .collect();
        repositories.retain(|id, private| eligible.get(id) == Some(private));
        let changed = before != repositories.len();
        if repositories.is_empty() {
            *self = Self::Safe;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Config;

    #[test]
    fn safe_on_initial_setup_and_upgrade() {
        assert!(matches!(Config::default().trust, Trust::Safe));
        for scripts in [true, false] {
            let old =
                serde_json::json!({"scope":"demo","identity":"me/1","level":0,"scripts":scripts});
            let config: Config = serde_json::from_value(old).unwrap();
            assert!(!config.trust.allows(&Repo {
                private: true,
                ..Repo::default()
            }));
        }
    }

    #[test]
    fn grants_follow_ids_and_are_revoked_after_access_changes() {
        let mut repo = Repo {
            id: "id1".into(),
            name: "demo/one".into(),
            private: true,
            ..Repo::default()
        };
        let mut scan = Scan {
            identity: "me/1".into(),
            projects: vec![repo.clone()],
            ..Scan::default()
        };
        let mut trust = Trust::Selected {
            repositories: BTreeMap::from([(repo.id.clone(), true)]),
        };
        assert!(trust.validate("demo", "me/1", &scan).is_ok());
        assert!(trust.validate("demo", "other/1", &scan).is_err());
        repo.name = "demo/renamed".into();
        assert!(trust.allows(&repo));
        let replacement = Repo {
            id: "id2".into(),
            ..repo.clone()
        };
        assert!(!trust.allows(&replacement));
        assert!(Trust::Owner.allows(&replacement));
        assert!(Trust::Owner.validate("demo/one", "me/1", &scan).is_err());
        scan.projects[0].private = false;
        assert!(!trust.allows(&scan.projects[0]));
        assert!(trust.validate("demo", "me/1", &scan).is_err());
        let mut removed = trust.clone();
        assert!(trust.revoke_missing(&scan));
        assert!(!trust.allows(&repo));
        scan.projects.clear();
        assert!(removed.revoke_missing(&scan));
        assert!(!removed.allows(&repo));
    }
}
