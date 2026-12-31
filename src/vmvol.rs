//! Volumes (`-v HOST:CONTAINER[:ro]`) for Linux containers.
//!
//! A Linux container runs in its own VM, so a host folder can't be bind
//! mounted. Two ways in, chosen per start:
//!
//! - **Live** (QEMU has 9p, the kit can mount it): QEMU exports each host
//!   folder over virtio-9p (`vm::Share`), read-only for `:ro`, and the
//!   guest mounts it at the target. Writes go straight to the host folder.
//! - **Copy** (no 9p): read-only volumes only. Each host folder is packed
//!   into a plain tar on a raw disk file (no padding: BFS has no sparse
//!   files) that the launcher attaches read-only as `/dev/vdc`, `/dev/vdd`,
//!   ... in order; the guest unpacks it into a tmpfs and mounts that
//!   read-only. Nothing is copied back. Read-write volumes are refused.
//!
//! kire's store is never shared: a volume inside it is refused; a volume
//! containing it is refused read-write and, read-only, always copied
//! (packed without the store), even when the others are live.
//! A source that no longer resolves to itself (a path component was
//! replaced by a symlink since create) is refused.
//!
//! API used by the launcher (src/vmrun.rs):
//!
//! ```ignore
//! pub enum Sharing { Live, Copy(String) }
//! pub struct VmVolume { pub host, pub target, pub readonly, pub kind }
//! impl VmVolume { pub fn config_entry(&self) -> serde_json::Value }
//! pub fn require_shareable(mounts: &[MountSpec], sharing: &Sharing) -> Result<()>
//! pub fn prepare_volumes(work_dir: &Path, mounts: &[MountSpec], first_dev: usize,
//!                        store_root: &Path, sharing: &Sharing) -> Result<Vec<VmVolume>>
//! pub fn dev_name(index: usize) -> String   // 0 -> "vda", 2 -> "vdc"
//! ```

use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tar::{Builder, EntryType, Header};

use crate::container::MountSpec;

/// How volumes reach the VM this time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sharing {
    /// Shared live over 9p.
    Live,
    /// Copied in read-only; the string says why live sharing isn't available.
    Copy(String),
}

#[derive(Clone, Debug)]
pub enum VolumeKind {
    /// Raw disk file holding the tar (attached read-only) and its guest
    /// device name, e.g. "vdc".
    Tar { disk: PathBuf, dev: String },
    /// Shared over 9p with this mount tag.
    NineP { tag: String },
}

#[derive(Clone, Debug)]
pub struct VmVolume {
    /// The host folder (canonical).
    pub host: PathBuf,
    /// Absolute path in the container.
    pub target: String,
    pub readonly: bool,
    pub kind: VolumeKind,
}

/// What a kit too old for 9p entries opens as the volume's device, so it
/// fails with a message that says why instead of mounting something else.
const NINEP_OLD_KIT_DEV: &str = "9p-volume-needs-vm-kit-3";

impl VmVolume {
    pub fn config_entry(&self) -> serde_json::Value {
        match &self.kind {
            VolumeKind::Tar { dev, .. } => serde_json::json!({
                "dev": dev,
                "target": self.target,
                "readonly": true,
            }),
            VolumeKind::NineP { tag } => serde_json::json!({
                "kind": "9p",
                "tag": tag,
                "dev": NINEP_OLD_KIT_DEV,
                "target": self.target,
                "readonly": self.readonly,
            }),
        }
    }

    /// The QEMU export of a live volume.
    pub fn share(&self) -> Option<crate::vm::Share> {
        match &self.kind {
            VolumeKind::NineP { tag } => Some(crate::vm::Share {
                tag: tag.clone(),
                path: self.host.clone(),
                readonly: self.readonly,
            }),
            VolumeKind::Tar { .. } => None,
        }
    }
}

/// Guest device name of the disk at `index` (0 = vda).
pub fn dev_name(index: usize) -> String {
    let letters = b"abcdefghijklmnopqrstuvwxyz";
    if index < 26 {
        format!("vd{}", letters[index] as char)
    } else {
        format!(
            "vd{}{}",
            letters[index / 26 - 1] as char,
            letters[index % 26] as char
        )
    }
}

