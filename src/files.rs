use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A single safe filename/directory component with no separators, traversal, or control characters
pub fn is_safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains(['/', '\\', '\0'])
        && !s.chars().any(|c| c.is_control())
}

/// Join a relative path made solely of normal components onto `root`
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    let mut has_any = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return Err(format!("non-utf8 path segment in {rel:?}"));
                };
                if !is_safe_segment(s) {
                    return Err(format!("unsafe path segment {s:?} in {rel:?}"));
                }
                has_any = true;
            }
            _ => return Err(format!("unsafe relative path {rel:?}")),
        }
    }
    if !has_any {
        return Err("empty relative path".into());
    }
    Ok(root.join(p))
}

fn create_sibling_tmp(parent: &Path, name: &str, tag: &str) -> Result<(PathBuf, fs::File), String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{name}.{pid}.{seq}.{tag}"));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("{}: {err}", tmp.display())),
        }
    }
    Err(format!("could not create temporary file in {}", parent.display()))
}

/// Write `bytes` atomically via a sibling temporary file + rename so readers and hard-linked
/// destinations never observe half-written or mutated-in-place contents
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{}: no file name", path.display()))?;
    let (tmp, mut file) = create_sibling_tmp(parent, name, "tmp")?;
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(())
}

/// Write `bytes` unless the file already holds exactly them. Unchanged outputs keep their mtime, so the
/// rsync mirror skips them. Returns whether the file was written
pub fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<bool, String> {
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_file()
            && meta.len() == bytes.len() as u64
            && fs::read(path).is_ok_and(|old| old == bytes)
        {
            return Ok(false);
        }
    }
    write_atomic(path, bytes)?;
    Ok(true)
}

pub fn write_and_keep(
    path: PathBuf,
    bytes: &[u8],
    keep: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    write_if_changed(&path, bytes)?;
    keep.insert(path);
    Ok(())
}

/// Make `dest` hold the same bytes as `src`: a hard link where the filesystem allows, else a copy
/// A `dest` that is a separate copy (written by older builds) is replaced by a link, so its disk space
/// is reclaimed and later runs need only compare inodes. Without hard links, an identical copy is left
/// alone so its mtime survives
pub fn link_or_copy(src: &Path, dest: &Path) -> Result<(), String> {
    if same_file(src, dest) {
        return Ok(());
    }
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{}: no file name", dest.display()))?;
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    // Link under a temporary name and rename it over `dest`, so `dest` never goes missing
    let tmp = parent.join(format!(".{name}.{}.link", std::process::id()));
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(src, &tmp).is_ok() {
        if let Err(err) = fs::rename(&tmp, dest) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("{}: {err}", dest.display()));
        }
        return Ok(());
    }
    let same_len = match (fs::metadata(src), fs::metadata(dest)) {
        (Ok(a), Ok(b)) => a.len() == b.len(),
        _ => false,
    };
    if same_len
        && fs::read(src)
            .ok()
            .is_some_and(|a| fs::read(dest).is_ok_and(|b| a == b))
    {
        return Ok(());
    }
    let (copy_tmp, mut out) = create_sibling_tmp(parent, name, "copy")?;
    let mut input = fs::File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if let Err(err) = std::io::copy(&mut input, &mut out) {
        drop(out);
        let _ = fs::remove_file(&copy_tmp);
        return Err(format!("{}: {err}", dest.display()));
    }
    drop(out);
    if let Err(err) = fs::rename(&copy_tmp, dest) {
        let _ = fs::remove_file(&copy_tmp);
        return Err(format!("{}: {err}", dest.display()));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn same_file(_: &Path, _: &Path) -> bool {
    false
}

/// Delete every file under `dir` that is not in `keep`, then any directories left empty
pub fn prune(dir: &Path, keep: &HashSet<PathBuf>) -> Result<usize, String> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0;
    let mut dirs = vec![dir.to_path_buf()];
    let mut i = 0;
    while i < dirs.len() {
        for ent in fs::read_dir(&dirs[i]).map_err(|e| e.to_string())? {
            let ent = ent.map_err(|e| e.to_string())?;
            let path = ent.path();
            let ft = ent.file_type().map_err(|e| e.to_string())?;
            if ft.is_dir() {
                dirs.push(path);
            } else if !keep.contains(&path) {
                fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                removed += 1;
            }
        }
        i += 1;
    }
    // Children were pushed after their parents, so walking backwards empties leaves first
    for d in dirs.iter().skip(1).rev() {
        let _ = fs::remove_dir(d);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_mtime_of_unchanged_files_and_prunes_the_rest() {
        let dir = std::env::temp_dir().join(format!("phi-files-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = dir.join("x/a.bin");
        assert!(write_if_changed(&a, b"one").unwrap());
        let before = fs::metadata(&a).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!write_if_changed(&a, b"one").unwrap());
        assert_eq!(fs::metadata(&a).unwrap().modified().unwrap(), before);
        let b = dir.join("y/b.bin");
        // A separate copy with the same bytes (as older builds wrote) becomes a link
        write_if_changed(&b, b"one").unwrap();
        assert!(!same_file(&a, &b));
        link_or_copy(&a, &b).unwrap();
        assert!(same_file(&a, &b));
        assert!(!dir.join("y/.b.bin.link").exists());
        assert!(write_if_changed(&a, b"two!").unwrap());
        link_or_copy(&a, &b).unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"two!");
        write_if_changed(&dir.join("x/stale/c.bin"), b"old").unwrap();
        let keep: HashSet<PathBuf> = [a.clone(), b.clone()].into_iter().collect();
        assert_eq!(prune(&dir, &keep).unwrap(), 1);
        assert!(!dir.join("x/stale").exists());
        assert!(a.is_file() && b.is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
