use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};

use crate::util::{sha256_file, sha256_bytes};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntryMeta {
    pub kind: EntryKind,
    pub size: u64,
    pub mode: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub link: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub entries: BTreeMap<PathBuf, EntryMeta>,
}

/// Extract one OCI/Docker layer below `root`.
pub fn apply_layer(root: &Path, blob: &Path, media_type: &str) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let root_canon = fs::canonicalize(root)
        .with_context(|| format!("canonicalizing {}", root.display()))?;

    let mut file = File::open(blob).with_context(|| format!("opening {}", blob.display()))?;
    let mut magic = [0u8; 2];
    let read = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if media_type.contains("zstd") {
        bail!(
            "zstd-compressed layers are not supported yet ({}); use a gzip or plain tar layer",
            blob.display()
        );
    }

    let compressed = read == 2 && magic == [0x1f, 0x8b];
    if compressed {
        let decoder = GzDecoder::new(file);
        extract_tar(decoder, &root_canon)?;
    } else {
        extract_tar(file, &root_canon)?;
    }
    Ok(())
}

fn extract_tar<R: Read>(reader: R, root: &Path) -> Result<()> {
    let mut archive = Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_unpack_xattrs(false);
    let mut skipped_special = 0usize;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path
            .components()
            .all(|component| matches!(component, Component::CurDir | Component::RootDir))
        {
            continue;
        }
        let rel = match sanitize(&path) {
            Ok(rel) => rel,
            Err(err) => {
                eprintln!("kire: skipping unsafe layer path {}: {err}", path.display());
                continue;
            }
        };

        let file_name = match rel.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };

        if file_name.starts_with(".wh.") {
            apply_whiteout(root, &rel, &file_name)?;
            continue;
        }

        let parent = resolve_parent(root, &rel)?;
        let dest = parent.join(rel.file_name().unwrap());
        let kind = entry.header().entry_type();
        if let Ok(existing) = fs::symlink_metadata(&dest) {
            let existing_is_dir = existing.is_dir() && !existing.file_type().is_symlink();
            let incoming_is_dir = kind == EntryType::Directory;
            if !(existing_is_dir && incoming_is_dir) {
                remove_any(&dest)?;
            }
        }

        match kind {
            EntryType::Directory => {
                fs::create_dir_all(&dest)
                    .with_context(|| format!("creating directory {}", dest.display()))?;
                set_mode(&dest, entry.header().mode().unwrap_or(0o755))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                let mode = entry.header().mode().unwrap_or(0o644);
                let mut out = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&dest)
                    .with_context(|| format!("creating {}", dest.display()))?;
                io::copy(&mut entry, &mut out)
                    .with_context(|| format!("writing {}", dest.display()))?;
                out.flush()?;
                set_mode(&dest, mode)?;
            }
            EntryType::Symlink => {
                let target = entry
                    .link_name()?
                    .with_context(|| format!("symlink {} has no target", rel.display()))?
                    .into_owned();
                std::os::unix::fs::symlink(&target, &dest)
                    .with_context(|| format!("creating symlink {}", dest.display()))?;
            }
            EntryType::Link => {
                let target = entry
                    .link_name()?
                    .with_context(|| format!("hardlink {} has no target", rel.display()))?
                    .into_owned();
                let target_rel = sanitize(&target)?;
                let target_parent = resolve_parent(root, &target_rel)?;
                let source = target_parent.join(target_rel.file_name().unwrap());
                if source.is_dir() {
                    bail!("hardlink {} points to a directory", rel.display());
                }
                fs::copy(&source, &dest).with_context(|| {
                    format!(
                        "copying hardlink {} -> {} (BFS has no hard links)",
                        source.display(),
                        dest.display()
                    )
                })?;
            }
            EntryType::Char | EntryType::Block | EntryType::Fifo => {
                // BFS cannot store device nodes. /dev is bind-mounted at run
                // time instead, which is the Haiku-native answer.
                skipped_special += 1;
            }
            _ => {}
        }
    }

    if skipped_special > 0 {
        eprintln!(
            "kire: skipped {skipped_special} special file(s); /dev is provided by bindfs at runtime"
        );
    }
    Ok(())
}

fn apply_whiteout(root: &Path, rel: &Path, file_name: &str) -> Result<()> {
    let parent = resolve_parent(root, rel)?;
    if file_name == ".wh..wh..opq" {
        remove_dir_contents(&parent)?;
        return Ok(());
    }
    let target_name = file_name.strip_prefix(".wh.").unwrap_or(file_name);
    let target = parent.join(target_name);
    if fs::symlink_metadata(&target).is_ok() {
        remove_any(&target)?;
    }
    Ok(())
}

