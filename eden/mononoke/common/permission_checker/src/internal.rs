/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
#[cfg(not(fbcode_build))]
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use tracing::error;
use tracing::info;

use crate::AclFileStatus;
use crate::AclProvider;
use crate::BoxMembershipChecker;
use crate::BoxPermissionChecker;
use crate::MembershipChecker;
use crate::MononokeIdentitySet;
use crate::PermissionChecker;

#[derive(Default)]
pub struct InternalAclProvider {
    acls: Arc<ArcSwap<Acls>>,
    /// Set when the ACLs come from a file that a reloader re-reads.
    reads: Option<Arc<Mutex<FileReads>>>,
}

/// The outcome of reading the ACL file, shared by a provider and its
/// reloader.
struct FileReads {
    last_success: Instant,
    error: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Acls {
    #[serde(default)]
    pub repos: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub repo_regions: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub tiers: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub workspaces: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub groups: HashMap<String, Arc<MononokeIdentitySet>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Acl {
    pub actions: HashMap<String, MononokeIdentitySet>,
}

/// Checks membership of a group of the ACLs in force, so that a reload
/// applies to checkers already handed out.
pub struct AclMembershipChecker {
    acls: Arc<ArcSwap<Acls>>,
    name: String,
}

#[async_trait]
impl MembershipChecker for AclMembershipChecker {
    async fn is_member(&self, identities: &MononokeIdentitySet) -> bool {
        self.acls
            .load()
            .groups
            .get(&self.name)
            .is_some_and(|group| !group.is_disjoint(identities))
    }
}

/// Re-reads an ACL file, on request or periodically. Checkers the provider
/// has handed out see the result.
pub struct AclFileReloader {
    path: PathBuf,
    acls: Arc<ArcSwap<Acls>>,
    /// The SHA-256 of the content the ACLs in force were parsed from. Held
    /// for the whole reload, so concurrent reloads apply the latest read.
    hash: Mutex<String>,
    reads: Arc<Mutex<FileReads>>,
}

/// The ACLs a provider reading a file uses after a reload.
#[derive(Debug)]
pub struct AclFileState {
    /// The SHA-256, in hex, of the file content they were parsed from.
    pub hash: String,
    /// Why the file's current content is not in use, when it is not.
    pub rejected: Option<anyhow::Error>,
}

impl AclFileReloader {
    /// The SHA-256, in hex, of the file content the ACLs in force were
    /// parsed from.
    pub fn hash(&self) -> String {
        self.hash
            .lock()
            .expect("should not be poisoned: nothing panics while holding it")
            .clone()
    }

    /// Re-reads the file every `interval`, for as long as the returned
    /// future is polled. An edit that cannot be read or parsed is logged
    /// once and leaves the previous ACLs in force.
    pub async fn reload_periodically(self, interval: Duration) {
        let reloader = Arc::new(self);
        let mut hash = reloader.hash();
        let mut rejection = None;
        loop {
            tokio::time::sleep(interval).await;
            let state = {
                let reloader = reloader.clone();
                tokio::task::spawn_blocking(move || reloader.reload()).await
            };
            let state = match state {
                Ok(state) => state,
                Err(e) => {
                    error!("Failed to reload ACLs: {:#}", e);
                    continue;
                }
            };
            if state.hash != hash {
                info!("Reloaded ACLs from {}", reloader.path.display());
                hash = state.hash;
            }
            let rejected = state.rejected.map(|e| format!("{e:#}"));
            if let Some(reason) = &rejected
                && rejection.as_ref() != Some(reason)
            {
                error!(
                    "ACLs were not reloaded from {}: {}",
                    reloader.path.display(),
                    reason
                );
            }
            rejection = rejected;
        }
    }

    /// Re-reads the file now. Blocks on file I/O.
    pub fn reload(&self) -> AclFileState {
        let mut hash = self
            .hash
            .lock()
            .expect("should not be poisoned: nothing panics while holding it");
        let rejected = match read_acls(&self.path) {
            Ok((acls, content_hash)) => {
                self.acls.store(Arc::new(acls));
                *hash = content_hash;
                None
            }
            Err(e) => Some(e.context("The previous ACLs stay in force")),
        };
        {
            let mut reads = self
                .reads
                .lock()
                .expect("should not be poisoned: nothing panics while holding it");
            match &rejected {
                None => {
                    reads.last_success = Instant::now();
                    reads.error = None;
                }
                Some(e) => reads.error = Some(format!("{e:#}")),
            }
        }
        AclFileState {
            hash: hash.clone(),
            rejected,
        }
    }
}

/// The ACLs in a file, with the SHA-256 of its content.
fn read_acls(path: &Path) -> Result<(Acls, String)> {
    let content =
        std::fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let acls = serde_json::from_slice(&content)
        .with_context(|| format!("{} does not parse", path.display()))?;
    #[cfg(not(fbcode_build))]
    check_acl_file(&content).with_context(|| format!("{} is not valid", path.display()))?;
    Ok((acls, sha256_hex(&content)))
}

/// The actions each kind of ACL is checked for. Repo regions are checked
/// for actions that callers name, so theirs are not listed. A tier ACL can
/// also be checked for the name of a service: those go in `extra_actions`.
#[cfg(not(fbcode_build))]
const REPO_ACTIONS: &[&str] = &[
    "read",
    "draft",
    "write",
    "bypass_readonly",
    "write_no_hooks",
    "create",
];
#[cfg(not(fbcode_build))]
const TIER_ACTIONS: &[&str] = &["trusted_parties", "mirror_upload"];
#[cfg(not(fbcode_build))]
const WORKSPACE_ACTIONS: &[&str] = &["read", "write", "maintainers"];

/// An ACL file as an operator writes it: a key or an action that nothing
/// reads is a mistake, such as a misspelt `write`, not something to skip.
#[cfg(not(fbcode_build))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictAcls {
    #[serde(default)]
    repos: HashMap<String, StrictAcl>,
    #[serde(default)]
    #[allow(dead_code)]
    repo_regions: HashMap<String, StrictAcl>,
    #[serde(default)]
    tiers: HashMap<String, StrictAcl>,
    #[serde(default)]
    workspaces: HashMap<String, StrictAcl>,
    #[serde(default)]
    #[allow(dead_code)]
    groups: HashMap<String, MononokeIdentitySet>,
    /// Further action names the file uses, such as the names of services
    /// that repo ACLs let identities act as.
    #[serde(default)]
    extra_actions: HashSet<String>,
}

#[cfg(not(fbcode_build))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictAcl {
    actions: HashMap<String, MononokeIdentitySet>,
}

