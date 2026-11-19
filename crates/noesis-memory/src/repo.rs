//! Repo identity (D4): memories belong to a repo, keyed by its normalized
//! remote URL, so clones and worktrees of one repo share them. A repo with
//! no remote is keyed by its root path.

/// `git@github.com:Org/Repo.git`, `https://user@github.com/Org/Repo` and
/// `ssh://git@github.com/Org/Repo.git/` all become `github.com/org/repo`.
pub fn normalize_remote(url: &str) -> String {
    let mut s = url.trim();
    if let Some((_, rest)) = s.split_once("://") {
        s = rest;
    } else if let Some((host, path)) = scp_like(s) {
        return finish(&format!("{host}/{path}"));
    }
    // Drop `user@` before the host.
    let s = match s.split_once('/') {
        Some((host, path)) => format!("{}/{path}", host.rsplit('@').next().unwrap_or(host)),
        None => s.rsplit('@').next().unwrap_or(s).to_string(),
    };
    finish(&s)
}

/// `user@host:path` (scp-like syntax, no scheme).
fn scp_like(s: &str) -> Option<(&str, &str)> {
    let (left, path) = s.split_once(':')?;
    if left.contains('/') || path.starts_with("//") {
        return None;
    }
    Some((left.rsplit('@').next().unwrap_or(left), path))
}

fn finish(s: &str) -> String {
    let s = s.trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    s.trim_matches('/').to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_forms_normalize_to_one_id() {
        for url in [
            "git@github.com:Org/Repo.git",
            "https://github.com/Org/Repo",
            "https://user@github.com/org/repo.git",
            "ssh://git@github.com/Org/Repo.git/",
        ] {
            assert_eq!(normalize_remote(url), "github.com/org/repo", "{url}");
        }
        assert_eq!(normalize_remote("/srv/git/repo.git"), "srv/git/repo");
    }
}
