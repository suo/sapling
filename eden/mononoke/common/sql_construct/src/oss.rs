/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::num::NonZeroUsize;

use anyhow::Result;
use fbinit::FacebookInit;
use sql_ext::facebook::MysqlOptions;

use crate::SqlConstruct;
use crate::SqlShardedConstruct;

macro_rules! fb_unimplemented {
    () => {
        unimplemented!("This is implemented only for fbcode_build!")
    };
}

/// Construct a SQL data manager backed by Facebook infrastructure
#[async_trait::async_trait]
pub trait FbSqlConstruct: SqlConstruct + Sized + Send + Sync + 'static {
    fn with_mysql<'a>(_: FacebookInit, _: String, _: &'a MysqlOptions, _: bool) -> Result<Self> {
        fb_unimplemented!()
    }
    /// Connect to a database on a stock MySQL server. The secrets are
    /// `file:///path` references to files holding the user name and password.
    async fn with_oss_mysql(
        host: String,
        port: i16,
        database: String,
        user_secret: String,
        password_secret: String,
        readonly: bool,
    ) -> Result<Self> {
        let connections = sql_ext::oss_mysql::create_oss_mysql_connections(
            host,
            port,
            database,
            user_secret,
            password_secret,
            readonly,
        )
        .await?;
        // MySQL tables are not created here: check that a migration has.
        sql_ext::oss_mysql::check_schema(&connections, Self::CREATION_QUERY).await?;
        Ok(Self::from_sql_connections(connections))
    }
}

impl<T: SqlConstruct> FbSqlConstruct for T {}

/// Construct a sharded SQL data manager backed by Facebook infrastructure
pub trait FbSqlShardedConstruct: SqlShardedConstruct + Sized + Send + Sync + 'static {
    fn with_sharded_mysql(
        _: FacebookInit,
        _: String,
        _: NonZeroUsize,
        _: &MysqlOptions,
        _: bool,
    ) -> Result<Self> {
        fb_unimplemented!()
    }
}

impl<T: SqlShardedConstruct> FbSqlShardedConstruct for T {}