#[cfg(not(fbcode_build))]
fn check_acl_file(content: &[u8]) -> Result<()> {
    let acls: StrictAcls = serde_json::from_slice(content)?;
    for (kind, acls_of_kind, known) in [
        ("repos", &acls.repos, REPO_ACTIONS),
        ("tiers", &acls.tiers, TIER_ACTIONS),
        ("workspaces", &acls.workspaces, WORKSPACE_ACTIONS),
    ] {
        for (name, acl) in acls_of_kind {
            for action in acl.actions.keys() {
                anyhow::ensure!(
                    known.contains(&action.as_str()) || acls.extra_actions.contains(action),
                    "unknown action '{action}' in {kind} ACL '{name}': the actions are {}, and \
                     any listed in extra_actions",
                    known.join(", "),
                );
            }
        }
    }
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// The kinds of ACL in [`Acls`].
#[derive(Clone, Copy)]
enum AclKind {
    Repo,
    RepoRegion,
    Tier,
    Workspace,
}

/// Checks against a named ACL of the ACLs in force, so that a reload
/// applies to checkers already handed out.
pub struct AclPermissionChecker {
    acls: Arc<ArcSwap<Acls>>,
    kind: AclKind,
    name: String,
}

#[async_trait]
impl PermissionChecker for AclPermissionChecker {
    async fn check_set(&self, identities: &MononokeIdentitySet, actions: &[&str]) -> bool {
        let acls = self.acls.load();
        let acl = match self.kind {
            AclKind::Repo => acls.repos.get(&self.name),
            AclKind::RepoRegion => acls.repo_regions.get(&self.name),
            AclKind::Tier => acls.tiers.get(&self.name),
            AclKind::Workspace => acls.workspaces.get(&self.name),
        };
        // An ACL that does not exist grants nothing.
        let Some(acl) = acl else {
            return false;
        };
        for action in actions {
            // AclChecker uses the first action that exists
            if let Some(granted) = acl.actions.get(*action) {
                return !granted.is_disjoint(identities);
            }
        }
        // If none of the actions were present, the check fails.
        false
    }
}

impl InternalAclProvider {
    pub fn new(acls: Acls) -> Arc<dyn AclProvider> {
        Arc::new(InternalAclProvider {
            acls: Arc::new(ArcSwap::from_pointee(acls)),
            reads: None,
        })
    }

    /// ACLs from a JSON file, read once.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Arc<dyn AclProvider>> {
        let (acls, _hash) = read_acls(path.as_ref())?;
        Ok(Self::new(acls))
    }

    /// [`Self::from_file`], with a reloader that re-reads the file on request.
    pub fn from_file_with_reloader(
        path: impl AsRef<Path>,
    ) -> Result<(Arc<dyn AclProvider>, AclFileReloader)> {
        let path = path.as_ref();
        let (acls, hash) = read_acls(path)?;
        let acls = Arc::new(ArcSwap::from_pointee(acls));
        let reads = Arc::new(Mutex::new(FileReads {
            last_success: Instant::now(),
            error: None,
        }));
        let reloader = AclFileReloader {
            path: path.to_path_buf(),
            acls: acls.clone(),
            hash: Mutex::new(hash),
            reads: reads.clone(),
        };
        let provider = InternalAclProvider {
            acls,
            reads: Some(reads),
        };
        Ok((Arc::new(provider), reloader))
    }

    fn permission_checker(&self, kind: AclKind, name: &str) -> BoxPermissionChecker {
        Box::new(AclPermissionChecker {
            acls: self.acls.clone(),
            kind,
            name: name.to_string(),
        })
    }
}

