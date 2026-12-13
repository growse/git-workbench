//! Finding API tokens: environment variables first, then whatever `gh` or
//! `glab` saved when the user logged in (config file or system keyring). The
//! files and keyring are read directly; neither tool needs to be installed.

use crate::forge::Kind;
use base64::Engine;
use std::path::PathBuf;
use yaml_serde::Value;

/// Deliberately not `Debug`, so it can't end up in a log or error message.
pub struct Token {
    pub secret: String,
    /// GitLab wants OAuth tokens in a different header than access tokens.
    pub oauth: bool,
}

/// Hosts the user has told `gh`, `glab` or us about.
pub struct Hosts {
    pub github: Vec<String>,
    pub gitlab: Vec<String>,
}

impl Hosts {
    pub fn load() -> Self {
        let of = |kind, var| {
            let mut hosts = configs(kind)
                .iter()
                .filter_map(Value::as_mapping)
                .flat_map(|m| m.keys().filter_map(Value::as_str))
                .map(str::to_lowercase)
                .collect::<Vec<_>>();
            hosts.extend(env(var).map(|h| bare_host(&h)));
            hosts
        };
        Hosts {
            github: of(Kind::GitHub, "GH_HOST"),
            gitlab: of(Kind::GitLab, "GITLAB_HOST"),
        }
    }
}

pub fn token(kind: Kind, host: &str) -> Option<Token> {
    env_token(kind, host, env)
        .map(|secret| Token {
            secret,
            oauth: false,
        })
        .or_else(|| {
            configs(kind)
                .iter()
                .find_map(|c| saved_token(kind, host, c, keyring))
        })
}

fn env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

/// `GITLAB_HOST` may be given as a URL.
fn bare_host(h: &str) -> String {
    let h = h.split_once("://").map_or(h, |(_, r)| r);
    h.trim_end_matches('/').to_lowercase()
}

/// A token from the environment, but only if it's meant for this host: the
/// host comes from a git remote, which shouldn't be able to attract tokens
/// for somewhere else.
fn env_token(kind: Kind, host: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let host_is = |var: &str| env(var).is_some_and(|h| bare_host(&h) == host);
    let vars: &[&str] = match kind {
        Kind::GitHub if host == "github.com" || host.ends_with(".ghe.com") => {
            &["GH_TOKEN", "GITHUB_TOKEN"]
        }
        Kind::GitHub if host_is("GH_HOST") => &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"],
        Kind::GitLab if host_is("GITLAB_HOST") => &["GITLAB_TOKEN"],
        Kind::GitLab if host == "gitlab.com" && env("GITLAB_HOST").is_none() => &["GITLAB_TOKEN"],
        _ => &[],
    };
    vars.iter().find_map(|v| env(v))
}

/// The per-host sections of the CLI's config files, most important first.
fn configs(kind: Kind) -> Vec<Value> {
    let (dir_var, dir, windows_dir, file) = match kind {
        Kind::GitHub => ("GH_CONFIG_DIR", "gh", "GitHub CLI", "hosts.yml"),
        Kind::GitLab => ("GLAB_CONFIG_DIR", "glab-cli", "glab-cli", "config.yml"),
    };
    let dirs = match env(dir_var) {
        Some(d) => vec![PathBuf::from(d)],
        None => {
            let home = std::env::home_dir().unwrap_or_default();
            let mut dirs = vec![];
            dirs.extend(env("XDG_CONFIG_HOME").map(|d| PathBuf::from(d).join(dir)));
            dirs.push(home.join(".config").join(dir));
            if cfg!(target_os = "macos") {
                dirs.push(home.join("Library/Application Support").join(dir));
            }
            if cfg!(windows) {
                for var in ["APPDATA", "LOCALAPPDATA"] {
                    dirs.extend(env(var).map(|d| PathBuf::from(d).join(windows_dir)));
                }
            }
            dirs
        }
    };
    dirs.iter()
        .filter_map(|d| std::fs::read_to_string(d.join(file)).ok())
        .filter_map(|text| parse_hosts(kind, &text))
        .collect()
}

fn parse_hosts(kind: Kind, text: &str) -> Option<Value> {
    // glab has been known to write `token: !!null glpat-…`, which it then
    // reads back happily but is a type error to anyone else.
    let v: Value = yaml_serde::from_str(&text.replace("!!null ", "")).ok()?;
    match kind {
        Kind::GitHub => Some(v),
        Kind::GitLab => v.get("hosts").cloned(),
    }
}

/// A host's token from its config section, or from the keyring entry that
/// the CLI would have put it in.
fn saved_token(
    kind: Kind,
    host: &str,
    hosts: &Value,
    keyring: impl Fn(&str, &str) -> Option<String>,
) -> Option<Token> {
    let cfg = hosts.get(host)?;
    let field = |k: &str| cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let truthy = |k: &str| {
        cfg.get(k)
            .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"))
    };
    let secret = match kind {
        Kind::GitHub => field("oauth_token").map(str::to_string).or_else(|| {
            let service = format!("gh:{host}");
            // The entry without a user is the active account's.
            keyring(&service, "").or_else(|| keyring(&service, field("user")?))
        }),
        Kind::GitLab => field("token").map(str::to_string).or_else(|| {
            keyring(&format!("glab:{host}:token"), "")
                .or_else(|| keyring(&format!("glab:{host}"), ""))
        }),
    }?;
    Some(Token {
        secret,
        oauth: truthy("is_oauth2"),
    })
}

fn keyring(service: &str, user: &str) -> Option<String> {
    let secret = String::from_utf8(read_keyring(service, user)?).ok()?;
    decode_secret(&secret)
}

