//! Review old, rebuildable files inside known per-user locations.
use crate::units::Bytes;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub size: Bytes,
    pub category: &'static str,
    root: PathBuf,
    modified: SystemTime,
    age: Duration,
    tool: &'static str,
}

struct Location {
    root: PathBuf,
    category: &'static str,
    days: u64,
    tool: &'static str,
}

fn locations() -> Vec<Location> {
    let Some(home) = std::env::home_dir() else {
        return vec![];
    };
    let mut places = vec![];
    let mut add = |root, category, days, tool| {
        places.push(Location {
            root,
            category,
            days,
            tool,
        })
    };
    add(
        home.join(".cargo/registry/cache"),
        "Cargo downloads",
        7,
        "cargo",
    );
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            add(local.join("npm-cache/_cacache"), "npm cache", 7, "node");
            add(local.join("pip/Cache"), "pip cache", 7, "python");
            add(local.join("CrashDumps"), "Crash reports", 7, "");
            add(local.join("Temp"), "Temporary files", 3, "");
        }
    } else {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"));
        add(cache.join("pip"), "pip cache", 7, "python");
        add(cache.join("thumbnails"), "Thumbnail cache", 7, "");
        add(home.join(".npm/_cacache"), "npm cache", 7, "node");
        add(home.join(".local/state"), "Old logs", 7, "");
        add(std::env::temp_dir(), "Temporary files", 3, "");
    }
    places
}

fn plain(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        } // Includes junctions.
    }
    !meta.is_symlink()
}

fn owned(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(windows)]
    {
        let _ = meta;
        true
    }
}

fn tool_names() -> Vec<String> {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing().without_tasks(),
    );
    system
        .processes()
        .values()
        .map(|p| p.name().to_string_lossy().to_ascii_lowercase())
        .collect()
}

fn busy(tool: &str, names: &[String]) -> bool {
    !tool.is_empty()
        && names.iter().any(|name| {
            name.trim_end_matches(".exe") == tool
                || (tool == "python" && name.starts_with("python"))
        })
}

fn eligible(
    path: &Path,
    meta: &fs::Metadata,
    location: &Location,
    now: SystemTime,
) -> Option<SystemTime> {
    if !plain(meta) || !meta.is_file() || !owned(meta) || meta.len() == 0 {
        return None;
    }
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if location.category == "Old logs" && ext != "log" {
        return None;
    }
    if location.category == "Temporary files" && !ext.eq_ignore_ascii_case("tmp") {
        return None;
    }
    let modified = meta.modified().ok()?;
    (now.duration_since(modified).ok()? >= Duration::from_secs(location.days * 86400))
        .then_some(modified)
}

pub fn scan() -> Vec<Candidate> {
    let names = tool_names();
    let now = SystemTime::now();
    let mut files = vec![];
    for location in locations() {
        if busy(location.tool, &names) || !location.root.is_absolute() {
            continue;
        }
        let Ok(root_meta) = fs::symlink_metadata(&location.root) else {
            continue;
        };
        if !plain(&root_meta) || !root_meta.is_dir() {
            continue;
        }
        let Ok(root) = location.root.canonicalize() else {
            continue;
        };
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !plain(&meta) || !owned(&meta) {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.dev() != root_meta.dev() {
                        continue;
                    }
                }
                if meta.is_dir() {
                    if location.category != "Temporary files" {
                        dirs.push(path);
                    }
                } else if let Some(modified) = eligible(&path, &meta, &location, now) {
                    files.push(Candidate {
                        path,
                        size: Bytes(meta.len()),
                        category: location.category,
                        root: root.clone(),
                        modified,
                        age: Duration::from_secs(location.days * 86400),
                        tool: location.tool,
                    });
                }
            }
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.size));
    files
}

impl Candidate {
    pub fn trash(&self) -> Result<(), String> {
        let meta = fs::symlink_metadata(&self.path).map_err(|e| e.to_string())?;
        if !plain(&meta)
            || !meta.is_file()
            || !owned(&meta)
            || meta.len() != self.size.0
            || meta.modified().ok() != Some(self.modified)
            || self.modified.elapsed().unwrap_or_default() < self.age
            || self.path.canonicalize().ok().as_ref() != Some(&self.path)
            || !self.path.starts_with(&self.root)
            || busy(self.tool, &tool_names())
        {
            return Err("The file changed or its tool started. Scan again.".into());
        }
        super::move_to_trash(&self.path)
    }
}