fn sanitize(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                bail!("path contains an absolute or parent component");
            }
        }
    }
    if out.as_os_str().is_empty() {
        bail!("empty path");
    }
    Ok(out)
}

/// Resolve the parent directory of `rel` below `root`, making sure symlinks
/// cannot escape the rootfs. Absolute symlink targets are interpreted relative
/// to the rootfs, never the host root. Missing directories are created.
pub fn resolve_parent(root: &Path, rel: &Path) -> Result<PathBuf> {
    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for component in parent.components() {
        match component {
            Component::Normal(part) => queue.push_back(part.to_os_string()),
            Component::CurDir | Component::RootDir => {}
            Component::Prefix(_) | Component::ParentDir => {
                bail!("unsafe parent path {}", parent.display());
            }
        }
    }

    let mut links = 0usize;
    while let Some(component) = queue.pop_front() {
        if component == "." {
            continue;
        }
        if component == ".." {
            resolved.pop();
            continue;
        }
        let candidate_rel = resolved.join(&component);
        let candidate = root.join(&candidate_rel);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    bail!("too many symlinks resolving {}", parent.display());
                }
                let target = fs::read_link(&candidate)?;
                // A relative target is relative to the directory containing
                // the symlink; an absolute target is relative to the rootfs.
                let base = if target.is_absolute() {
                    PathBuf::new()
                } else {
                    resolved.clone()
                };
                let combined = base.join(target);
                let mut new_queue: VecDeque<OsString> = VecDeque::new();
                for part in combined.components() {
                    match part {
                        Component::Normal(part) => new_queue.push_back(part.to_os_string()),
                        Component::CurDir | Component::RootDir => {}
                        Component::ParentDir => new_queue.push_back(OsString::from("..")),
                        Component::Prefix(_) => bail!("unsupported symlink target"),
                    }
                }
                while let Some(item) = queue.pop_front() {
                    new_queue.push_back(item);
                }
                queue = new_queue;
                resolved = PathBuf::new();
            }
            Ok(meta) if meta.is_dir() => {
                resolved = candidate_rel;
            }
            Ok(_) => bail!("{} is not a directory", candidate.display()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&candidate)
                    .with_context(|| format!("creating {}", candidate.display()))?;
                resolved = candidate_rel;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("stat {}", candidate.display()));
            }
        }
    }
    Ok(root.join(resolved))
}

/// Create (if needed) and resolve a directory inside a rootfs, following
/// symlinks safely within the rootfs. Returns the host path.
pub fn ensure_dir(root: &Path, rel: &Path) -> Result<PathBuf> {
    if rel.as_os_str().is_empty() {
        fs::create_dir_all(root)?;
        return Ok(root.to_path_buf());
    }
    let marker = rel.join(".kire-dir");
    resolve_parent(root, &marker)
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
        .with_context(|| format!("setting mode on {}", path.display()))
}

fn remove_any(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }
}

fn remove_dir_contents(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry?;
        remove_any(&entry.path())?;
    }
    Ok(())
}

/// Snapshot a directory tree without following symlinks.
pub fn snapshot(root: &Path) -> Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    walk_snapshot(root, Path::new(""), &mut snapshot.entries)?;
    Ok(snapshot)
}

