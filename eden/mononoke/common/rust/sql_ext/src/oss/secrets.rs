/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Secret references in the storage config.
//!
//! `user_secret` and `password_secret` are opaque strings in the config. Here
//! they name a file, `file:///absolute/path`, whose content is the secret; one
//! trailing newline is ignored. This is how a mounted secret volume looks, so
//! no secret store client is needed.

use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

const FILE_SCHEME: &str = "file://";

/// Read the secret that `reference` names. `what` says which one it is in errors.
pub(crate) fn read_secret(what: &str, reference: &str) -> Result<String> {
    let Some(path) = reference.strip_prefix(FILE_SCHEME) else {
        bail!(
            "unsupported {what} secret {reference:?}: secrets are read from files, \
             write it as file:///absolute/path"
        );
    };
    if !Path::new(path).is_absolute() {
        bail!("{what} secret {reference:?} must name an absolute path, as in file:///run/secrets/x");
    }
    let value = std::fs::read_to_string(path)
        .with_context(|| format!("while reading the {what} secret from {path}"))?;
    let value = value
        .strip_suffix('\n')
        .map_or(value.as_str(), |v| v.strip_suffix('\r').unwrap_or(v));
    if value.is_empty() {
        bail!("the {what} secret in {path} is empty");
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use mononoke_macros::mononoke;

    use super::*;

    fn secret_file(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file
    }

    #[mononoke::test]
    fn reads_file_and_drops_one_trailing_newline() {
        for (content, expected) in [
            ("s3cret", "s3cret"),
            ("s3cret\n", "s3cret"),
            ("s3cret\r\n", "s3cret"),
            ("s3cret\n\n", "s3cret\n"),
            (" s3cret ", " s3cret "),
        ] {
            let file = secret_file(content);
            let reference = format!("file://{}", file.path().display());
            assert_eq!(read_secret("password", &reference).unwrap(), expected);
        }
    }

    #[mononoke::test]
    fn rejects_anything_but_absolute_file_references() {
        for reference in [
            "mononoke",
            "a-secret-name",
            "vault://secrets/mononoke",
            "file://relative/path",
            "file:/run/secrets/x",
            "",
        ] {
            let err = read_secret("user", reference).unwrap_err().to_string();
            assert!(err.contains("file:///"), "{reference:?} gave: {err}");
        }
    }

    #[mononoke::test]
    fn rejects_missing_and_empty_files_without_leaking_content() {
        let err = read_secret("password", "file:///nonexistent/secret").unwrap_err();
        assert!(format!("{err:#}").contains("/nonexistent/secret"));

        let file = secret_file("\n");
        let reference = format!("file://{}", file.path().display());
        let err = read_secret("password", &reference).unwrap_err().to_string();
        assert!(err.contains("is empty"), "{err}");
    }
}
