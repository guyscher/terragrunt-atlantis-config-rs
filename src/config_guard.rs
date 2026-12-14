//! The scan the cli engine runs before it starts terragrunt. A port of
//! `cmd/config_guard.go`.
//!
//! The library engine evaluates configs itself and can refuse to run a
//! command when it meets one. The cli engine cannot: evaluation happens
//! inside the terragrunt binary. So before starting it, every file of the
//! checkout is read, and generation is refused when one of them calls a
//! function that runs a program, or is a symlink out of the checkout.
//! `--allow-config-command-execution` skips the scan.

use crate::gojson::{self, Json};
use crate::hclsyntax::{self, Reject};
use crate::paths;
use crate::value::Res;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The terragrunt functions that run a program.
const EXEC_FUNCTIONS: [&str; 2] = ["run_cmd", "sops_decrypt_file"];

pub const ALLOW_WARNING: &str = "--allow-config-command-execution: repository config code runs with this process's credentials and can read its environment (e.g. via /proc/<pid>/environ); use only on trusted repositories";

/// Deeply nested expressions are followed by recursion; the scan runs on a
/// thread with room for that.
const SCAN_STACK: usize = 256 * 1024 * 1024;

/// `guardConfigTree`: fails when a file under the git root that encloses
/// `root` (or under `root`, outside a git working tree) would make
/// terragrunt run a command.
pub fn guard_config_tree(root: &str) -> Res<()> {
    let root = root.to_string();
    std::thread::Builder::new()
        .stack_size(SCAN_STACK)
        .spawn(move || scan(&root))
        .map_err(|e| format!("could not start the config scan: {e}"))?
        .join()
        .map_err(|_| "the config scan failed".to_string())?
}

fn scan(root: &str) -> Res<()> {
    let scan_root = find_git_root(&paths::abs(root)).unwrap_or_else(|| root.to_string());
    let refused = |path: &Path, reason: String| -> String {
        format!(
            "config file {:?} {reason}, which generation refuses to run; pass --allow-config-command-execution to override",
            path.to_string_lossy()
        )
    };
    let io_error = |op: &str, path: &Path, e: std::io::Error| -> String {
        format!("{op} {}: {e}", path.to_string_lossy())
    };

    // `filepath.WalkDir`: depth first, the entries of a directory by name.
    // A directory that cannot be read ends the walk with an error.
    let root_path = PathBuf::from(&scan_root);
    let root_meta =
        std::fs::symlink_metadata(&root_path).map_err(|e| io_error("lstat", &root_path, e))?;
    let mut pending: Vec<(PathBuf, std::fs::FileType)> = vec![(root_path, root_meta.file_type())];
    while let Some((path, kind)) = pending.pop() {
        if kind.is_dir() {
            // Git's own files are never part of a pull request. Everything
            // else is read: a pull request can commit into ignored
            // directories with `git add -f`.
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let mut entries: Vec<(OsString, std::fs::FileType)> = Vec::new();
            for entry in std::fs::read_dir(&path).map_err(|e| io_error("open", &path, e))? {
                let entry = entry.map_err(|e| io_error("readdir", &path, e))?;
                let kind = entry
                    .file_type()
                    .map_err(|e| io_error("lstat", &entry.path(), e))?;
                entries.push((entry.file_name(), kind));
            }
            // Pushed in reverse so that they come off the stack by name.
            entries.sort_by(|a, b| b.0.as_encoded_bytes().cmp(a.0.as_encoded_bytes()));
            for (name, kind) in entries {
                pending.push((path.join(name), kind));
            }
            continue;
        }
        if kind.is_symlink() {
            // A committed symlink must not bring in files from outside the
            // checkout, where this scan does not look. One that stays
            // inside is read at the place it points to.
            let resolved = std::fs::canonicalize(&path)
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            if !resolved
                .as_deref()
                .is_some_and(|r| path_within(&scan_root, r))
            {
                let reason = format!(
                    "is a symlink resolving outside the checkout ({:?})",
                    resolved.unwrap_or_default()
                );
                return Err(refused(&path, reason));
            }
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        // Terragrunt reads a file as JSON when its name ends in exactly
        // `.json`, and as HCL otherwise, whatever the name.
        let is_json = path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().ends_with(b".json"));
        let verdict = if is_json {
            json_executes_commands(&raw)
        } else {
            hcl_executes_commands(&raw)
        };
        if let Some(reason) = verdict {
            return Err(refused(&path, reason));
        }
    }
    Ok(())
}

/// `pathWithin`: whether `path` is `scan_root` or below it. Lexical: both
/// are expected to be resolved already.
fn path_within(scan_root: &str, path: &str) -> bool {
    paths::rel(scan_root, path).is_ok_and(|rel| rel != ".." && !rel.starts_with("../"))
}

/// `findGitRoot`: the nearest directory at or above `dir` that has a `.git`
/// entry.
fn find_git_root(dir: &str) -> Option<String> {
    let mut dir = dir.to_string();
    loop {
        if std::fs::metadata(paths::join2(&dir, ".git")).is_ok() {
            return Some(dir);
        }
        let parent = paths::dir(&dir);
        if parent == dir {
            return None;
        }
        dir = parent;
    }
}

