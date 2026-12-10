/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::io::BufRead;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use chrono::TimeDelta;
use chrono::Utc;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use mononoke_app::MononokeApp;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use serde::Serialize;
use token_auth::MintedToken;
use token_auth::OidcAuthenticator;
use token_auth::TokenEntry;
use token_auth::check_token_file;
use token_auth::hash_token;
use token_auth::mint_token;

/// Manage the tokens of token login (`--auth-token-file`).
#[derive(Parser)]
pub struct CommandArgs {
    #[clap(subcommand)]
    subcommand: TokenSubcommand,
}

#[derive(Subcommand)]
pub enum TokenSubcommand {
    /// Mint a random token and print the token file entry that accepts it.
    Mint(MintArgs),
    /// Print the token file `sha256` of a token read from standard input,
    /// to find the entry of a token that has to be revoked.
    Hash,
    /// Check that a server would load a token file or an OIDC config, and
    /// fail if it would not. Run it on an edited file before deploying it:
    /// a server refuses every token when its token file stops loading.
    Check(CheckArgs),
}

#[derive(Args)]
pub struct CheckArgs {
    /// The token file to check (`--auth-token-file`).
    #[clap(long, value_name = "PATH")]
    token_file: Option<PathBuf>,
    /// The OIDC config to check (`--auth-oidc-config`). The JWKS files it
    /// names are read; JWKS URLs are not fetched.
    #[clap(long, value_name = "PATH")]
    oidc_config: Option<PathBuf>,
}

#[derive(Args)]
pub struct MintArgs {
    /// The user the token logs in as: grants the identity `USER:<NAME>`.
    #[clap(long, value_name = "NAME")]
    user: Option<String>,
    /// A group the token's holder belongs to: grants `GROUP:<NAME>`.
    #[clap(long = "group", value_name = "NAME")]
    groups: Vec<String>,
    /// Any other identity to grant, as `TYPE:data`.
    #[clap(long = "identity", value_name = "TYPE:DATA")]
    identities: Vec<MononokeIdentity>,
    /// Days until the token expires.
    #[clap(long, value_name = "DAYS", default_value_t = 90)]
    expires_in_days: u32,
    /// Mint a token that does not expire. It is valid until its entry is
    /// deleted from the token file.
    #[clap(long, conflicts_with = "expires_in_days")]
    no_expiry: bool,
    /// What the token is for, kept in its entry.
    #[clap(long, value_name = "TEXT")]
    description: Option<String>,
    /// Print the token and its entry as a single JSON object.
    #[clap(long)]
    json: bool,
}

#[derive(Serialize)]
struct MintOutput<'a> {
    token: &'a str,
    entry: &'a TokenEntry,
}

fn mint(args: &MintArgs) -> Result<MintedToken> {
    let mut identities: MononokeIdentitySet = args.identities.iter().cloned().collect();
    if let Some(user) = &args.user {
        identities.insert(MononokeIdentity::from_legacy_type_data("USER", user));
    }
    for group in &args.groups {
        identities.insert(MononokeIdentity::from_legacy_type_data("GROUP", group));
    }
    let expires = match args.no_expiry {
        true => None,
        false => Some(
            TimeDelta::try_days(args.expires_in_days.into())
                .and_then(|days| Utc::now().checked_add_signed(days))
                .context("--expires-in-days is too large")?,
        ),
    };
    mint_token(identities, expires, args.description.clone())
        .context("Give the token at least one identity: --user, --group or --identity")
}

fn render(minted: &MintedToken, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(&MintOutput {
            token: &minted.token,
            entry: &minted.entry,
        })?);
    }
    Ok(format!(
        "Token (shown only now; it is not stored anywhere):\n{}\n\n\
         Entry to add to \"tokens\" in the token file:\n{}",
        minted.token,
        serde_json::to_string_pretty(&minted.entry)?
    ))
}

/// What the files of `args` hold, one line each.
fn check(args: &CheckArgs) -> Result<Vec<String>> {
    ensure!(
        args.token_file.is_some() || args.oidc_config.is_some(),
        "Name a file to check: --token-file or --oidc-config"
    );
    let mut lines = Vec::new();
    if let Some(path) = &args.token_file {
        let summary = check_token_file(path)?;
        lines.push(format!(
            "{}: {} tokens, {} expired, {} without an expiry",
            path.display(),
            summary.tokens,
            summary.expired,
            summary.without_expiry
        ));
    }
    if let Some(path) = &args.oidc_config {
        let authenticator = OidcAuthenticator::from_config_file(path)?;
        lines.push(format!(
            "{}: issuers {}",
            path.display(),
            authenticator.issuers().join(", ")
        ));
    }
    Ok(lines)
}

