//! Applying tar layers to a directory (with OCI whiteouts) and packing a
//! directory (or an overlay upper dir) back into a tar.

use crate::sys::{self, ctx, os};
use crate::tar::{Header, Kind, Reader, Writer};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const WH: &[u8] = b".wh.";
const OPAQUE: &[u8] = b".wh..wh..opq";

/// `./a//b/` → `a/b`; None if it tries to leave the root.
pub fn clean(path: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<&[u8]> = Vec::new();
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return None,
            p => out.push(p),
        }
    }
    Some(out.join(&b'/'))
}

fn join(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(os(rel))
    }
}

fn split_parent(rel: &[u8]) -> (&[u8], &[u8]) {
    match rel.iter().rposition(|&b| b == b'/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => (b"", rel),
    }
}

fn remove_any(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Errors that only mean "not root" (unit tests) or "fs can't store it".
fn tolerable(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EPERM) | Some(libc::ENOTSUP)) && !sys::is_root()
}

#[derive(Default)]
pub struct ApplyStats {
    pub entries: u64,
    pub whiteouts: u64,
    pub warnings: u64,
    pub clean_end: bool,
}

/// Apply one tar stream to `root`. With `whiteouts`, OCI whiteout entries
/// delete what lower layers put there (never what this layer added).
pub fn apply(root: &Path, input: impl Read, whiteouts: bool) -> io::Result<ApplyStats> {
    let mut r = Reader::new(input);
    let mut st = ApplyStats::default();
    // Paths this layer created (whiteouts and opaque dirs never remove them).
    let mut mine: HashSet<Vec<u8>> = HashSet::new();
    let mut dir_times: Vec<(PathBuf, i64)> = Vec::new();
    while let Some(h) = r.next_header()? {
        let rel = clean(&h.path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "tar entry {} leaves the root",
                    String::from_utf8_lossy(&h.path)
                ),
            )
        })?;
        let (parent, name) = split_parent(&rel);
        if whiteouts && name.starts_with(WH) {
            st.whiteouts += 1;
            if name == OPAQUE {
                let dir = join(root, parent);
                if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                    prune(root, parent, &mine)?;
                }
            } else {
                let mut victim = parent.to_vec();
                if !victim.is_empty() {
                    victim.push(b'/');
                }
                victim.extend_from_slice(&name[WH.len()..]);
                if !mine.contains(&victim) {
                    let p = join(root, &victim);
                    ctx(remove_any(&p), "remove", &p)?;
                }
            }
            continue;
        }
        st.entries += 1;
        let path = join(root, &rel);
        if !parent.is_empty() {
            let pp = join(root, parent);
            if !pp.is_dir() {
                ctx(fs::create_dir_all(&pp), "mkdir", &pp)?;
            }
        }
        // Replace whatever is there, except dir over dir (merge).
        let existing = fs::symlink_metadata(&path).ok();
        if let Some(m) = &existing {
            if !(m.is_dir() && h.kind == Kind::Dir) && !rel.is_empty() {
                ctx(remove_any(&path), "remove", &path)?;
            }
        }
        match h.kind {
            Kind::Dir => {
                if existing.as_ref().is_none_or(|m| !m.is_dir()) || rel.is_empty() {
                    match fs::create_dir(&path) {
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        r => ctx(r, "mkdir", &path)?,
                    }
                }
            }
            Kind::File => {
                let mut f = ctx(
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path),
                    "create",
                    &path,
                )?;
                r.copy_data(&mut f)?;
            }
            Kind::HardLink => {
                let target = clean(&h.link).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "hard link leaves the root")
                })?;
                let t = join(root, &target);
                ctx(fs::hard_link(&t, &path), "hard link to", &path)?;
                mine.insert(rel);
                continue; // shares the target's metadata
            }
            Kind::Symlink => {
                ctx(
                    std::os::unix::fs::symlink(os(&h.link), &path),
                    "symlink",
                    &path,
                )?;
            }
            Kind::Char | Kind::Block | Kind::Fifo => {
                let t = match h.kind {
                    Kind::Char => libc::S_IFCHR,
                    Kind::Block => libc::S_IFBLK,
                    _ => libc::S_IFIFO,
                };
                if let Err(e) = sys::mknod(&path, t | (h.mode & 0o777), h.major, h.minor) {
                    if tolerable(&e) {
                        st.warnings += 1;
                        continue;
                    }
                    return Err(io::Error::new(
                        e.kind(),
                        format!("mknod {}: {}", path.display(), e),
                    ));
                }
            }
        }
        set_meta(&path, &h, &mut st)?;
        if h.kind == Kind::Dir {
            dir_times.push((path, h.mtime));
        } else {
            let _ = sys::set_mtime(&path, h.mtime);
        }
        mine.insert(rel);
    }
    // Children change their parent's mtime: set dirs last, deepest first.
    for (p, t) in dir_times.iter().rev() {
        let _ = sys::set_mtime(p, *t);
    }
    st.clean_end = r.clean_end;
    Ok(st)
}

