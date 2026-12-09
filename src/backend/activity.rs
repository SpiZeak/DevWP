//! Per-site activity: when a site's files last changed and whether its git
//! checkout holds work that would be lost on delete. Drives the "inactive"
//! markers, sorting and filtering in the site list.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Sites untouched for longer than this are flagged as aging.
pub const AGING_AFTER: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// Sites untouched for longer than this are flagged as inactive.
pub const STALE_AFTER: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// Installed dependencies: only the directory's own mtime is counted, so an
/// install still registers as activity without walking 100k+ files.
const SKIP_CONTENTS: &[&str] = &["node_modules", "vendor"];
/// Ignored entirely. `.git` changes on every `git status` or background
/// fetch (IDEs, prompts), which says nothing about work on the site; real
/// commits are read from git instead.
const IGNORE: &[&str] = &[".git"];

#[derive(Debug, Clone, PartialEq)]
pub struct GitActivity {
    pub last_commit: Option<SystemTime>,
    /// Entries in `git status --porcelain` (modified, staged and untracked).
    pub uncommitted: usize,
    /// Commits ahead of the upstream, as of the last fetch. `None` when the
    /// branch has no upstream.
    pub unpushed: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SiteActivity {
    /// Newest mtime in the site directory (see [`SKIP_CONTENTS`]).
    pub last_modified: Option<SystemTime>,
    /// `None` when the site is not a git repository or git is unavailable.
    pub git: Option<GitActivity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Staleness {
    Fresh,
    Aging,
    Stale,
}

impl SiteActivity {
    /// Latest sign of work: a file change or a commit, whichever is newer.
    pub fn last_active(&self) -> Option<SystemTime> {
        let commit = self.git.as_ref().and_then(|g| g.last_commit);
        self.last_modified.max(commit)
    }

    pub fn staleness(&self, now: SystemTime) -> Staleness {
        match self.last_active().map(|t| age(t, now)) {
            Some(a) if a >= STALE_AFTER => Staleness::Stale,
            Some(a) if a >= AGING_AFTER => Staleness::Aging,
            Some(_) => Staleness::Fresh,
            // No readable files at all: nothing recent to protect.
            None => Staleness::Stale,
        }
    }

    /// Uncommitted files or commits not yet pushed.
    pub fn has_unsaved_work(&self) -> bool {
        self.git
            .as_ref()
            .is_some_and(|g| g.uncommitted > 0 || g.unpushed.is_some_and(|n| n > 0))
    }

    /// A git checkout that is clean and fully pushed. Sites without git (or
    /// without an upstream) cannot be verified and never count as clean.
    pub fn git_verified_clean(&self) -> bool {
        self.git
            .as_ref()
            .is_some_and(|g| g.uncommitted == 0 && g.unpushed == Some(0))
    }

    /// Inactive and nothing in git that a delete would lose.
    pub fn is_removable(&self, now: SystemTime) -> bool {
        self.staleness(now) == Staleness::Stale && self.git_verified_clean()
    }

    /// Uncommitted files plus unpushed commits; 0 when not a git repository.
    pub fn unsaved_work_count(&self) -> usize {
        self.git
            .as_ref()
            .map_or(0, |git| git.uncommitted + git.unpushed.unwrap_or(0))
    }

    /// Short description of unsaved git work, e.g. "3 uncommitted files ·
    /// 1 unpushed commit"; `None` when there is none.
    pub fn unsaved_work_summary(&self) -> Option<String> {
        let git = self.git.as_ref()?;
        let mut parts = Vec::new();
        if git.uncommitted > 0 {
            parts.push(plural(git.uncommitted as u64, "uncommitted file"));
        }
        if let Some(n) = git.unpushed.filter(|n| *n > 0) {
            parts.push(plural(n as u64, "unpushed commit"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// Collect activity for the site directory at `path`. Blocking: walks the
/// tree and runs git, so call it from `spawn_blocking`.
pub fn site_activity(path: &Path) -> SiteActivity {
    SiteActivity {
        last_modified: latest_mtime(path),
        git: git_activity(path),
    }
}

/// Newest mtime of `root` and anything under it (symlinks are not followed;
/// [`SKIP_CONTENTS`] directories contribute only their own mtime, [`IGNORE`]
/// entries nothing).
fn latest_mtime(root: &Path) -> Option<SystemTime> {
    let mut latest = fs::metadata(root).and_then(|m| m.modified()).ok();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if IGNORE.iter().any(|s| name == *s) {
                continue;
            }
            // `DirEntry::metadata` does not traverse symlinks.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if let Ok(modified) = meta.modified() {
                latest = latest.max(Some(modified));
            }
            if meta.is_dir() && !SKIP_CONTENTS.iter().any(|s| name == *s) {
                stack.push(entry.path());
            }
        }
    }
    latest
}

fn git_activity(path: &Path) -> Option<GitActivity> {
    // Only the site's own repository: without this check git would walk up
    // and report on any repository enclosing the webroot.
    if !path.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            // A background status must never block a concurrent git command
            // in the developer's terminal on the index lock.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };

    let uncommitted = git(&["status", "--porcelain"])?.lines().count();
    let last_commit = git(&["log", "-1", "--format=%ct"])
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
    let unpushed = git(&["rev-list", "--count", "@{upstream}..HEAD"])
        .and_then(|s| s.trim().parse::<usize>().ok());

    Some(GitActivity {
        last_commit,
        uncommitted,
        unpushed,
    })
}

fn age(t: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(t).unwrap_or_default()
}

fn plural(n: u64, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

/// Human-readable age of `t`, e.g. "today", "5 days ago", "3 months ago",
/// "1.5 years ago".
pub fn format_age(t: SystemTime, now: SystemTime) -> String {
    let short = format_age_short(t, now);
    match short.as_str() {
        "today" | "yesterday" => short,
        _ => format!("{short} ago"),
    }
}

/// [`format_age`] without the trailing "ago", for compact labels: "today",
/// "5 days", "3 months", "1.5 years".
pub fn format_age_short(t: SystemTime, now: SystemTime) -> String {
    let days = age(t, now).as_secs() / DAY.as_secs();
    match days {
        0 => "today".to_string(),
        1 => "yesterday".to_string(),
        2..=13 => format!("{days} days"),
        14..=59 => plural(days / 7, "week"),
        60..=364 => plural(days / 30, "month"),
        _ => {
            let tenths = days * 10 / 365;
            if tenths % 10 == 0 {
                plural(tenths / 10, "year")
            } else {
                format!("{}.{} years", tenths / 10, tenths % 10)
            }
        }
    }
}

/// `YYYY-MM-DD` (UTC) for `t`.
pub fn format_date(t: SystemTime) -> String {
    let days = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / DAY.as_secs();
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day)
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn days(n: u64) -> Duration {
        DAY * n as u32
    }

    fn activity(age_days: u64, git: Option<GitActivity>, now: SystemTime) -> SiteActivity {
        SiteActivity {
            last_modified: Some(now - days(age_days)),
            git,
        }
    }

    fn clean_git() -> GitActivity {
        GitActivity {
            last_commit: None,
            uncommitted: 0,
            unpushed: Some(0),
        }
    }

    #[test]
    fn formats_dates_in_utc() {
        assert_eq!(format_date(UNIX_EPOCH), "1970-01-01");
        assert_eq!(format_date(UNIX_EPOCH + days(19_722)), "2023-12-31");
        assert_eq!(format_date(UNIX_EPOCH + days(19_788)), "2024-03-06");
        assert_eq!(format_date(UNIX_EPOCH + days(11_016)), "2000-02-29");
    }

    #[test]
    fn formats_ages() {
        let now = UNIX_EPOCH + days(30_000);
        let ago = |d| format_age(now - days(d), now);
        assert_eq!(ago(0), "today");
        assert_eq!(ago(1), "yesterday");
        assert_eq!(ago(5), "5 days ago");
        assert_eq!(ago(14), "2 weeks ago");
        assert_eq!(ago(95), "3 months ago");
        assert_eq!(ago(365), "1 year ago");
        assert_eq!(ago(548), "1.5 years ago");
        assert_eq!(ago(730), "2 years ago");
        // Clock skew (mtime in the future) reads as today, not a panic.
        assert_eq!(format_age(now + days(3), now), "today");
        assert_eq!(format_age_short(now - days(1), now), "yesterday");
        assert_eq!(format_age_short(now - days(5), now), "5 days");
        assert_eq!(format_age_short(now - days(548), now), "1.5 years");
    }

    #[test]
    fn staleness_uses_newest_of_files_and_commits() {
        let now = UNIX_EPOCH + days(30_000);
        assert_eq!(activity(10, None, now).staleness(now), Staleness::Fresh);
        assert_eq!(activity(100, None, now).staleness(now), Staleness::Aging);
        assert_eq!(activity(200, None, now).staleness(now), Staleness::Stale);

        let recent_commit = GitActivity {
            last_commit: Some(now - days(3)),
            ..clean_git()
        };
        assert_eq!(
            activity(200, Some(recent_commit), now).staleness(now),
            Staleness::Fresh
        );
    }

    #[test]
    fn removable_requires_stale_and_verified_clean_git() {
        let now = UNIX_EPOCH + days(30_000);
        assert!(activity(200, Some(clean_git()), now).is_removable(now));
        assert!(!activity(100, Some(clean_git()), now).is_removable(now));
        // No git: cannot be verified.
        assert!(!activity(200, None, now).is_removable(now));

        let dirty = GitActivity {
            uncommitted: 2,
            ..clean_git()
        };
        let a = activity(200, Some(dirty), now);
        assert!(!a.is_removable(now));
        assert!(a.has_unsaved_work());
        assert_eq!(
            a.unsaved_work_summary().as_deref(),
            Some("2 uncommitted files")
        );

        let unpushed = GitActivity {
            unpushed: Some(1),
            ..clean_git()
        };
        let a = activity(200, Some(unpushed), now);
        assert!(!a.is_removable(now));
        assert_eq!(
            a.unsaved_work_summary().as_deref(),
            Some("1 unpushed commit")
        );

        let no_upstream = GitActivity {
            unpushed: None,
            ..clean_git()
        };
        let a = activity(200, Some(no_upstream), now);
        assert!(!a.is_removable(now));
        assert!(!a.has_unsaved_work());
    }

    #[test]
    fn latest_mtime_skips_dependencies_and_git() {
        let base = std::env::temp_dir().join("devwp-activity-mtime");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("wp-content/themes/t")).expect("create dirs");
        fs::create_dir_all(base.join("vendor/pkg")).expect("create vendor");
        let own = base.join("wp-content/themes/t/style.css");
        fs::write(&own, "a").expect("write own file");
        let dep = base.join("vendor/pkg/lib.php");
        fs::write(&dep, "b").expect("write dependency file");
        // Git internals stay fresh: a `git status` must not read as work.
        fs::create_dir_all(base.join(".git")).expect("create .git");
        fs::write(base.join(".git/index"), "c").expect("write git index");

        let old = SystemTime::now() - days(400);
        for p in [
            &own,
            &base.join("wp-content/themes/t"),
            &base.join("wp-content/themes"),
            &base.join("wp-content"),
            &base.join("vendor/pkg"),
            &base.join("vendor"),
            &base,
        ] {
            fs::File::options()
                .read(true)
                .open(p)
                .and_then(|f| f.set_modified(old))
                .expect("backdate");
        }
        // A fresh file inside vendor/pkg must not count as activity.
        let fresh = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(&dep)
            .and_then(|f| f.set_modified(fresh))
            .expect("touch dependency");

        let latest = latest_mtime(&base).expect("has mtime");
        assert!(age(latest, SystemTime::now()) >= days(399));

        let _ = fs::remove_dir_all(&base);
    }
}