fn walk_snapshot(
    root: &Path,
    rel: &Path,
    out: &mut BTreeMap<PathBuf, EntryMeta>,
) -> Result<()> {
    let dir = root.join(rel);
    let mut items: Vec<_> = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    items.sort_by_key(|e| e.file_name());
    for item in items {
        let name = item.file_name();
        let child_rel = rel.join(&name);
        let child = root.join(&child_rel);
        let meta = fs::symlink_metadata(&child)
            .with_context(|| format!("stat {}", child.display()))?;
        let kind = if meta.file_type().is_symlink() {
            EntryKind::Symlink
        } else if meta.is_dir() {
            EntryKind::Directory
        } else if meta.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        let (mtime, mtime_nsec) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
            .unwrap_or((0, 0));
        out.insert(
            child_rel.clone(),
            EntryMeta {
                kind,
                size: meta.len(),
                mode: meta.permissions().mode(),
                mtime,
                mtime_nsec,
                link: if kind == EntryKind::Symlink {
                    fs::read_link(&child).ok()
                } else {
                    None
                },
            },
        );
        if kind == EntryKind::Directory {
            walk_snapshot(root, &child_rel, out)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct Diff {
    pub added_or_changed: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

pub fn diff(before: &Snapshot, after: &Snapshot) -> Diff {
    let mut added = Vec::new();
    for (path, meta) in &after.entries {
        match before.entries.get(path) {
            Some(old) if old == meta => {}
            _ => added.push(path.clone()),
        }
    }
    let mut deleted_set = BTreeSet::new();
    for path in before.entries.keys() {
        if !after.entries.contains_key(path) {
            deleted_set.insert(path.clone());
        }
    }
    // Only emit the top-most deleted path; deleting a directory implies its
    // children are gone too.
    let deleted = deleted_set
        .iter()
        .filter(|path| {
            let mut parent = path.parent();
            while let Some(p) = parent {
                if p.as_os_str().is_empty() {
                    break;
                }
                if deleted_set.contains(p) {
                    return false;
                }
                parent = p.parent();
            }
            true
        })
        .cloned()
        .collect();
    added.sort();
    Diff {
        added_or_changed: added,
        deleted,
    }
}

/// Write a layer containing the full contents of `root`.
pub fn create_full_layer(root: &Path, out: &Path) -> Result<()> {
    let snapshot = snapshot(root)?;
    let paths: Vec<PathBuf> = snapshot.entries.keys().cloned().collect();
    write_layer_tar(root, out, &paths, &[])
}

/// Write a layer representing the difference between two snapshots.
pub fn create_diff_layer(
    root: &Path,
    before: &Snapshot,
    after: &Snapshot,
    out: &Path,
) -> Result<()> {
    let changes = diff(before, after);
    write_layer_tar(root, out, &changes.added_or_changed, &changes.deleted)
}

fn write_layer_tar(
    root: &Path,
    out: &Path,
    paths: &[PathBuf],
    deleted: &[PathBuf],
) -> Result<()> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let mut builder = Builder::new(file);
    builder.mode(tar::HeaderMode::Complete);

    for path in deleted {
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        let name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new(""));
        let mut whiteout_name = OsString::from(".wh.");
        whiteout_name.push(name);
        let whiteout_rel = parent.join(whiteout_name);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_data(&mut header, &whiteout_rel, io::empty())
            .with_context(|| format!("adding whiteout {}", whiteout_rel.display()))?;
    }

    for path in paths {
        add_path(&mut builder, root, path)?;
    }
    builder.finish()?;
    Ok(())
}

fn add_path(builder: &mut Builder<File>, root: &Path, rel: &Path) -> Result<()> {
    let full = root.join(rel);
    let meta = fs::symlink_metadata(&full)
        .with_context(|| format!("stat {}", full.display()))?;
    let mode = meta.permissions().mode() & 0o7777;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut header = Header::new_gnu();
    header.set_uid(0);
    header.set_gid(0);
    header.set_mode(mode);
    header.set_mtime(mtime);

    if meta.file_type().is_symlink() {
        let target = fs::read_link(&full)?;
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        header.set_link_name(&target)?;
        header.set_path(rel)?;
        header.set_cksum();
        builder
            .append_data(&mut header, rel, io::empty())
            .with_context(|| format!("adding symlink {}", rel.display()))?;
    } else if meta.is_dir() {
        header.set_entry_type(EntryType::Directory);
        header.set_size(0);
        header.set_path(rel)?;
        header.set_cksum();
        builder
            .append_data(&mut header, rel, io::empty())
            .with_context(|| format!("adding directory {}", rel.display()))?;
    } else if meta.is_file() {
        header.set_entry_type(EntryType::Regular);
        header.set_size(meta.len());
        header.set_path(rel)?;
        header.set_cksum();
        let mut file = File::open(&full)
            .with_context(|| format!("opening {}", full.display()))?;
        builder
            .append_data(&mut header, rel, &mut file)
            .with_context(|| format!("adding file {}", rel.display()))?;
    } else {
        // Special files are intentionally omitted.
    }
    Ok(())
}

pub fn gzip_file(source: &Path, dest: &Path) -> Result<()> {
    let mut input = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let output = File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut encoder = GzEncoder::new(output, Compression::default());
    io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    Ok(())
}

/// Build a compressed OCI layer blob from a tar file. Returns
/// `(blob_digest, diff_id, compressed_size)`.
pub fn finalize_layer_blob(tar_path: &Path, gz_path: &Path) -> Result<(String, String, u64)> {
    let diff_id = sha256_file(tar_path)?;
    gzip_file(tar_path, gz_path)?;
    let digest = sha256_file(gz_path)?;
    let size = fs::metadata(gz_path)?.len();
    Ok((digest, diff_id, size))
}

pub fn verify_blob(path: &Path, expected_digest: &str) -> Result<()> {
    let actual = sha256_file(path)?;
    if actual != expected_digest {
        bail!(
            "digest mismatch for {}: expected {}, got {}",
            path.display(),
            expected_digest,
            actual
        );
    }
    Ok(())
}

pub fn write_bytes_layer_entry(builder: &mut Builder<File>, path: &Path, data: &[u8]) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(data.len() as u64);
    header.set_path(path)?;
    header.set_cksum();
    builder.append_data(&mut header, path, data)?;
    Ok(())
}

/// Append a host file to a tar stream without buffering the whole file.
pub fn write_file_layer_entry(
    builder: &mut Builder<File>,
    path: &Path,
    source: &Path,
) -> Result<()> {
    let meta = fs::metadata(source)
        .with_context(|| format!("stat {}", source.display()))?;
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(meta.len());
    header.set_path(path)?;
    header.set_cksum();
    let mut file = File::open(source)
        .with_context(|| format!("opening {}", source.display()))?;
    builder.append_data(&mut header, path, &mut file)?;
    Ok(())
}

/// Ensure a path is a normalized, relative path without escaping components.
pub fn normalize_relative(path: &Path) -> Result<PathBuf> {
    sanitize(path)
}

pub fn digest_of_reader<R: Read>(reader: &mut R) -> Result<String> {
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    Ok(sha256_bytes(&buf))
}

pub fn copy_file_atomic(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!("tmp.{}", crate::util::random_hex(4)));
    fs::copy(source, &tmp)
        .with_context(|| format!("copying {} to {}", source.display(), tmp.display()))?;
    fs::rename(&tmp, dest)?;
    Ok(())
}