fn mentions_exec_function(text: &[u8]) -> bool {
    EXEC_FUNCTIONS
        .iter()
        .any(|name| text.windows(name.len()).any(|w| w == name.as_bytes()))
}

fn first_exec_call<'a>(calls: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    calls.into_iter().find(|c| EXEC_FUNCTIONS.contains(c))
}

const TOO_DEEP: &str = "is nested too deeply to be checked for command execution";

/// Why a file read as HCL is refused, if it is. A file that does not parse
/// is not a config terragrunt can evaluate, and passes. A function's name
/// cannot be written any other way in HCL, so a file that does not contain
/// one of the names needs no parsing.
fn hcl_executes_commands(raw: &[u8]) -> Option<String> {
    if !mentions_exec_function(raw) {
        return None;
    }
    match hclsyntax::parse_config(raw) {
        Ok(body) => first_exec_call(body.calls()).map(|name| format!("calls {name:?}")),
        Err(Reject::Syntax) => None,
        Err(Reject::TooDeep) => Some(TOO_DEEP.to_string()),
    }
}

/// `jsonConfigExecutesCommands`: why a JSON file is refused, if it is.
/// Every string in it, keys included, is read as an HCL template, as
/// terragrunt would. A file that is not JSON is refused: HCL's own JSON
/// reader may still make something of it.
fn json_executes_commands(raw: &[u8]) -> Option<String> {
    let Some(doc) = gojson::decode_first(raw) else {
        return Some("cannot be decoded as JSON".to_string());
    };
    fn template(text: &str) -> Option<String> {
        if !mentions_exec_function(text.as_bytes()) {
            return None;
        }
        match hclsyntax::template_calls(text.as_bytes()) {
            Ok(calls) => first_exec_call(calls.iter().map(String::as_str))
                .map(|name| format!("calls {name:?}")),
            Err(Reject::Syntax) => None,
            Err(Reject::TooDeep) => Some(TOO_DEEP.to_string()),
        }
    }
    fn walk(value: &Json) -> Option<String> {
        match value {
            Json::Str(text) => template(text),
            Json::Arr(items) => items.iter().find_map(walk),
            Json::Obj(members) => {
                // The original decodes into a map: of members with the
                // same key only the last is there to be looked at.
                let mut later: HashSet<&str> = HashSet::new();
                let mut last = vec![false; members.len()];
                for (i, (key, _)) in members.iter().enumerate().rev() {
                    last[i] = later.insert(key);
                }
                members
                    .iter()
                    .zip(last)
                    .filter(|(_, is_last)| *is_last)
                    .find_map(|((key, value), _)| template(key).or_else(|| walk(value)))
            }
            Json::Null | Json::Bool(_) | Json::Number => None,
        }
    }
    walk(&doc)
}

/// `scrubbedEnv`: this process's environment without the variables that
/// carry credentials, for the terragrunt process that evaluates the
/// repository's configs. It limits what code in a config can reach; it is
/// not a boundary (a child can read its parent's environment through
/// `/proc`), the scan above is.
pub fn scrubbed_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(key, _)| !is_credential(&key.to_string_lossy()))
        .collect()
}

