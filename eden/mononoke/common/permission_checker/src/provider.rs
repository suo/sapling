/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;

use crate::BoxMembershipChecker;
use crate::BoxPermissionChecker;
use crate::MononokeIdentitySet;

/// The state of the file a provider loads its ACLs from.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AclFileStatus {
    /// How long ago the file was last read successfully, when the provider
    /// re-reads it while the process runs.
    pub last_read: Option<Duration>,
    /// Why the latest read failed, when it did. The ACLs of the last
    /// successful read stay in force.
    pub error: Option<String>,
}

/// A provider of access control lists and groups.
///
/// These lists and groups control permissions to access various aspects of
/// Mononoke.
#[async_trait]
pub trait AclProvider: Send + Sync {
    /// Returns a permission checker for the access control list that
    /// controls the named repository.
    async fn repo_acl(&self, name: &str) -> Result<BoxPermissionChecker>;

    /// Returns a permission checker for the access control list that
    /// controls the named repository region.
    async fn repo_region_acl(&self, name: &str) -> Result<BoxPermissionChecker>;

    /// Returns a permission checker for the named non-repo-specific
    /// access control list.
    async fn tier_acl(&self, name: &str) -> Result<BoxPermissionChecker>;

    /// Returns a permission checker for the access to commit cloud workspaces if exists
    /// or creates one if an owner is provided.
    async fn commitcloud_workspace_acl(
        &self,
        name: &str,
        _create_with_owner: &Option<MononokeIdentitySet>,
    ) -> Result<Option<BoxPermissionChecker>>;

    /// Returns a membership checker for the named group.
    async fn group(&self, name: &str) -> Result<BoxMembershipChecker>;

    /// Returns a membership checker for the group that may administrate
    /// Mononoke.
    async fn admin_group(&self) -> Result<BoxMembershipChecker>;

    /// Returns a membership checker for the group that may review changes.
    async fn reviewers_group(&self) -> Result<BoxMembershipChecker>;

    /// The state of the file the ACLs are loaded from, for a provider that
    /// loads them from a file.
    fn file_status(&self) -> Option<AclFileStatus> {
        None
    }
}