/// Utility used by tests and diff layer generation.
pub fn queue_components(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn make_tar(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let file = File::create(path).unwrap();
        let mut builder = Builder::new(file);
        for (name, data) in entries {
            let mut header = Header::new_gnu();
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_path(name).unwrap();
            match data {
                Some(data) => {
                    header.set_entry_type(EntryType::Regular);
                    header.set_mode(0o644);
                    header.set_size(data.len() as u64);
                    header.set_cksum();
                    builder.append(&header, &mut data.as_ref()).unwrap();
                }
                None => {
                    header.set_entry_type(EntryType::Directory);
                    header.set_mode(0o755);
                    header.set_size(0);
                    header.set_cksum();
                    builder.append(&header, io::empty()).unwrap();
                }
            }
        }
        builder.finish().unwrap();
    }

    fn make_symlink_tar(path: &Path, name: &str, target: &str) {
        let file = File::create(path).unwrap();
        let mut builder = Builder::new(file);
        let mut header = Header::new_gnu();
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_entry_type(EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        header.set_link_name(target).unwrap();
        header.set_path(name).unwrap();
        header.set_cksum();
        builder.append(&header, io::empty()).unwrap();
        builder.finish().unwrap();
    }

    #[test]
    fn absolute_symlink_parents_stay_inside_the_rootfs() {
        let base = std::env::temp_dir().join(format!(
            "kire-layer-abs-{}",
            crate::util::random_hex(6)
        ));
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let real = base.join("real.tar");
        let link = base.join("link.tar");
        let through = base.join("through.tar");
        make_tar(&real, &[("real", None), ("real/x", Some(b"x"))]);
        make_symlink_tar(&link, "lnk", "/real");
        make_tar(&through, &[("lnk/y", Some(b"y"))]);
        apply_layer(&root, &real, "application/x-tar").unwrap();
        apply_layer(&root, &link, "application/x-tar").unwrap();
        apply_layer(&root, &through, "application/x-tar").unwrap();
        assert!(root.join("real/x").is_file());
        assert!(root.join("real/y").is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn applying_a_layer_merges_existing_directories() {
        let base = std::env::temp_dir().join(format!("kire-layer-{}", crate::util::random_hex(6)));
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        let layer1 = base.join("one.tar");
        let layer2 = base.join("two.tar");
        make_tar(&layer1, &[("dir", None), ("dir/a", Some(b"a"))]);
        make_tar(&layer2, &[("dir", None), ("dir/b", Some(b"b"))]);
        apply_layer(&root, &layer1, "application/x-tar").unwrap();
        apply_layer(&root, &layer2, "application/x-tar").unwrap();
        assert!(root.join("dir/a").is_file());
        assert!(root.join("dir/b").is_file());

        let whiteout = base.join("three.tar");
        make_tar(&whiteout, &[("dir/.wh.a", Some(b""))]);
        apply_layer(&root, &whiteout, "application/x-tar").unwrap();
        assert!(!root.join("dir/a").exists());
        assert!(root.join("dir/b").is_file());
        fs::remove_dir_all(base).unwrap();
    }
}