fn set_meta(path: &Path, h: &Header, st: &mut ApplyStats) -> io::Result<()> {
    if let Err(e) = sys::lchown(path, h.uid as u32, h.gid as u32) {
        if !tolerable(&e) {
            return Err(io::Error::new(
                e.kind(),
                format!("chown {}: {}", path.display(), e),
            ));
        }
        st.warnings += 1;
    }
    if h.kind != Kind::Symlink {
        ctx(sys::chmod(path, h.mode & 0o7777), "chmod", path)?;
    }
    for (k, v) in &h.xattrs {
        if let Err(e) = sys::lsetxattr(path, k, v) {
            // Not fatal: e.g. a filesystem without user xattrs.
            st.warnings += 1;
            eprintln!(
                "kire-init: xattr {} on {}: {}",
                String::from_utf8_lossy(k),
                path.display(),
                e
            );
        }
    }
    Ok(())
}

/// Opaque dir: remove everything under `dir` that this layer did not add.
fn prune(root: &Path, dir: &[u8], mine: &HashSet<Vec<u8>>) -> io::Result<()> {
    let p = join(root, dir);
    for e in ctx(fs::read_dir(&p), "read dir", &p)? {
        let e = e?;
        let mut rel = dir.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(
            e.file_name().as_os_str(),
        ));
        if !mine.contains(&rel) {
            ctx(remove_any(&e.path()), "remove", &e.path())?;
        } else if e.file_type()?.is_dir() {
            prune(root, &rel, mine)?;
        }
    }
    Ok(())
}

pub struct PackOptions {
    /// Source is an overlayfs upper dir: char 0/0 → `.wh.<name>`, opaque
    /// dirs → `<dir>/.wh..wh..opq`, `trusted.overlay.*` xattrs dropped.
    pub overlay: bool,
    /// Relative paths to leave out if they are still an empty file or an
    /// empty dir (mount points and stub files init itself created).
    pub skip_if_empty: HashSet<Vec<u8>>,
    /// Overlay lower dir: an upper dir that only exists because something
    /// under it was copied up and is left out (same mode and owner as in
    /// lower, not opaque, nothing to pack below it) is left out too, so a
    /// `RUN true` gives an empty layer.
    pub lower: Option<PathBuf>,
}