#[async_trait]
impl AclProvider for InternalAclProvider {
    async fn repo_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(self.permission_checker(AclKind::Repo, name))
    }

    async fn repo_region_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(self.permission_checker(AclKind::RepoRegion, name))
    }

    async fn tier_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(self.permission_checker(AclKind::Tier, name))
    }

    async fn commitcloud_workspace_acl(
        &self,
        name: &str,
        _create_with_owner: &Option<MononokeIdentitySet>,
    ) -> Result<Option<BoxPermissionChecker>> {
        Ok(Some(self.permission_checker(AclKind::Workspace, name)))
    }

    async fn group(&self, name: &str) -> Result<BoxMembershipChecker> {
        Ok(Box::new(AclMembershipChecker {
            acls: self.acls.clone(),
            name: name.to_string(),
        }))
    }

    async fn admin_group(&self) -> Result<BoxMembershipChecker> {
        self.group("admin").await
    }

    async fn reviewers_group(&self) -> Result<BoxMembershipChecker> {
        self.group("reviewers").await
    }

    fn file_status(&self) -> Option<AclFileStatus> {
        let Some(reads) = &self.reads else {
            return Some(AclFileStatus::default());
        };
        let reads = reads
            .lock()
            .expect("should not be poisoned: nothing panics while holding it");
        Some(AclFileStatus {
            last_read: Some(reads.last_success.elapsed()),
            error: reads.error.clone(),
        })
    }
}

#[cfg(test)]
mod test {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    fn ids(ids: &[&str]) -> Result<MononokeIdentitySet> {
        let mut set = MononokeIdentitySet::new();
        for id in ids {
            set.insert(id.parse()?);
        }
        Ok(set)
    }

    #[mononoke::fbinit_test]
    async fn json_acls(_fb: FacebookInit) -> Result<()> {
        let json = r#"
            {
                "repos": {
                    "repo1": {
                        "actions": {
                            "read": ["USER:user1"]
                        }
                    }
                },
                "groups": {
                    "users": [
                        "USER:user1",
                        "USER:user2"
                    ]
                }
            }
        "#;
        let acls = serde_json::from_str(json)?;
        let prov = InternalAclProvider::new(acls);
        let users_group = prov.group("users").await?;
        assert!(users_group.is_member(&ids(&["USER:user1"])?).await);
        assert!(!users_group.is_member(&ids(&["USER:impostor"])?).await);
        let repo1 = prov.repo_acl("repo1").await?;
        assert!(
            repo1
                .check_set(&ids(&["IP:localhost", "USER:user1"])?, &["access", "read"])
                .await
        );
        assert!(
            !repo1
                .check_set(&ids(&["IP:localhost", "USER:impostor"])?, &["read"])
                .await
        );
        assert!(
            !repo1
                .check_set(&ids(&["IP:localhost", "USER:user1"])?, &["write"])
                .await
        );
        Ok(())
    }

    async fn can_read(prov: &Arc<dyn AclProvider>, user: &str) -> Result<bool> {
        Ok(prov
            .repo_acl("repo")
            .await?
            .check_set(&ids(&[&format!("USER:{user}")])?, &["read"])
            .await)
    }