/// Without live sharing, Linux containers only get read-only volumes.
pub fn require_shareable(mounts: &[MountSpec], sharing: &Sharing) -> Result<()> {
    let Sharing::Copy(why) = sharing else {
        return Ok(());
    };
    if let Some(mount) = mounts.iter().find(|mount| !mount.readonly) {
        bail!(
            "read-write volume -v {src}:{dst} needs a QEMU with 9p (virtfs) support \
             and VM kit 3 or later: {why}; -v {src}:{dst}:ro gives the container a \
             read-only copy",
            src = mount.source,
            dst = mount.target
        );
    }
    Ok(())
}

/// Get each volume ready: a 9p share (live), or its host folder packed into
/// a disk file below `work_dir` (copy). `first_dev` is the index of the
/// first free virtio disk (2 = vdc). `store_root` (kire's store) is never
/// shared or packed (see the module doc).
pub fn prepare_volumes(
    work_dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
    store_root: &Path,
    sharing: &Sharing,
) -> Result<Vec<VmVolume>> {
    require_shareable(mounts, sharing)?;
    if mounts.is_empty() {
        return Ok(Vec::new());
    }
    let store = fs::canonicalize(store_root).unwrap_or_else(|_| store_root.to_path_buf());
    let mut volumes = Vec::new();
    for (i, mount) in mounts.iter().enumerate() {
        let host = fs::canonicalize(&mount.source)
            .with_context(|| format!("volume source does not exist: {}", mount.source))?;
        // Sources are stored canonical at create. A path that now resolves
        // elsewhere had a component replaced by a symlink, possibly by a
        // container through another (live, read-write) volume: following
        // it could export any folder of the user.
        if host != Path::new(&mount.source) {
            bail!(
                "volume source {} now resolves to {} (a part of the path was \
                 replaced by a symlink); refusing to share it. Recreate the \
                 container if that is intended",
                mount.source,
                host.display()
            );
        }
        if !host.is_dir() {
            bail!(
                "volumes of Linux containers must be directories: {}",
                mount.source
            );
        }
        if host.starts_with(&store) {
            bail!(
                "volume {} is inside kire's store ({})",
                mount.source,
                store.display()
            );
        }
        if store.starts_with(&host) && !mount.readonly {
            bail!(
                "volume {} contains kire's store ({}); the container could rewrite \
                 kire's images and containers. Share a folder that doesn't contain \
                 it, or add :ro",
                mount.source,
                store.display()
            );
        }
        volumes.push(VmVolume {
            host,
            target: mount.target.clone(),
            readonly: mount.readonly,
            kind: VolumeKind::NineP {
                tag: format!("kirevol{i}"),
            },
        });
    }
    // Copied: everything without 9p, and with 9p a (read-only) volume that
    // contains the store, which is packed without it: shared live, the
    // container could read other containers' disks and settings.
    let live = *sharing == Sharing::Live;
    let mut next_dev = first_dev;
    for (i, volume) in volumes.iter_mut().enumerate() {
        if live && !store.starts_with(&volume.host) {
            continue;
        }
        fs::create_dir_all(work_dir).with_context(|| format!("creating {}", work_dir.display()))?;
        let disk = work_dir.join(format!("vol{i}.raw"));
        write_volume_disk(&volume.host, &disk, Some(&store))
            .with_context(|| format!("packing volume {}", volume.host.display()))?;
        volume.kind = VolumeKind::Tar {
            disk,
            dev: dev_name(next_dev),
        };
        next_dev += 1;
    }
    Ok(volumes)
}

/// Write `host` as a tar to `disk`, leaving out `skip`. No padding (BFS has
/// no sparse files: it would all be written); a tar is a whole number of
/// 512-byte blocks, as a disk must be.
fn write_volume_disk(host: &Path, disk: &Path, skip: Option<&Path>) -> Result<()> {
    let file = File::create(disk).with_context(|| format!("creating {}", disk.display()))?;
    let mut builder = Builder::new(BufWriter::new(file));
    builder.follow_symlinks(false);
    pack_dir(&mut builder, host, Path::new(""), skip)?;
    builder
        .into_inner()?
        .into_inner()
        .map_err(|err| err.into_error())?;
    Ok(())
}

