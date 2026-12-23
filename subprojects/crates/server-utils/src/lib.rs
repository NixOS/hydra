//! Code shared by the queue runner, hydra-ad-hoc and hydra-ws. It binds
//! listen sockets and reads bearer token files. With the `grpc` feature it
//! also sets up the gRPC server.

use std::path::PathBuf;

#[cfg(feature = "grpc")]
mod grpc;
mod listen;

#[cfg(feature = "grpc")]
pub use grpc::{MtlsConfig, ServeError, TokenAuth, TokenList, serve};
pub use listen::{BindSocket, InheritedSockets, Listener};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("reading mTLS material")]
    Mtls(#[source] std::io::Error),

    #[error("reading token file")]
    TokenFile(#[source] std::io::Error),

    #[error("token file `{0}` is empty")]
    EmptyTokenFile(PathBuf),
}

/// A bearer token, optionally limiting which features a builder using it may
/// claim. For each list, `None` allows any feature and an empty list allows
/// none.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct TokenEntry {
    pub token: String,
    #[serde(default)]
    pub allowed_supported_features: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_mandatory_features: Option<Vec<String>>,
}

impl TokenEntry {
    /// Parses a token file, which holds a TOML [`TokenEntry`] or a plain-text token.
    #[must_use]
    pub fn parse(content: &str) -> Self {
        toml::from_str(content).unwrap_or_else(|_| Self {
            token: content.trim().to_owned(),
            allowed_supported_features: None,
            allowed_mandatory_features: None,
        })
    }

    /// The `claimed` features not in `allowed`. `None` allows all.
    #[must_use]
    pub fn disallowed<'a>(claimed: &'a [String], allowed: Option<&[String]>) -> Vec<&'a str> {
        let Some(allowed) = allowed else {
            return vec![];
        };
        claimed
            .iter()
            .filter(|f| !allowed.contains(f))
            .map(String::as_str)
            .collect()
    }
}

/// Reads the configured gRPC auth tokens (see [`TokenEntry::parse`]).
///
/// Fails closed: if token paths are configured, every file must be readable
/// and non-empty. A broken token file must never silently disable authentication.
pub fn load_token_list(paths: Option<&[PathBuf]>) -> Result<Option<Vec<TokenEntry>>, Error> {
    let Some(paths) = paths else {
        return Ok(None);
    };
    paths
        .iter()
        .map(|p| {
            let entry = TokenEntry::parse(&fs_err::read_to_string(p).map_err(Error::TokenFile)?);
            if entry.token.trim().is_empty() {
                return Err(Error::EmptyTokenFile(p.clone()));
            }
            Ok(entry)
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Error, TokenEntry, load_token_list};

    fn write_token(dir: &tempfile::TempDir, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        fs_err::write(&path, content).unwrap();
        path
    }

    #[test]
    fn no_token_paths_disables_auth() {
        assert!(load_token_list(None).unwrap().is_none());
    }

    #[test]
    fn empty_token_paths_rejects_everything() {
        assert_eq!(load_token_list(Some(&[])).unwrap(), Some(vec![]));
    }

    #[test]
    fn reads_and_trims_all_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            write_token(&dir, "a", "token-a\n"),
            write_token(&dir, "b", "  token-b  "),
        ];
        let tokens: Vec<_> = load_token_list(Some(&paths))
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|e| e.token)
            .collect();
        assert_eq!(tokens, ["token-a", "token-b"]);
    }

    #[test]
    fn reads_toml_token_entries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [write_token(
            &dir,
            "a",
            "token = \"token-a\"\nallowed_supported_features = [\"kvm\"]\n",
        )];
        assert_eq!(
            load_token_list(Some(&paths)).unwrap(),
            Some(vec![TokenEntry {
                token: "token-a".to_owned(),
                allowed_supported_features: Some(vec!["kvm".to_owned()]),
                allowed_mandatory_features: None,
            }])
        );
    }

    #[test]
    fn missing_token_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            write_token(&dir, "a", "token-a"),
            dir.path().join("does-not-exist"),
            write_token(&dir, "c", "token-c"),
        ];
        assert!(matches!(
            load_token_list(Some(&paths)),
            Err(Error::TokenFile(_))
        ));
    }

    #[test]
    fn empty_token_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let empty = write_token(&dir, "empty", " \n\t\n");
        let paths = [write_token(&dir, "a", "token-a"), empty.clone()];
        assert!(matches!(
            load_token_list(Some(&paths)),
            Err(Error::EmptyTokenFile(p)) if p == empty
        ));
    }

    #[test]
    fn disallowed_features() {
        let claimed = ["kvm".to_owned(), "big".to_owned()];
        assert!(TokenEntry::disallowed(&claimed, None).is_empty());
        assert_eq!(
            TokenEntry::disallowed(&claimed, Some(&["kvm".to_owned()])),
            ["big"]
        );
        assert_eq!(TokenEntry::disallowed(&claimed, Some(&[])), ["kvm", "big"]);
    }
}