    fn acls_granting(user: &str) -> String {
        format!(r#"{{"repos": {{"repo": {{"actions": {{"read": ["USER:{user}"]}}}}}}}}"#)
    }

    #[mononoke::fbinit_test]
    async fn acl_file_is_read_again_only_on_reload(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, acls_granting("user1"))?;
        let (prov, reloader) = InternalAclProvider::from_file_with_reloader(&path)?;
        assert!(can_read(&prov, "user1").await?);
        assert!(!can_read(&prov, "user2").await?);

        std::fs::write(&path, acls_granting("user2"))?;
        assert!(
            can_read(&prov, "user1").await?,
            "an edit waits for a reload"
        );
        let edited = reloader.reload();
        assert!(edited.rejected.is_none(), "{:?}", edited.rejected);
        assert_eq!(edited.hash, sha256_hex(acls_granting("user2").as_bytes()));
        assert!(
            can_read(&prov, "user2").await?,
            "the reload applies the edit"
        );
        assert!(!can_read(&prov, "user1").await?, "the old grant is gone");

        std::fs::write(&path, "not json")?;
        let broken = reloader.reload();
        assert_eq!(
            broken.hash, edited.hash,
            "an edit that does not parse keeps the previous ACLs"
        );
        let rejected = broken.rejected.expect("the edit is rejected");
        assert!(
            format!("{rejected:#}").contains("does not parse"),
            "{rejected:#}"
        );
        assert!(can_read(&prov, "user2").await?);

        std::fs::remove_file(&path)?;
        let missing = reloader.reload();
        assert_eq!(missing.hash, edited.hash, "a missing file keeps them too");
        assert!(missing.rejected.is_some(), "the read is rejected");
        assert!(can_read(&prov, "user2").await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn reload_applies_to_checkers_already_handed_out(_fb: FacebookInit) -> Result<()> {
        let acls = |user: &str| {
            format!(
                r#"{{
                    "repos": {{"repo": {{"actions": {{"read": ["USER:{user}"]}}}}}},
                    "repo_regions": {{"region": {{"actions": {{"read": ["USER:{user}"]}}}}}},
                    "tiers": {{"tier": {{"actions": {{"trusted_parties": ["USER:{user}"]}}}}}},
                    "workspaces": {{"workspace": {{"actions": {{"read": ["USER:{user}"]}}}}}},
                    "groups": {{"admin": ["USER:{user}"]}}
                }}"#
            )
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, acls("user1"))?;
        let (prov, reloader) = InternalAclProvider::from_file_with_reloader(&path)?;
        assert_eq!(reloader.hash(), sha256_hex(acls("user1").as_bytes()));

        let checkers = vec![
            (prov.repo_acl("repo").await?, "read"),
            (prov.repo_region_acl("region").await?, "read"),
            (prov.tier_acl("tier").await?, "trusted_parties"),
            (
                prov.commitcloud_workspace_acl("workspace", &None)
                    .await?
                    .expect("a checker"),
                "read",
            ),
        ];
        let admin = prov.admin_group().await?;
        let added_later = prov.repo_acl("repo2").await?;
        let user1 = ids(&["USER:user1"])?;
        let user2 = ids(&["USER:user2"])?;
        for (checker, action) in &checkers {
            assert!(checker.check_set(&user1, &[*action]).await);
            assert!(!checker.check_set(&user2, &[*action]).await);
        }
        assert!(admin.is_member(&user1).await);
        assert!(!added_later.check_set(&user1, &["read"]).await);

        std::fs::write(
            &path,
            acls("user2").replace(
                r#""repo":"#,
                r#""repo2": {"actions": {"read": ["USER:user1"]}}, "repo":"#,
            ),
        )?;
        assert!(reloader.reload().rejected.is_none());
        for (checker, action) in &checkers {
            assert!(checker.check_set(&user2, &[*action]).await, "{action}");
            assert!(!checker.check_set(&user1, &[*action]).await, "{action}");
        }
        assert!(admin.is_member(&user2).await);
        assert!(!admin.is_member(&user1).await);
        assert!(
            added_later.check_set(&user1, &["read"]).await,
            "an ACL added to the file applies to a checker that predates it"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn acl_file_is_reloaded_periodically(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, acls_granting("user1"))?;
        let (prov, reloader) = InternalAclProvider::from_file_with_reloader(&path)?;
        let checker = prov.repo_acl("repo").await?;
        let reloading = tokio::spawn(reloader.reload_periodically(Duration::from_millis(10)));

        let wait_for_reader = |user: &'static str| {
            let checker = &checker;
            async move {
                let user = ids(&[&format!("USER:{user}")])?;
                tokio::time::timeout(Duration::from_secs(30), async {
                    while !checker.check_set(&user, &["read"]).await {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .with_context(|| format!("{user:?} was never granted read"))
            }
        };

        std::fs::write(&path, acls_granting("user2"))?;
        wait_for_reader("user2").await?;
        assert!(!can_read(&prov, "user1").await?);

        // A broken edit is skipped, and a later good one still applies.
        std::fs::write(&path, "not json")?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(can_read(&prov, "user2").await?);
        std::fs::write(&path, acls_granting("user3"))?;
        wait_for_reader("user3").await?;

        reloading.abort();
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn acl_file_that_does_not_parse_at_startup_is_an_error(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, "not json")?;
        assert!(InternalAclProvider::from_file(&path).is_err());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn file_status_reports_failed_reads(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, acls_granting("user1"))?;

        // Not from a file, and from a file that is read once.
        assert_eq!(
            InternalAclProvider::new(Acls::default()).file_status(),
            Some(AclFileStatus::default())
        );
        assert_eq!(
            InternalAclProvider::from_file(&path)?.file_status(),
            Some(AclFileStatus::default())
        );

        let (prov, reloader) = InternalAclProvider::from_file_with_reloader(&path)?;
        let status = prov.file_status().expect("loaded from a file");
        assert!(status.last_read.is_some());
        assert_eq!(status.error, None);

        std::fs::write(&path, "{")?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(reloader.reload().rejected.is_some());
        let status = prov.file_status().expect("loaded from a file");
        assert!(status.last_read.expect("re-read") >= Duration::from_millis(20));
        assert!(status.error.expect("failed").contains("does not parse"));

        std::fs::write(&path, acls_granting("user2"))?;
        assert!(reloader.reload().rejected.is_none());
        let status = prov.file_status().expect("loaded from a file");
        assert!(status.last_read.expect("re-read") < Duration::from_millis(20));
        assert_eq!(status.error, None);
        Ok(())
    }

    #[cfg(not(fbcode_build))]
    #[mononoke::test]
    fn acl_files_with_unknown_keys_or_actions_are_refused() {
        let check = |json: &str| check_acl_file(json.as_bytes()).map_err(|e| format!("{e:#}"));
        let repo_acl =
            |actions: &str| format!(r#"{{"repos": {{"default": {{"actions": {actions}}}}}}}"#);

        assert_eq!(check("{}"), Ok(()));
        assert_eq!(
            check(&repo_acl(
                r#"{"read": [], "draft": [], "write": [], "bypass_readonly": [],
                    "write_no_hooks": [], "create": []}"#
            )),
            Ok(())
        );
        assert_eq!(
            check(
                r#"{"workspaces": {"allow_list": {"actions": {"read": [], "write": [], "maintainers": []}}},
                    "tiers": {"tier": {"actions": {"trusted_parties": [], "mirror_upload": []}}},
                    "repo_regions": {"region": {"actions": {"anything": []}}},
                    "groups": {"admin": ["USER:alice"]}}"#
            ),
            Ok(())
        );

        let error = check(&repo_acl(r#"{"wirte": ["USER:alice"]}"#)).expect_err("misspelt");
        assert!(
            error.contains("unknown action 'wirte' in repos ACL 'default'"),
            "{error}"
        );
        // An action of another kind of ACL.
        assert!(check(&repo_acl(r#"{"maintainers": []}"#)).is_err());
        assert!(check(r#"{"repo": {}}"#).is_err());
        assert!(check(r#"{"repos": {"default": {"action": {}}}}"#).is_err());
        assert!(check(r#"{"repos": {"default": {"actions": {}, "comment": "x"}}}"#).is_err());
        assert!(check(&repo_acl(r#"{"read": ["alice"]}"#)).is_err());

        // A tier ACL's own actions are not a repo's.
        assert!(check(&repo_acl(r#"{"mirror_upload": []}"#)).is_err());

        // A service that identities may act as is declared.
        let service = r#""tiers": {"services": {"actions": {"my_service": ["USER:alice"]}}}"#;
        assert!(check(&format!("{{{service}}}")).is_err());
        assert_eq!(
            check(&format!(
                r#"{{{service}, "extra_actions": ["my_service"]}}"#
            )),
            Ok(())
        );
    }

    #[mononoke::fbinit_test]
    async fn missing_acl_file_is_an_error(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(InternalAclProvider::from_file(dir.path().join("missing.json")).is_err());
        Ok(())
    }
}