// The keyring crate covers Linux and the BSDs, but elsewhere it disagrees
// with the Go library that both CLIs use about how entries are identified.

/// The crate refuses an empty user, which is what glab saves tokens under.
#[cfg(target_os = "macos")]
fn read_keyring(service: &str, user: &str) -> Option<Vec<u8>> {
    security_framework::passwords::get_generic_password(service, user).ok()
}

/// The crate would look for `user.service`, with a UTF-16 password.
#[cfg(windows)]
fn read_keyring(service: &str, user: &str) -> Option<Vec<u8>> {
    // Sets up the default store that keyring_core uses.
    keyring::Entry::store_status().as_ref().ok()?;
    let target = format!("{service}:{user}");
    let modifiers = std::collections::HashMap::from([("target", target.as_str())]);
    keyring_core::Entry::new_with_modifiers(service, user, &modifiers)
        .and_then(|e| e.get_secret())
        .ok()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn read_keyring(service: &str, user: &str) -> Option<Vec<u8>> {
    keyring::Entry::new(service, user)
        .and_then(|e| e.get_secret())
        .ok()
}

/// The Go keyring library that both CLIs use base64-encodes secrets on macOS.
fn decode_secret(s: &str) -> Option<String> {
    let secret = match s.strip_prefix("go-keyring-base64:") {
        Some(b64) => {
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            String::from_utf8(bytes).ok()?
        }
        None => s.to_string(),
    };
    Some(secret).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_tokens_only_go_to_their_own_host() {
        let get = |vars: &[(&str, &str)], kind, host| {
            env_token(kind, host, |v| {
                vars.iter()
                    .find(|(k, _)| *k == v)
                    .map(|(_, x)| x.to_string())
            })
        };
        let vars = [
            ("GITHUB_TOKEN", "hub"),
            ("GH_ENTERPRISE_TOKEN", "ent"),
            ("GITLAB_TOKEN", "lab"),
        ];
        use Kind::*;
        assert_eq!(get(&vars, GitHub, "github.com").as_deref(), Some("hub"));
        assert_eq!(get(&vars, GitLab, "gitlab.com").as_deref(), Some("lab"));
        assert_eq!(get(&vars, GitHub, "github.evil.example"), None);
        assert_eq!(get(&vars, GitLab, "gitlab.evil.example"), None);

        let vars = [
            vars.as_slice(),
            &[
                ("GH_TOKEN", "first"),
                ("GH_HOST", "ghe.corp"),
                ("GITLAB_HOST", "https://Git.corp/"),
            ],
        ]
        .concat();
        assert_eq!(get(&vars, GitHub, "github.com").as_deref(), Some("first"));
        assert_eq!(get(&vars, GitHub, "ghe.corp").as_deref(), Some("ent"));
        assert_eq!(get(&vars, GitLab, "git.corp").as_deref(), Some("lab"));
        assert_eq!(get(&vars, GitLab, "gitlab.com"), None);
    }

    fn saved(
        kind: Kind,
        host: &str,
        yaml: &str,
        ring: &[(&str, &str, &str)],
    ) -> Option<(String, bool)> {
        let hosts = parse_hosts(kind, yaml).unwrap();
        saved_token(kind, host, &hosts, |s, u| {
            ring.iter()
                .find(|e| (e.0, e.1) == (s, u))
                .map(|e| e.2.to_string())
        })
        .map(|t| (t.secret, t.oauth))
    }

    #[test]
    fn reads_gh_logins() {
        let plain = "github.com:\n  oauth_token: abc\n  user: me\n";
        let some = |s: &str| Some((s.to_string(), false));
        assert_eq!(saved(Kind::GitHub, "github.com", plain, &[]), some("abc"));
        assert_eq!(saved(Kind::GitHub, "other.com", plain, &[]), None);

        let ring = "github.com:\n  users:\n    me:\n  user: me\n";
        let entry = [("gh:github.com", "", "active")];
        assert_eq!(
            saved(Kind::GitHub, "github.com", ring, &entry),
            some("active")
        );
        let entry = [("gh:github.com", "me", "mine")];
        assert_eq!(
            saved(Kind::GitHub, "github.com", ring, &entry),
            some("mine")
        );
        assert_eq!(saved(Kind::GitHub, "github.com", ring, &[]), None);
    }

    #[test]
    fn reads_glab_logins() {
        let yaml = "git_protocol: ssh\nhosts:\n  gitlab.com:\n    token: !!null glpat-1\n  \
                    git.corp:\n    token: oa\n    is_oauth2: \"true\"\n  ring.corp:\n    use_keyring: \"true\"\n";
        let get = |h, ring: &[_]| saved(Kind::GitLab, h, yaml, ring);
        assert_eq!(get("gitlab.com", &[]), Some(("glpat-1".into(), false)));
        assert_eq!(get("git.corp", &[]), Some(("oa".into(), true)));
        assert_eq!(get("ring.corp", &[]), None);
        for service in ["glab:ring.corp:token", "glab:ring.corp"] {
            assert_eq!(
                get("ring.corp", &[(service, "", "k")]),
                Some(("k".into(), false))
            );
        }
    }

    #[test]
    fn decodes_go_keyring_secrets() {
        assert_eq!(decode_secret("plain").as_deref(), Some("plain"));
        assert_eq!(
            decode_secret("go-keyring-base64:aGk=").as_deref(),
            Some("hi")
        );
        assert_eq!(decode_secret("go-keyring-base64:!"), None);
        assert_eq!(decode_secret(""), None);
    }
}