pub async fn run(_app: MononokeApp, args: CommandArgs) -> Result<()> {
    match args.subcommand {
        TokenSubcommand::Check(args) => {
            for line in check(&args)? {
                println!("{line}");
            }
        }
        TokenSubcommand::Mint(args) => println!("{}", render(&mint(&args)?, args.json)?),
        TokenSubcommand::Hash => {
            let mut token = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut token)
                .context("Failed to read the token from standard input")?;
            println!("{}", hash_token(token.trim()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;

    use super::*;

    fn mint_args(args: &[&str]) -> MintArgs {
        #[derive(Parser)]
        struct TestArgs {
            #[clap(flatten)]
            mint: MintArgs,
        }
        TestArgs::parse_from(std::iter::once("mint").chain(args.iter().copied())).mint
    }

    fn identities(minted: &MintedToken) -> Vec<String> {
        minted
            .entry
            .identities
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[mononoke::test]
    fn mints_a_token_for_a_user_in_groups() -> Result<()> {
        let args = mint_args(&[
            "--user",
            "alice",
            "--group",
            "eng",
            "--group",
            "release",
            "--identity",
            "SERVICE_IDENTITY:ci",
            "--description",
            "laptop",
        ]);
        let minted = mint(&args)?;
        assert_eq!(
            identities(&minted),
            vec![
                "GROUP:eng",
                "GROUP:release",
                "SERVICE_IDENTITY:ci",
                "USER:alice"
            ]
        );
        assert_eq!(minted.entry.sha256, hash_token(&minted.token));
        assert_eq!(minted.entry.description.as_deref(), Some("laptop"));
        Ok(())
    }

    fn days_to_expiry(minted: &MintedToken) -> Result<i64> {
        let expires = chrono::DateTime::parse_from_rfc3339(
            minted.entry.expires.as_deref().expect("an expiry"),
        )?;
        Ok((expires.with_timezone(&Utc) - Utc::now()).num_days())
    }

    #[mononoke::test]
    fn expiry_is_days_from_now() -> Result<()> {
        let minted = mint(&mint_args(&["--user", "alice", "--expires-in-days", "30"]))?;
        let days = days_to_expiry(&minted)?;
        assert!((29..=30).contains(&days), "{days}");
        Ok(())
    }

    #[mononoke::test]
    fn tokens_expire_unless_asked_not_to() -> Result<()> {
        let days = days_to_expiry(&mint(&mint_args(&["--user", "alice"]))?)?;
        assert!((89..=90).contains(&days), "{days}");
        let minted = mint(&mint_args(&["--user", "alice", "--no-expiry"]))?;
        assert_eq!(minted.entry.expires, None);
        Ok(())
    }

    #[mononoke::test]
    fn check_reports_what_a_token_file_holds_or_why_it_does_not_load() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tokens.json");
        let check_file = || {
            check(&CheckArgs {
                token_file: Some(path.clone()),
                oidc_config: None,
            })
        };

        let entry = serde_json::to_string(&mint(&mint_args(&["--user", "alice"]))?.entry)?;
        std::fs::write(&path, format!(r#"{{"tokens": [{entry}]}}"#))?;
        let lines = check_file()?;
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].ends_with("1 tokens, 0 expired, 0 without an expiry"),
            "{}",
            lines[0]
        );

        std::fs::write(&path, format!(r#"{{"tokens": [{entry}, {entry}]}}"#))?;
        let error = format!("{:#}", check_file().expect_err("a duplicate entry"));
        assert!(error.contains("same sha256"), "{error}");

        let nothing = CheckArgs {
            token_file: None,
            oidc_config: None,
        };
        assert!(check(&nothing).is_err());
        Ok(())
    }

    #[mononoke::test]
    fn a_token_needs_an_identity() {
        assert!(mint(&mint_args(&[])).is_err());
    }

    #[mononoke::test]
    fn output_has_the_token_and_an_entry_without_it() -> Result<()> {
        let minted = mint(&mint_args(&["--user", "alice"]))?;

        let text = render(&minted, false)?;
        let (token_part, entry_part) = text.split_once("Entry to add").expect("two parts");
        assert!(token_part.contains(&minted.token));
        assert!(!entry_part.contains(&minted.token));
        assert!(entry_part.contains(&minted.entry.sha256));

        let json: serde_json::Value = serde_json::from_str(&render(&minted, true)?)?;
        assert_eq!(json["token"], minted.token);
        assert_eq!(json["entry"]["sha256"], minted.entry.sha256);
        assert_eq!(json["entry"]["identities"][0], "USER:alice");
        Ok(())
    }
}