/// A stub init made that is still an empty file, or a dir holding only
/// such stubs (the parents init made for a mount point).
fn is_stub(opt: &PackOptions, rel: &[u8], path: &Path, m: &fs::Metadata) -> io::Result<bool> {
    let ft = m.file_type();
    if !opt.skip_if_empty.contains(rel) {
        return Ok(false);
    }
    if ft.is_file() {
        return Ok(m.len() == 0);
    }
    if !ft.is_dir() {
        return Ok(false);
    }
    for e in fs::read_dir(path)? {
        let e = e?;
        let mut crel = rel.to_vec();
        crel.push(b'/');
        crel.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(
            e.file_name().as_os_str(),
        ));
        if !is_stub(opt, &crel, &e.path(), &fs::symlink_metadata(e.path())?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// See `PackOptions::lower`.
fn unchanged_dir(root: &Path, rel: &[u8], m: &fs::Metadata, opt: &PackOptions) -> io::Result<bool> {
    let Some(lower) = &opt.lower else {
        return Ok(false);
    };
    let Ok(lm) = fs::symlink_metadata(join(lower, rel)) else {
        return Ok(false);
    };
    let path = join(root, rel);
    if !lm.is_dir()
        || (lm.mode(), lm.uid(), lm.gid()) != (m.mode(), m.uid(), m.gid())
        || sys::lgetxattr(&path, b"trusted.overlay.opaque")?.as_deref() == Some(b"y")
    {
        return Ok(false);
    }
    for e in fs::read_dir(&path)? {
        let e = e?;
        let mut crel = rel.to_vec();
        crel.push(b'/');
        crel.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(
            e.file_name().as_os_str(),
        ));
        let cm = fs::symlink_metadata(e.path())?;
        if is_stub(opt, &crel, &e.path(), &cm)? {
            continue;
        }
        if !(cm.is_dir() && unchanged_dir(root, &crel, &cm, opt)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Write the contents of `root` (not `root` itself) as tar entries.
pub fn pack<W: Write>(root: &Path, w: &mut Writer<W>, opt: &PackOptions) -> io::Result<()> {
    let mut links: HashMap<(u64, u64), Vec<u8>> = HashMap::new();
    pack_dir(root, b"", w, opt, &mut links)
}

fn pack_dir<W: Write>(
    root: &Path,
    rel_dir: &[u8],
    w: &mut Writer<W>,
    opt: &PackOptions,
    links: &mut HashMap<(u64, u64), Vec<u8>>,
) -> io::Result<()> {
    let dir = join(root, rel_dir);
    let mut names: Vec<Vec<u8>> = ctx(fs::read_dir(&dir), "read dir", &dir)?
        .map(|e| {
            e.map(|e| std::os::unix::ffi::OsStrExt::as_bytes(e.file_name().as_os_str()).to_vec())
        })
        .collect::<io::Result<_>>()?;
    names.sort();
    for name in names {
        let mut rel = rel_dir.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name);
        let path = join(root, &rel);
        let m = ctx(fs::symlink_metadata(&path), "stat", &path)?;
        let ft = m.file_type();
        if is_stub(opt, &rel, &path, &m)?
            || (opt.overlay && ft.is_dir() && unchanged_dir(root, &rel, &m, opt)?)
        {
            continue;
        }
        if opt.overlay && ft.is_char_device() && m.rdev() == 0 {
            let mut wh = rel_dir.to_vec();
            if !wh.is_empty() {
                wh.push(b'/');
            }
            wh.extend_from_slice(WH);
            wh.extend_from_slice(&name);
            let mut h = Header::new(&wh, Kind::File);
            h.mode = 0o644;
            h.mtime = m.mtime();
            w.append(&h, None)?;
            continue;
        }
        let kind = if ft.is_dir() {
            Kind::Dir
        } else if ft.is_file() {
            Kind::File
        } else if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_char_device() {
            Kind::Char
        } else if ft.is_block_device() {
            Kind::Block
        } else if ft.is_fifo() {
            Kind::Fifo
        } else {
            continue; // sockets don't go in tars
        };
        let mut tar_path = rel.clone();
        if kind == Kind::Dir {
            tar_path.push(b'/');
        }
        let mut h = Header::new(&tar_path, kind);
        h.mode = m.mode() & 0o7777;
        h.uid = m.uid() as u64;
        h.gid = m.gid() as u64;
        h.mtime = m.mtime();
        if matches!(kind, Kind::Char | Kind::Block) {
            h.major = libc::major(m.rdev());
            h.minor = libc::minor(m.rdev());
        }
        let mut opaque = false;
        for (k, v) in sys::lxattrs(&path)? {
            if opt.overlay && k.starts_with(b"trusted.overlay.") {
                if k == b"trusted.overlay.opaque" && v == b"y" {
                    opaque = true;
                }
                continue;
            }
            h.xattrs.push((k, v));
        }
        if kind == Kind::Symlink {
            h.link =
                std::os::unix::ffi::OsStrExt::as_bytes(fs::read_link(&path)?.as_os_str()).to_vec();
        }
        if kind != Kind::Dir && m.nlink() > 1 {
            let key = (m.dev(), m.ino());
            if let Some(first) = links.get(&key) {
                h.kind = Kind::HardLink;
                h.link = first.clone();
                h.xattrs.clear();
                w.append(&h, None)?;
                continue;
            }
            links.insert(key, rel.clone());
        }
        if kind == Kind::File {
            h.size = m.len();
            let mut f = ctx(
                fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path),
                "open",
                &path,
            )?;
            w.append(&h, Some(&mut f))?;
        } else {
            w.append(&h, None)?;
        }
        if kind == Kind::Dir {
            if opaque {
                let mut o = rel.clone();
                o.push(b'/');
                o.extend_from_slice(OPAQUE);
                let mut oh = Header::new(&o, Kind::File);
                oh.mtime = m.mtime();
                w.append(&oh, None)?;
            }
            pack_dir(root, &rel, w, opt, links)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmpdir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("kire-init-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    struct T(Writer<Vec<u8>>);
    impl T {
        fn new() -> T {
            T(Writer::new(Vec::new()))
        }
        fn dir(mut self, p: &str) -> T {
            self.0
                .append(&Header::new(p.as_bytes(), Kind::Dir), None)
                .unwrap();
            self
        }
        fn file(mut self, p: &str, data: &str) -> T {
            let mut h = Header::new(p.as_bytes(), Kind::File);
            h.size = data.len() as u64;
            h.mode = 0o640;
            h.mtime = 1234567890;
            self.0.append(&h, Some(&mut data.as_bytes())).unwrap();
            self
        }
        fn link(mut self, kind: Kind, p: &str, to: &str) -> T {
            let mut h = Header::new(p.as_bytes(), kind);
            h.link = to.as_bytes().to_vec();
            self.0.append(&h, None).unwrap();
            self
        }
        fn done(self) -> Vec<u8> {
            self.0.finish().unwrap()
        }
    }

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }

    #[test]
    fn clean_paths() {
        assert_eq!(clean(b"./a//b/").unwrap(), b"a/b");
        assert_eq!(clean(b"/").unwrap(), b"");
        assert!(clean(b"a/../../x").is_none());
    }

    #[test]
    fn layers_whiteouts_and_opaque_dirs() {
        let root = tmpdir("layers");
        let l1 = T::new()
            .dir("./")
            .dir("etc/")
            .file("etc/motd", "welcome")
            .file("etc/keep", "k")
            .dir("opt/")
            .dir("opt/app/")
            .file("opt/app/old", "old")
            .dir("opt/app/sub/")
            .file("opt/app/sub/deep", "deep")
            .link(Kind::Symlink, "bin", "usr/bin")
            .file("data", "x")
            .link(Kind::HardLink, "data2", "data")
            .done();
        apply(&root, &l1[..], true).unwrap();
        assert_eq!(read(&root.join("etc/motd")), "welcome");
        assert_eq!(
            fs::read_link(root.join("bin")).unwrap(),
            Path::new("usr/bin")
        );
        assert_eq!(
            fs::metadata(root.join("data2")).unwrap().ino(),
            fs::metadata(root.join("data")).unwrap().ino()
        );
        let m = fs::metadata(root.join("etc/keep")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o640);
        assert_eq!(m.mtime(), 1234567890);

        // Layer 2: whiteout a file, opaque a dir (entries of the same layer
        // survive whether they come before or after the marker), replace a
        // symlink with a dir, whiteout of something absent is fine.
        let l2 = T::new()
            .file("etc/.wh.motd", "")
            .file("opt/app/new", "new")
            .dir("opt/app/sub/")
            .file("opt/app/.wh..wh..opq", "")
            .file("opt/app/after", "after")
            .file(".wh.nothing", "")
            .dir("bin/")
            .done();
        let st = apply(&root, &l2[..], true).unwrap();
        assert_eq!(st.whiteouts, 3);
        assert!(!root.join("etc/motd").exists());
        assert!(root.join("etc/keep").exists());
        assert!(!root.join("opt/app/old").exists());
        assert!(!root.join("opt/app/sub/deep").exists());
        assert!(root.join("opt/app/sub").is_dir());
        assert_eq!(read(&root.join("opt/app/new")), "new");
        assert_eq!(read(&root.join("opt/app/after")), "after");
        assert!(root.join("bin").symlink_metadata().unwrap().is_dir());

        // A whiteout in the same layer as the entry does not delete it.
        let l3 = T::new().file("etc/x", "1").file("etc/.wh.x", "").done();
        apply(&root, &l3[..], true).unwrap();
        assert!(root.join("etc/x").exists());

        // Without whiteout handling (volumes) .wh. files are plain files.
        let l4 = T::new().file(".wh.plain", "p").done();
        apply(&root, &l4[..], false).unwrap();
        assert!(root.join(".wh.plain").exists());

        // Escaping paths are refused.
        let bad = T::new().file("../evil", "e").done();
        assert!(apply(&root, &bad[..], true).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pack_round_trip() {
        let src = tmpdir("pack-src");
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("a/b/f"), "hello").unwrap();
        fs::hard_link(src.join("a/b/f"), src.join("a/h")).unwrap();
        std::os::unix::fs::symlink("b/f", src.join("a/s")).unwrap();
        fs::write(src.join("empty-stub"), "").unwrap();
        // Parents init made for a stub file (a resolv.conf symlink target).
        fs::create_dir_all(src.join("run/x")).unwrap();
        fs::write(src.join("run/x/stub.conf"), "").unwrap();
        fs::set_permissions(src.join("a/b/f"), fs::Permissions::from_mode(0o751)).unwrap();
        let mut w = Writer::new(Vec::new());
        let opt = PackOptions {
            overlay: false,
            skip_if_empty: [&b"empty-stub"[..], b"run", b"run/x", b"run/x/stub.conf"]
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect(),
            lower: None,
        };
        pack(&src, &mut w, &opt).unwrap();
        let tar = w.finish().unwrap();
        let mut names = Vec::new();
        let mut r = Reader::new(&tar[..]);
        while let Some(h) = r.next_header().unwrap() {
            names.push((String::from_utf8(h.path).unwrap(), h.kind));
        }
        assert_eq!(
            names,
            vec![
                ("a/".to_string(), Kind::Dir),
                ("a/b/".to_string(), Kind::Dir),
                ("a/b/f".to_string(), Kind::File),
                ("a/h".to_string(), Kind::HardLink),
                ("a/s".to_string(), Kind::Symlink),
            ]
        );
        let dst = tmpdir("pack-dst");
        apply(&dst, &tar[..], false).unwrap();
        assert_eq!(read(&dst.join("a/h")), "hello");
        assert_eq!(
            fs::metadata(dst.join("a/b/f"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o751
        );
        assert_eq!(fs::read_link(dst.join("a/s")).unwrap(), Path::new("b/f"));
        fs::remove_dir_all(&src).unwrap();
        fs::remove_dir_all(&dst).unwrap();
    }

    #[test]
    fn overlay_whiteouts_become_wh_files() {
        // Needs root for mknod 0/0 and trusted.* xattrs: run as root, or in
        // the VM test. As a user only the plain parts are checked.
        if !sys::is_root() {
            return;
        }
        let up = tmpdir("upper");
        fs::create_dir(up.join("etc")).unwrap();
        sys::mknod(&up.join("etc/motd"), libc::S_IFCHR, 0, 0).unwrap();
        fs::create_dir(up.join("opq")).unwrap();
        sys::lsetxattr(&up.join("opq"), b"trusted.overlay.opaque", b"y").unwrap();
        let mut w = Writer::new(Vec::new());
        let opt = PackOptions {
            overlay: true,
            skip_if_empty: HashSet::new(),
            lower: None,
        };
        pack(&up, &mut w, &opt).unwrap();
        let tar = w.finish().unwrap();
        let mut r = Reader::new(&tar[..]);
        let mut names = Vec::new();
        while let Some(h) = r.next_header().unwrap() {
            assert!(h.xattrs.is_empty());
            names.push(String::from_utf8(h.path).unwrap());
        }
        assert_eq!(
            names,
            vec!["etc/", "etc/.wh.motd", "opq/", "opq/.wh..wh..opq"]
        );
        fs::remove_dir_all(&up).unwrap();
    }
}
