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
    // What does not parse is not shown: it may be the secret itself.
    let Some(path) = reference.strip_prefix(FILE_SCHEME) else {
        bail!(
            "the {what} secret is not a file reference (its value is not shown): \
             secrets are read from files, write it as file:///absolute/path"
        );
    };
    if !Path::new(path).is_absolute() {
        bail!(
            "the {what} secret reference does not name an absolute path (its value is not shown): \
             write it as file:///absolute/path"
        );
    }
    check_permissions(what, path)?;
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

/// Others must not be able to change what the server logs in with. That
/// they can read it is only worth a warning: mounted secret volumes are
/// often world-readable inside a container that has a single user.
#[cfg(unix)]
fn check_permissions(what: &str, path: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    let metadata = std::fs::metadata(path)
        .with_context(|| format!("while reading the {what} secret from {path}"))?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o002 != 0 {
        bail!("the {what} secret file {path} is writable by every user (mode {mode:o})");
    }
    if mode & 0o004 != 0 {
        let mut warned = WARNED.lock().expect("lock poisoned");
        if !warned.iter().any(|p| p == path) {
            warned.push(path.to_string());
            tracing::warn!(
                "the {} secret file {} is readable by every user (mode {:o})",
                what,
                path,
                mode
            );
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_what: &str, _path: &str) -> Result<()> {
    Ok(())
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
    fn a_rejected_reference_is_not_shown() {
        // Someone put the password where its reference belongs.
        for reference in ["hunter2-the-actual-password", "file://hunter2/relative"] {
            let err = format!("{:#}", read_secret("password", reference).unwrap_err());
            assert!(!err.contains("hunter2"), "{err}");
            assert!(err.contains("password secret"), "{err}");
        }
    }

    #[cfg(unix)]
    #[mononoke::test]
    fn a_file_others_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let file = secret_file("s3cret");
        let reference = format!("file://{}", file.path().display());
        for (mode, ok) in [(0o600, true), (0o640, true), (0o644, true), (0o666, false)] {
            std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            let res = read_secret("password", &reference);
            assert_eq!(res.is_ok(), ok, "mode {mode:o}: {res:?}");
            if let Err(err) = res {
                assert!(!err.to_string().contains("s3cret"));
            }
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