fn pack_dir<W: Write>(
    builder: &mut Builder<W>,
    root: &Path,
    rel: &Path,
    skip: Option<&Path>,
) -> Result<()> {
    let dir = root.join(rel);
    let mut entries = fs::read_dir(&dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        let full = root.join(&rel);
        if skip == Some(full.as_path()) {
            eprintln!(
                "kire: note: leaving kire's store ({}) out of the volume",
                full.display()
            );
            continue;
        }
        let meta =
            fs::symlink_metadata(&full).with_context(|| format!("stat {}", full.display()))?;
        let mut header = Header::new_gnu();
        header.set_mode(meta.permissions().mode() & 0o7777);
        header.set_uid(meta.uid() as u64);
        header.set_gid(meta.gid() as u64);
        header.set_mtime(meta.mtime().max(0) as u64);
        let kind = meta.file_type();
        if kind.is_symlink() {
            header.set_entry_type(EntryType::Symlink);
            header.set_size(0);
            let target = fs::read_link(&full)?;
            builder.append_link(&mut header, &rel, &target)?;
        } else if kind.is_dir() {
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            builder.append_data(&mut header, &rel, io::empty())?;
            pack_dir(builder, root, &rel, skip)?;
        } else if kind.is_file() {
            header.set_entry_type(EntryType::Regular);
            header.set_size(meta.len());
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&full)
                .with_context(|| format!("opening {}", full.display()))?;
            // Exactly the size in the header, even if the file grows or
            // shrinks while it is read.
            let data = file.take(meta.len()).chain(io::repeat(0)).take(meta.len());
            builder.append_data(&mut header, &rel, data)?;
        } else {
            eprintln!(
                "kire: warning: skipping special file {} in volume",
                full.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tar::Archive;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kire-vmvol-{name}-{}", crate::util::random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn entry_names(disk: &Path) -> Vec<(String, EntryType, u32)> {
        let mut archive = Archive::new(File::open(disk).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    String::from_utf8_lossy(&entry.path_bytes()).to_string(),
                    entry.header().entry_type(),
                    entry.header().mode().unwrap(),
                )
            })
            .collect()
    }

    fn copy() -> Sharing {
        Sharing::Copy("no 9p here".into())
    }

    fn mount(source: &Path, target: &str, readonly: bool) -> MountSpec {
        MountSpec {
            source: source.to_string_lossy().to_string(),
            target: target.into(),
            readonly,
        }
    }

    #[test]
    fn dev_names() {
        assert_eq!(dev_name(0), "vda");
        assert_eq!(dev_name(2), "vdc");
        assert_eq!(dev_name(25), "vdz");
        assert_eq!(dev_name(26), "vdaa");
    }

    #[test]
    fn packs_files_dirs_symlinks_and_modes() {
        let src = temp_dir("pack");
        fs::create_dir(src.join("sub")).unwrap();
        fs::write(src.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        let work = temp_dir("packwork");
        let mounts = vec![mount(&src, "/work", true)];
        let vols = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent"), &copy()).unwrap();
        let VolumeKind::Tar { disk, dev } = &vols[0].kind else {
            panic!("{:?}", vols[0].kind)
        };
        assert_eq!(dev, "vdc");
        assert!(vols[0].share().is_none());
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"dev":"vdc","target":"/work","readonly":true})
        );
        let names = entry_names(disk);
        assert!(names.contains(&("a.txt".into(), EntryType::Regular, 0o644)));
        assert!(names.contains(&("sub/run.sh".into(), EntryType::Regular, 0o755)));
        assert!(names
            .iter()
            .any(|(n, k, _)| n == "link" && *k == EntryType::Symlink));
        // No padding (BFS would write it all).
        let len = fs::metadata(disk).unwrap().len();
        assert!(len % 512 == 0 && len < 16 * 1024, "{len}");
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
    }

    #[test]
    fn read_write_volumes_are_refused() {
        let src = temp_dir("rw");
        let work = temp_dir("rwwork");
        let mounts = vec![mount(&src, "/a", true), mount(&src, "/data", false)];
        let why = copy();
        let err = prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent"), &why).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("needs a QEMU with 9p (virtfs) support and VM kit 3 or later: no 9p here"),
            "{msg}"
        );
        assert!(msg.contains(":/data:ro"), "{msg}");
        assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&work).ok();
    }

    #[test]
    fn store_inside_a_volume_is_left_out() {
        let home = temp_dir("home");
        fs::write(home.join("notes.txt"), b"x").unwrap();
        let store = home.join("store");
        let work = store.join("containers/c1/vol");
        fs::create_dir_all(&work).unwrap();
        let vols =
            prepare_volumes(&work, &[mount(&home, "/root", true)], 2, &store, &copy()).unwrap();
        let VolumeKind::Tar { disk, .. } = &vols[0].kind else {
            panic!()
        };
        let names: Vec<String> = entry_names(disk).into_iter().map(|e| e.0).collect();
        assert_eq!(names, vec!["notes.txt"]);
        // A volume inside the store is refused.
        let inside = [mount(&store.join("containers"), "/x", true)];
        for sharing in [copy(), Sharing::Live] {
            let err = prepare_volumes(&work, &inside, 2, &store, &sharing).unwrap_err();
            assert!(
                format!("{err:#}").contains("inside kire's store"),
                "{err:#}"
            );
        }
        fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn live_volumes_are_9p_shares() {
        let src = temp_dir("live");
        let work = temp_dir("livework").join("vol");
        let mounts = vec![mount(&src, "/data", false), mount(&src, "/ro", true)];
        let vols =
            prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent"), &Sharing::Live).unwrap();
        // Nothing is packed.
        assert!(!work.exists());
        assert_eq!(
            vols[0].config_entry(),
            serde_json::json!({"kind":"9p","tag":"kirevol0","dev":"9p-volume-needs-vm-kit-3",
                "target":"/data","readonly":false})
        );
        assert_eq!(vols[1].config_entry()["tag"], "kirevol1");
        assert_eq!(vols[1].config_entry()["readonly"], true);
        let share = vols[1].share().unwrap();
        assert_eq!(
            (share.tag.as_str(), share.path.as_path(), share.readonly),
            ("kirevol1", src.as_path(), true)
        );
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(work.parent().unwrap()).ok();
    }

    #[test]
    fn live_volume_containing_the_store_is_copied_without_it() {
        let home = temp_dir("livehome");
        fs::write(home.join("notes.txt"), b"x").unwrap();
        let store = home.join("store");
        let work = store.join("containers/c1/vol");
        fs::create_dir_all(&work).unwrap();
        let other = temp_dir("liveother");
        let err = prepare_volumes(
            &work,
            &[mount(&home, "/h", false)],
            2,
            &store,
            &Sharing::Live,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("contains kire's store"),
            "{err:#}"
        );
        // Read-only it is a copy without the store; the others stay live.
        let mounts = [mount(&other, "/o", false), mount(&home, "/h", true)];
        let vols = prepare_volumes(&work, &mounts, 2, &store, &Sharing::Live).unwrap();
        assert!(vols[0].share().is_some());
        let VolumeKind::Tar { disk, dev } = &vols[1].kind else {
            panic!("{:?}", vols[1].kind)
        };
        assert_eq!(dev, "vdc");
        let names: Vec<String> = entry_names(disk).into_iter().map(|e| e.0).collect();
        assert_eq!(names, vec!["notes.txt"]);
        fs::remove_dir_all(&home).ok();
        fs::remove_dir_all(&other).ok();
    }

    #[test]
    fn source_replaced_by_a_symlink_is_refused() {
        // -v proj:/src -v proj/out:/out; the container swaps /src/out for a
        // symlink to another host folder.
        let proj = temp_dir("swap");
        let elsewhere = temp_dir("swapelse");
        fs::create_dir(proj.join("out")).unwrap();
        let mounts = [
            mount(&proj, "/src", false),
            mount(&proj.join("out"), "/out", false),
        ];
        let work = temp_dir("swapwork");
        prepare_volumes(&work, &mounts, 2, Path::new("/nonexistent"), &Sharing::Live).unwrap();
        fs::remove_dir(proj.join("out")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, proj.join("out")).unwrap();
        for sharing in [Sharing::Live, copy()] {
            let ro = [mount(&proj.join("out"), "/out", true)];
            let err =
                prepare_volumes(&work, &ro, 2, Path::new("/nonexistent"), &sharing).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("now resolves to") && msg.contains("swapelse"),
                "{msg}"
            );
        }
        fs::remove_dir_all(&proj).ok();
        fs::remove_dir_all(&elsewhere).ok();
        fs::remove_dir_all(&work).ok();
    }
}