fn is_credential(key: &str) -> bool {
    let upper = key.to_uppercase();
    upper.starts_with("ATLANTIS_")
        || matches!(
            upper.as_str(),
            "GITHUB_TOKEN"
                | "GH_TOKEN"
                | "GH_ENTERPRISE_TOKEN"
                | "GITLAB_TOKEN"
                | "GITLAB_CI_TOKEN"
                | "BITBUCKET_TOKEN"
                | "AZURE_DEVOPS_TOKEN"
                | "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "GIT_ASKPASS"
                | "NETRC"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hcl(src: &str) -> Option<String> {
        hcl_executes_commands(src.as_bytes())
    }

    fn json(src: &str) -> Option<String> {
        json_executes_commands(src.as_bytes())
    }

    #[test]
    fn hcl_calls_are_found_wherever_they_are() {
        assert_eq!(
            hcl("locals { x = run_cmd(\"sh\", \"-c\", \"true\") }").as_deref(),
            Some("calls \"run_cmd\"")
        );
        assert_eq!(
            hcl("terraform {\n  extra_arguments \"x\" {\n    arguments = [sops_decrypt_file(\"s.yaml\")]\n  }\n}\n")
                .as_deref(),
            Some("calls \"sops_decrypt_file\"")
        );
        assert!(hcl("inputs = {\n  x = \"a-${run_cmd (\"true\")}\"\n}\n").is_some());
        assert!(hcl("a = <<EOT\n${run_cmd/* c */(\"true\")}\nEOT\n").is_some());
    }

    #[test]
    fn hcl_that_only_mentions_a_function_passes() {
        assert_eq!(hcl("locals { x = \"ok\" }"), None);
        assert_eq!(
            hcl("# run_cmd(\"x\")\nlocals { x = \"run_cmd()\" }\n"),
            None
        );
        assert_eq!(hcl("x = \"$${run_cmd()}\"\n"), None);
        assert_eq!(hcl("x = other::run_cmd()\n"), None);
        assert_eq!(hcl("x = run_cmd\n"), None);
        // Not HCL: terragrunt cannot evaluate it either.
        assert_eq!(
            hcl("To run commands see run_cmd and sops_decrypt_file docs.\n"),
            None
        );
        assert_eq!(hcl("x = run_cmd(\n"), None);
    }

    #[test]
    fn json_strings_and_keys_are_templates() {
        let call = Some("calls \"run_cmd\"".to_string());
        assert_eq!(json(r#"{"locals": {"x": "${run_cmd(\"sh\")}"}}"#), call);
        assert_eq!(json(r#"{"locals": {"x": "${run_cmd(\"sh\")}"}}"#), call);
        assert_eq!(
            json(r#"{"locals": {"n": 1e400, "x": "${run_cmd(\"sh\")}"}}"#),
            call
        );
        assert_eq!(
            json(r#"{"locals": {"x": {"${run_cmd(\"sh\")}": "v"}}}"#),
            call
        );
        assert_eq!(json(r#"{"locals": {"x": "${run_cmd (\"sh\")}"}}"#), call);
        assert_eq!(json(r#"{"locals": {"x": "${run_cmd/**/(\"sh\")}"}}"#), call);
        assert_eq!(json(r#"[["${run_cmd()}"]]"#), call);
        assert_eq!(
            json(r#"{"locals": {"x": "ok"}, "terraform": {"source": "."}}"#),
            None
        );
        assert_eq!(
            json(r#"{"x": "run_cmd()", "y": "$${run_cmd()}", "z": "${run_cmd(}"}"#),
            None
        );
    }

    #[test]
    fn json_that_cannot_be_decoded_is_refused() {
        let refused = Some("cannot be decoded as JSON".to_string());
        assert_eq!(json(r#"{"locals": "#), refused);
        assert_eq!(json(""), refused);
        assert_eq!(json("locals { x = 1 }"), refused);
        // Only the first value of the file is decoded.
        assert_eq!(json("{} \"${run_cmd()}\""), None);
    }

    #[test]
    fn a_repeated_json_key_hides_the_earlier_value() {
        assert_eq!(json(r#"{"x": "${run_cmd()}", "x": "ok"}"#), None);
        assert!(json(r#"{"x": "ok", "x": "${run_cmd()}"}"#).is_some());
    }

    #[test]
    fn credentials_are_scrubbed() {
        for key in [
            "ATLANTIS_GH_TOKEN",
            "atlantis_gh_webhook_secret",
            "GITHUB_TOKEN",
            "Gh_Token",
            "SSH_AUTH_SOCK",
            "NETRC",
        ] {
            assert!(is_credential(key), "{key}");
        }
        for key in [
            "PATH",
            "TERRAGRUNT_TFPATH",
            "AWS_ACCESS_KEY_ID",
            "MY_GITHUB_TOKEN",
            "ATLANTIS",
        ] {
            assert!(!is_credential(key), "{key}");
        }
    }

    #[test]
    fn containment_is_lexical() {
        assert!(path_within("/repo", "/repo"));
        assert!(path_within("/repo", "/repo/a/b"));
        assert!(path_within("/repo", "/repo/..x"));
        assert!(!path_within("/repo", "/repo2/a"));
        assert!(!path_within("/repo", "/"));
        assert!(!path_within("/repo/a", "/repo/b"));
    }

    #[test]
    fn scans_a_tree() {
        let root = std::env::temp_dir().join(format!("tac-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("live/app/terragrunt.hcl", "locals {\n  x = \"ok\"\n}\n");
        write("README.md", "See run_cmd.\n");
        let root_str = std::fs::canonicalize(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // Somewhere above the temporary directory may be a git working
        // tree; a `.git` here makes this directory the one scanned.
        write(".git/config", "x = run_cmd()\n");
        assert_eq!(guard_config_tree(&root_str), Ok(()));

        // A hidden directory, a name that is not `.hcl`, and a file that
        // nothing includes are all read.
        write(
            ".tg/common.tgconf",
            "locals {\n  x = run_cmd(\"true\")\n}\n",
        );
        let err = guard_config_tree(&format!("{root_str}/live")).unwrap_err();
        assert!(
            err.contains("common.tgconf") && err.contains("calls \"run_cmd\""),
            "{err}"
        );
        assert!(err.contains("--allow-config-command-execution"), "{err}");
        std::fs::remove_file(root.join(".tg/common.tgconf")).unwrap();

        write("live/app/bad.json", "{");
        let err = guard_config_tree(&root_str).unwrap_err();
        assert!(err.contains("cannot be decoded as JSON"), "{err}");
        std::fs::remove_file(root.join("live/app/bad.json")).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/", root.join("live/out")).unwrap();
            let err = guard_config_tree(&root_str).unwrap_err();
            assert!(
                err.contains("symlink resolving outside the checkout"),
                "{err}"
            );
            std::fs::remove_file(root.join("live/out")).unwrap();
            std::os::unix::fs::symlink("app", root.join("live/inside")).unwrap();
            assert_eq!(guard_config_tree(&root_str), Ok(()));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
