//! Host side of `kire build` for Linux base images.
//!
//! Linux layers are never unpacked on the host. COPY/ADD layers are made
//! straight from the build context; to get destinations right (existing
//! directories, symlinked parents like `/bin -> usr/bin`, the modes and
//! owners of existing parent directories, `--chown` names) we keep a
//! [`PathIndex`] of the image built from the layer tars' headers only.
//! RUN steps run in a VM in build mode (see docs/linux-vm-design.md); the
//! guest writes the step's layer, length-prefixed, to a raw disk that
//! [`read_layer_output`] reads back.

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header};

use crate::oci::{Descriptor, ImageConfig, MEDIA_TYPE_OCI_LAYER_GZIP};
use crate::store::{ImageRecord, Store};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink(PathBuf),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub kind: Kind,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub mtime: u64,
}

/// Paths of an image (relative, no leading `/`) and their metadata, from
/// the layers' tar headers.
#[derive(Clone, Debug, Default)]
pub struct PathIndex {
    entries: BTreeMap<PathBuf, IndexEntry>,
}

/// Normalized relative path of a layer entry; None for the root or for
/// unsafe names (skipped, as the guest's unpacker does).
fn layer_rel(raw: &[u8]) -> Option<PathBuf> {
    let path = Path::new(std::ffi::OsStr::from_bytes(raw));
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir | Component::RootDir => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// Open a layer blob, gunzipping if it starts with the gzip magic.
pub fn open_layer(path: &Path) -> Result<Box<dyn Read>> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let reader = BufReader::new(file);
    if n == 2 && magic == [0x1f, 0x8b] {
        Ok(Box::new(GzDecoder::new(reader)))
    } else {
        Ok(Box::new(reader))
    }
}

impl PathIndex {
    pub fn get(&self, rel: &Path) -> Option<&IndexEntry> {
        self.entries.get(rel)
    }

    pub fn apply_blob(&mut self, path: &Path) -> Result<()> {
        self.apply_layer(open_layer(path)?)
            .with_context(|| format!("reading layer {}", path.display()))
    }

    /// Apply one layer: whiteouts first (they only hide lower layers), then
    /// the layer's own entries.
    pub fn apply_layer<R: Read>(&mut self, reader: R) -> Result<()> {
        let mut archive = Archive::new(reader);
        let mut adds = Vec::new();
        let mut hardlinks = Vec::new();
        for entry in archive.entries()? {
            let entry = entry?;
            let Some(rel) = layer_rel(&entry.path_bytes()) else {
                continue;
            };
            let name = rel.file_name().unwrap().to_string_lossy().to_string();
            let parent = rel.parent().unwrap_or(Path::new("")).to_path_buf();
            if name == ".wh..wh..opq" {
                self.remove_children(&parent);
                continue;
            }
            if let Some(hidden) = name.strip_prefix(".wh.") {
                self.remove_tree(&parent.join(hidden));
                continue;
            }
            let header = entry.header();
            let kind = match header.entry_type() {
                EntryType::Directory => Kind::Dir,
                EntryType::Symlink => Kind::Symlink(
                    entry
                        .link_name()?
                        .map(|link| link.into_owned())
                        .unwrap_or_default(),
                ),
                EntryType::Link => {
                    if let Some(target) = entry.link_name_bytes().and_then(|l| layer_rel(&l)) {
                        hardlinks.push((rel, target));
                    }
                    continue;
                }
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => Kind::File,
                _ => Kind::Other,
            };
            adds.push((
                rel,
                IndexEntry {
                    kind,
                    mode: header.mode().unwrap_or(0o755) & 0o7777,
                    uid: header.uid().unwrap_or(0),
                    gid: header.gid().unwrap_or(0),
                    mtime: header.mtime().unwrap_or(0),
                },
            ));
        }
        for (rel, entry) in adds {
            self.insert(rel, entry);
        }
        for (rel, target) in hardlinks {
            let entry = self.entries.get(&target).cloned().unwrap_or(IndexEntry {
                kind: Kind::File,
                mode: 0o644,
                uid: 0,
                gid: 0,
                mtime: 0,
            });
            self.insert(rel, entry);
        }
        Ok(())
    }

    fn insert(&mut self, rel: PathBuf, entry: IndexEntry) {
        let replacing_dir = matches!(self.entries.get(&rel), Some(old) if old.kind == Kind::Dir);
        if entry.kind != Kind::Dir && replacing_dir {
            self.remove_children(&rel);
        }
        self.entries.insert(rel, entry);
    }

    fn remove_children(&mut self, dir: &Path) {
        let doomed: Vec<PathBuf> = self
            .entries
            .range(dir.to_path_buf()..)
            .skip_while(|(path, _)| path.as_path() == dir)
            .take_while(|(path, _)| path.starts_with(dir))
            .map(|(path, _)| path.clone())
            .collect();
        for path in doomed {
            self.entries.remove(&path);
        }
    }

    fn remove_tree(&mut self, path: &Path) {
        self.remove_children(path);
        self.entries.remove(path);
    }

    /// Resolve symlinks in `rel` the way the kernel would inside the
    /// container's root (absolute targets are relative to the image root,
    /// `..` never leaves it). The last component is followed only when
    /// `follow_last`.
    pub fn resolve(&self, rel: &Path, follow_last: bool) -> PathBuf {
        let mut queue: VecDeque<OsString> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(part) => Some(part.to_os_string()),
                Component::ParentDir => Some(OsString::from("..")),
                _ => None,
            })
            .collect();
        let mut out = PathBuf::new();
        let mut hops = 0;
        while let Some(part) = queue.pop_front() {
            if part == ".." {
                out.pop();
                continue;
            }
            let candidate = out.join(&part);
            let last = queue.is_empty();
            match self.entries.get(&candidate) {
                Some(IndexEntry {
                    kind: Kind::Symlink(target),
                    ..
                }) if (follow_last || !last) && hops < 40 => {
                    hops += 1;
                    if target.is_absolute() {
                        out = PathBuf::new();
                    }
                    for component in target.components().rev() {
                        match component {
                            Component::Normal(p) => queue.push_front(p.to_os_string()),
                            Component::ParentDir => queue.push_front(OsString::from("..")),
                            _ => {}
                        }
                    }
                }
                _ => out = candidate,
            }
        }
        out
    }

    pub fn is_dir(&self, rel: &Path) -> bool {
        let resolved = self.resolve(rel, true);
        resolved.as_os_str().is_empty()
            || matches!(self.entries.get(&resolved), Some(e) if e.kind == Kind::Dir)
    }
}

/// Largest file `read_file_from_layers` reads (an /etc/passwd or group).
const MAX_READ_FILE: u64 = 16 << 20;

/// The latest contents of `rel` (e.g. etc/passwd) across `layers`, honouring
/// whiteouts. Reads only that one file's data.
pub fn read_file_from_layers(layers: &[PathBuf], rel: &Path) -> Result<Option<Vec<u8>>> {
    let mut found = None;
    for layer in layers {
        // A whiteout or opaque marker hides only lower layers, wherever it
        // comes in this layer's tar; this layer's own entry wins.
        let mut hidden = false;
        let mut own = None;
        let mut archive = Archive::new(open_layer(layer)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let Some(path) = layer_rel(&entry.path_bytes()) else {
                continue;
            };
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let parent = path.parent().unwrap_or(Path::new(""));
            if name == ".wh..wh..opq" && rel.starts_with(parent) {
                hidden = true;
            } else if let Some(whiteout) = name.strip_prefix(".wh.") {
                if rel.starts_with(parent.join(whiteout)) {
                    hidden = true;
                }
            } else if path == rel {
                if entry.header().entry_type().is_file() {
                    let size = entry.header().size()?;
                    if size > MAX_READ_FILE {
                        bail!(
                            "/{} in the image is too large ({size} bytes)",
                            rel.display()
                        );
                    }
                    let mut data = Vec::new();
                    entry.read_to_end(&mut data)?;
                    own = Some(Some(data));
                } else {
                    own = Some(None);
                }
            }
        }
        match own {
            Some(own) => found = own,
            None if hidden => found = None,
            None => {}
        }
    }
    Ok(found)
}

fn lookup_id(file: Option<&[u8]>, name: &str) -> Option<(u64, u64)> {
    let text = String::from_utf8_lossy(file?);
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 3 && fields[0] == name {
            let id = fields[2].parse().ok()?;
            let gid = fields.get(3).and_then(|g| g.parse().ok()).unwrap_or(id);
            Some((id, gid))
        } else {
            None
        }
    })
}

/// Resolve a `--chown` value ("user", "user:group", numeric ids) against the
/// image's /etc/passwd and /etc/group.
pub fn resolve_chown(value: &str, layers: &[PathBuf]) -> Result<(u64, u64)> {
    let (user, group) = match value.split_once(':') {
        Some((user, group)) => (user, Some(group)),
        None => (value, None),
    };
    let (uid, primary_gid) = match user.parse::<u64>() {
        Ok(uid) => (uid, uid),
        Err(_) => {
            let passwd = read_file_from_layers(layers, Path::new("etc/passwd"))?;
            lookup_id(passwd.as_deref(), user)
                .with_context(|| format!("--chown: no user {user} in the image's /etc/passwd"))?
        }
    };
    let gid = match group {
        None => primary_gid,
        Some(group) => match group.parse::<u64>() {
            Ok(gid) => gid,
            Err(_) => {
                let groups = read_file_from_layers(layers, Path::new("etc/group"))?;
                lookup_id(groups.as_deref(), group)
                    .with_context(|| {
                        format!("--chown: no group {group} in the image's /etc/group")
                    })?
                    .0
            }
        },
    };
    Ok((uid, gid))
}

/// COPY/ADD `--chown=`/`--chmod=` (already ARG/ENV-expanded). Any other
/// option (--from, --link, --parents...) is refused: copying from the
/// context instead would silently give a different image.
pub fn copy_options(flags: &[String], layers: &[PathBuf]) -> Result<CopyOptions> {
    let mut options = CopyOptions::default();
    for flag in flags {
        if let Some(value) = flag.strip_prefix("--chown=") {
            options.chown = Some(resolve_chown(value, layers)?);
        } else if let Some(value) = flag.strip_prefix("--chmod=") {
            options.chmod = Some(
                u32::from_str_radix(value, 8)
                    .ok()
                    .filter(|mode| *mode <= 0o7777)
                    .with_context(|| format!("--chmod must be octal: {value}"))?,
            );
        } else {
            bail!("COPY option {flag} is not supported for Linux images");
        }
    }
    Ok(options)
}

#[derive(Clone, Debug, Default)]
pub struct CopyOptions {
    pub chown: Option<(u64, u64)>,
    pub chmod: Option<u32>,
}

#[derive(Clone, Debug)]
enum Item {
    Dir {
        mode: u32,
        uid: u64,
        gid: u64,
        mtime: u64,
    },
    File {
        source: PathBuf,
        mode: u32,
        uid: u64,
        gid: u64,
        mtime: u64,
        size: u64,
    },
    Symlink {
        target: PathBuf,
        uid: u64,
        gid: u64,
        mtime: u64,
    },
}

struct CopyLayer<'a> {
    index: &'a PathIndex,
    options: &'a CopyOptions,
    items: BTreeMap<PathBuf, Item>,
}

impl CopyLayer<'_> {
    /// Where `rel` lands in the image: its parent's symlinks followed.
    fn place(&self, rel: &Path) -> PathBuf {
        let parent = self
            .index
            .resolve(rel.parent().unwrap_or(Path::new("")), true);
        parent.join(rel.file_name().unwrap())
    }

    fn add_dir(&mut self, rel: &Path, meta: Option<&fs::Metadata>) {
        let mut at = self.place(rel);
        if self.index.is_dir(&at) {
            // Existing directory (maybe behind a symlink): keep its metadata.
            at = self.index.resolve(&at, true);
            if let Some(existing) = self.index.get(&at) {
                let item = Item::Dir {
                    mode: existing.mode,
                    uid: existing.uid,
                    gid: existing.gid,
                    mtime: existing.mtime,
                };
                self.items.entry(at).or_insert(item);
            }
            return;
        }
        let (uid, gid) = self.options.chown.unwrap_or((0, 0));
        // --chmod applies to copied directories too, not to new parents.
        let mode = meta
            .map(|m| {
                self.options
                    .chmod
                    .unwrap_or(m.permissions().mode() & 0o7777)
            })
            .unwrap_or(0o755);
        let mtime = meta
            .map(|m| m.mtime().max(0) as u64)
            .unwrap_or_else(crate::util::now_unix);
        self.items.insert(
            at,
            Item::Dir {
                mode,
                uid,
                gid,
                mtime,
            },
        );
    }

    fn add_path(&mut self, source: &Path, rel: &Path) -> Result<()> {
        let meta =
            fs::symlink_metadata(source).with_context(|| format!("stat {}", source.display()))?;
        let (uid, gid) = self.options.chown.unwrap_or((0, 0));
        let mtime = meta.mtime().max(0) as u64;
        let kind = meta.file_type();
        if kind.is_dir() {
            self.add_dir(rel, Some(&meta));
            let mut children = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                self.add_path(&child.path(), &rel.join(child.file_name()))?;
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(source)?;
            let at = self.place(rel);
            self.items.insert(
                at,
                Item::Symlink {
                    target,
                    uid,
                    gid,
                    mtime,
                },
            );
        } else if kind.is_file() {
            let mode = self
                .options
                .chmod
                .unwrap_or(meta.permissions().mode() & 0o7777);
            let at = self.place(rel);
            self.items.insert(
                at,
                Item::File {
                    source: source.to_path_buf(),
                    mode,
                    uid,
                    gid,
                    mtime,
                    size: meta.len(),
                },
            );
        } else {
            eprintln!("kire: skipping special file {}", source.display());
        }
        Ok(())
    }

    /// Add entries for every parent directory not already in the layer:
    /// existing ones keep the image's metadata, missing ones are 0755.
    fn add_parents(&mut self) {
        let now = crate::util::now_unix();
        let paths: Vec<PathBuf> = self.items.keys().cloned().collect();
        for path in paths {
            let mut parent = path.parent();
            while let Some(dir) = parent {
                if dir.as_os_str().is_empty() || self.items.contains_key(dir) {
                    break;
                }
                let item = match self.index.get(dir) {
                    Some(existing) if existing.kind == Kind::Dir => Item::Dir {
                        mode: existing.mode,
                        uid: existing.uid,
                        gid: existing.gid,
                        mtime: existing.mtime,
                    },
                    _ => {
                        let (uid, gid) = self.options.chown.unwrap_or((0, 0));
                        Item::Dir {
                            mode: 0o755,
                            uid,
                            gid,
                            mtime: now,
                        }
                    }
                };
                self.items.insert(dir.to_path_buf(), item);
                parent = dir.parent();
            }
        }
    }

    fn write(self, out: &Path) -> Result<usize> {
        let file = File::create(out).with_context(|| format!("creating {}", out.display()))?;
        let mut builder = Builder::new(io::BufWriter::new(file));
        let count = self.items.len();
        for (path, item) in self.items {
            let mut header = Header::new_gnu();
            match item {
                Item::Dir {
                    mode,
                    uid,
                    gid,
                    mtime,
                } => {
                    header.set_entry_type(EntryType::Directory);
                    set_common(&mut header, mode, uid, gid, mtime, 0);
                    builder.append_data(&mut header, &path, io::empty())?;
                }
                Item::Symlink {
                    target,
                    uid,
                    gid,
                    mtime,
                } => {
                    header.set_entry_type(EntryType::Symlink);
                    set_common(&mut header, 0o777, uid, gid, mtime, 0);
                    builder.append_link(&mut header, &path, &target)?;
                }
                Item::File {
                    source,
                    mode,
                    uid,
                    gid,
                    mtime,
                    size,
                } => {
                    header.set_entry_type(EntryType::Regular);
                    set_common(&mut header, mode, uid, gid, mtime, size);
                    let file = File::open(&source)
                        .with_context(|| format!("opening {}", source.display()))?;
                    builder.append_data(&mut header, &path, file.take(size))?;
                }
            }
        }
        builder.into_inner()?.flush()?;
        Ok(count)
    }
}

fn set_common(header: &mut Header, mode: u32, uid: u64, gid: u64, mtime: u64, size: u64) {
    header.set_mode(mode);
    header.set_uid(uid);
    header.set_gid(gid);
    header.set_mtime(mtime);
    header.set_size(size);
}

/// Write the layer for `COPY sources... dest`. `sources` are host paths
/// already checked to be inside the build context; `dest` is the absolute
/// container path, with its trailing `/` kept. Returns the number of entries.
pub fn copy_layer(
    index: &PathIndex,
    sources: &[PathBuf],
    dest: &str,
    options: &CopyOptions,
    out: &Path,
) -> Result<usize> {
    let dest_rel = crate::build::container_rel(dest)?;
    let dest_is_dir = dest.ends_with('/')
        || dest.ends_with("/.")
        || sources.len() > 1
        || dest_rel.as_os_str().is_empty()
        || index.is_dir(&dest_rel);
    if sources.len() > 1 && !(dest.ends_with('/') || index.is_dir(&dest_rel)) {
        bail!("COPY with multiple sources requires a directory destination (ending in /)");
    }
    let mut layer = CopyLayer {
        index,
        options,
        items: BTreeMap::new(),
    };
    for source in sources {
        if source.is_dir() {
            // Docker semantics: a directory's contents go into dest.
            if !dest_rel.as_os_str().is_empty() {
                layer.add_dir(&dest_rel, None);
            }
            let base = if dest_rel.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                index.resolve(&dest_rel, true)
            };
            let mut children = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                layer.add_path(&child.path(), &base.join(child.file_name()))?;
            }
        } else {
            let rel = if dest_is_dir {
                index
                    .resolve(&dest_rel, true)
                    .join(source.file_name().context("COPY source has no file name")?)
            } else {
                dest_rel.clone()
            };
            // A top-level source symlink is followed (canonicalized by the caller).
            layer.add_path(source, &rel)?;
        }
    }
    layer.add_parents();
    layer.write(out)
}

/// The guest-visible bytes of a qcow2 disk that has no backing file and
/// no compressed or encrypted clusters (a build step's output disk, made
/// by `create_qcow2` and written by QEMU).
pub struct Qcow2Reader {
    file: File,
    cluster_bits: u32,
    l1: Vec<u64>,
    size: u64,
    pos: u64,
}

const QCOW2_OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;

impl Qcow2Reader {
    pub fn open(mut file: File) -> Result<Self> {
        let mut header = [0u8; 80];
        file.read_exact(&mut header).context("not a qcow2 disk")?;
        let be32 = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().unwrap());
        let be64 = |at: usize| u64::from_be_bytes(header[at..at + 8].try_into().unwrap());
        let version = be32(4);
        if &header[..4] != b"QFI\xfb" || !(2..=3).contains(&version) {
            bail!("not a qcow2 disk");
        }
        let (cluster_bits, size, l1_size, l1_offset) = (be32(20), be64(24), be32(36), be64(40));
        if be64(8) != 0 || be32(32) != 0 || !(9..=21).contains(&cluster_bits) {
            bail!("unsupported qcow2 disk (backing file, encryption or cluster size)");
        }
        // v3: corrupt, external data file, extended L2 entries.
        if version == 3 && be64(72) & 0b10110 != 0 {
            bail!(
                "unsupported qcow2 disk (incompatible features {:#x})",
                be64(72)
            );
        }
        if l1_size > 1 << 22 || u128::from(l1_size) << (2 * cluster_bits - 3) < size.into() {
            bail!("qcow2 L1 table does not fit the disk size");
        }
        let mut raw = vec![0u8; l1_size as usize * 8];
        file.seek(SeekFrom::Start(l1_offset))?;
        file.read_exact(&mut raw)
            .context("reading the qcow2 L1 table")?;
        let l1 = raw
            .chunks(8)
            .map(|c| u64::from_be_bytes(c.try_into().unwrap()))
            .collect();
        Ok(Self {
            file,
            cluster_bits,
            l1,
            size,
            pos: 0,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Host offset of the cluster holding `pos`; None reads as zeros.
    fn host_cluster(&mut self, pos: u64) -> io::Result<Option<u64>> {
        let bits = self.cluster_bits;
        let l2_bits = bits - 3;
        let l2_table = self.l1[(pos >> (bits + l2_bits)) as usize] & QCOW2_OFFSET_MASK;
        if l2_table == 0 {
            return Ok(None);
        }
        let index = (pos >> bits) & ((1 << l2_bits) - 1);
        let mut entry = [0u8; 8];
        self.file.seek(SeekFrom::Start(l2_table + index * 8))?;
        self.file.read_exact(&mut entry)?;
        let entry = u64::from_be_bytes(entry);
        if entry & (1 << 62) != 0 {
            return Err(io::Error::other("compressed qcow2 cluster"));
        }
        let host = entry & QCOW2_OFFSET_MASK;
        Ok((host != 0 && entry & 1 == 0).then_some(host))
    }
}

impl Read for Qcow2Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let cluster = 1u64 << self.cluster_bits;
        let within = self.pos & (cluster - 1);
        let n = (buf.len() as u64)
            .min(cluster - within)
            .min(self.size - self.pos) as usize;
        match self.host_cluster(self.pos)? {
            Some(host) => {
                self.file.seek(SeekFrom::Start(host + within))?;
                self.file.read_exact(&mut buf[..n])?;
            }
            None => buf[..n].fill(0),
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Read the layer the guest wrote to the build step's output disk (qcow2,
/// or raw: u64 LE length, then an uncompressed tar) into `out`. Returns the
/// number of tar entries (0: the step changed nothing).
pub fn read_layer_output(disk: &Path, out: &Path) -> Result<usize> {
    let mut file = File::open(disk).with_context(|| format!("opening {}", disk.display()))?;
    let mut magic = [0u8; 4];
    let qcow2 = file.read(&mut magic)? == 4 && &magic == b"QFI\xfb";
    file.seek(SeekFrom::Start(0))?;
    let (mut file, total): (Box<dyn Read>, u64) = if qcow2 {
        let reader = Qcow2Reader::open(file)?;
        let total = reader.size();
        (Box::new(BufReader::with_capacity(1 << 20, reader)), total)
    } else {
        let total = file.metadata()?.len();
        (Box::new(file), total)
    };
    let mut len = [0u8; 8];
    file.read_exact(&mut len)
        .context("build step wrote no layer")?;
    let len = u64::from_le_bytes(len);
    if len == 0 || len > total.saturating_sub(8) {
        bail!("build step wrote a bad layer length {len} (disk holds {total} bytes)");
    }
    let mut output = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let copied = io::copy(&mut (&mut file).take(len), &mut output)?;
    if copied != len {
        bail!("build step layer is truncated");
    }
    drop(output);
    let mut count = 0;
    let mut archive = Archive::new(BufReader::new(File::open(out)?));
    for entry in archive.entries().context("build step layer is not a tar")? {
        let entry = entry.context("build step layer is not a valid tar")?;
        if layer_rel(&entry.path_bytes()).is_some() {
            count += 1;
        }
    }
    Ok(count)
}

/// Largest layer one RUN step may write (KIRE_BUILD_LAYER_MAX, bytes or
/// with a K/M/G suffix). The output disk is a qcow2 of this size plus 8
/// bytes: it only takes the space the layer does.
fn layer_max() -> Result<u64> {
    match std::env::var("KIRE_BUILD_LAYER_MAX") {
        Ok(value) => parse_layer_max(&value),
        Err(_) => Ok(1 << 30),
    }
}

/// A RUN step's layer cannot be larger than its scratch disk.
const MAX_LAYER_MAX: u64 = crate::vm::IMAGE_DISK_SIZE;

fn parse_layer_max(value: &str) -> Result<u64> {
    let value = value.trim();
    let (digits, shift) = match value.chars().last() {
        Some('k' | 'K') => (&value[..value.len() - 1], 10),
        Some('m' | 'M') => (&value[..value.len() - 1], 20),
        Some('g' | 'G') => (&value[..value.len() - 1], 30),
        _ => (value, 0),
    };
    let n: u64 = digits
        .parse()
        .with_context(|| format!("invalid KIRE_BUILD_LAYER_MAX: {value}"))?;
    n.checked_mul(1 << shift)
        .filter(|&n| n <= MAX_LAYER_MAX)
        .with_context(|| format!("KIRE_BUILD_LAYER_MAX is too large: {value}"))
}

/// A layer a build step produced.
pub struct NewLayer {
    pub descriptor: Descriptor,
    pub diff_id: String,
}

/// State of one Linux `kire build`: the image's layers so far, a lazily
/// built path index, and the VM disk holding the image so far.
pub struct LinuxBuild {
    base: ImageRecord,
    work: PathBuf,
    /// Blob path and media type of every layer so far (base + new).
    layers: Vec<(PathBuf, String)>,
    /// Index and the number of layers applied to it.
    index: Option<(PathIndex, usize)>,
    /// Current build disk and the number of layers it holds.
    disk: Option<(PathBuf, usize)>,
    steps: usize,
}

impl LinuxBuild {
    pub fn new(store: &Store, base: &ImageRecord, work: PathBuf) -> Result<Self> {
        fs::create_dir_all(&work)?;
        let mut layers = Vec::new();
        for layer in &base.manifest.layers {
            if layer.media_type.contains("zstd") {
                bail!(
                    "zstd-compressed layers are not supported yet ({})",
                    layer.digest
                );
            }
            layers.push((store.blob_path(&layer.digest)?, layer.media_type.clone()));
        }
        Ok(Self {
            base: base.clone(),
            work,
            layers,
            index: None,
            disk: None,
            steps: 0,
        })
    }

    fn layer_paths(&self) -> Vec<PathBuf> {
        self.layers.iter().map(|(path, _)| path.clone()).collect()
    }

    fn index(&mut self) -> Result<&PathIndex> {
        let (index, applied) = self.index.get_or_insert_with(Default::default);
        for (path, _) in &self.layers[*applied..] {
            index.apply_blob(path)?;
            *applied += 1;
        }
        Ok(&self.index.as_ref().unwrap().0)
    }

    /// Gzip and store an uncompressed layer tar; record it.
    fn add_layer(&mut self, store: &Store, tar: &Path) -> Result<NewLayer> {
        if let Some((index, applied)) = &mut self.index {
            if *applied == self.layers.len() {
                index.apply_layer(BufReader::new(File::open(tar)?))?;
                *applied += 1;
            }
        }
        let (digest, diff_id, size) = store.store_layer_tar(tar)?;
        self.layers.push((
            store.blob_path(&digest)?,
            MEDIA_TYPE_OCI_LAYER_GZIP.to_string(),
        ));
        Ok(NewLayer {
            descriptor: Descriptor::new(MEDIA_TYPE_OCI_LAYER_GZIP, digest, size),
            diff_id,
        })
    }

    /// COPY/ADD: build the layer from the context, no VM needed.
    /// `flags` are the instruction's `--chown=`/`--chmod=` options.
    pub fn copy(
        &mut self,
        store: &Store,
        sources: &[PathBuf],
        dest: &str,
        flags: &[String],
    ) -> Result<NewLayer> {
        let options = copy_options(flags, &self.layer_paths())?;
        self.steps += 1;
        let tar = self.work.join(format!("copy{}.tar", self.steps));
        copy_layer(self.index()?, sources, dest, &options, &tar)?;
        self.add_layer(store, &tar)
    }

    /// The disk holding every layer so far, made incrementally.
    fn current_disk(&mut self, store: &Store) -> Result<PathBuf> {
        let (disk, held) = match self.disk.take() {
            Some(current) => current,
            None => (
                launcher::ensure_image_disk(store, &self.base)?,
                self.base.manifest.layers.len(),
            ),
        };
        if held == self.layers.len() {
            self.disk = Some((disk.clone(), held));
            return Ok(disk);
        }
        let next = self.work.join(format!("disk{}.qcow2", self.layers.len()));
        launcher::unpack_to_disk(
            store,
            &self.base.config,
            &next,
            Some(&disk),
            &self.layers[held..],
        )
        .context("applying the new layers to the build disk")?;
        self.disk = Some((next.clone(), self.layers.len()));
        Ok(next)
    }

    /// RUN: one VM in build mode. None when the step changed nothing.
    pub fn run(
        &mut self,
        store: &Store,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cwd: &str,
        user: &str,
    ) -> Result<Option<NewLayer>> {
        if !cwd.starts_with('/') {
            bail!("working directory must be absolute: {cwd}");
        }
        let disk = self.current_disk(store)?;
        self.steps += 1;
        let step = self.steps;
        let top = self.work.join(format!("run{step}.qcow2"));
        let scratch = self.work.join(format!("run{step}-scratch.qcow2"));
        let output = self.work.join(format!("run{step}-layer.qcow2"));
        let max = layer_max()?;
        launcher::create_qcow2(&top, Some(&disk))?;
        launcher::create_qcow2(&scratch, None)?;
        // qcow2, not raw: Haiku's BFS has no sparse files, and the layer
        // is usually far smaller than the limit.
        crate::vm::create_qcow2(&output, max + 8, None)?;
        let config = step_config(argv, env, cwd, user, max);
        let code =
            launcher::run_build_step(store, &self.base.config, &config, &top, &output, &scratch);
        let _ = fs::remove_file(&top);
        let _ = fs::remove_file(&scratch);
        let code = code?;
        if code != 0 {
            let _ = fs::remove_file(&output);
            bail!("exit code {code}");
        }
        let tar = self.work.join(format!("run{step}.tar"));
        let entries = read_layer_output(&output, &tar);
        let _ = fs::remove_file(&output);
        if entries? == 0 {
            let _ = fs::remove_file(&tar);
            return Ok(None);
        }
        self.add_layer(store, &tar).map(Some)
    }
}

/// Config JSON for a build-mode VM (design § build).
pub fn step_config(
    argv: Vec<String>,
    env: Vec<(String, String)>,
    cwd: &str,
    user: &str,
    layer_max: u64,
) -> serde_json::Value {
    serde_json::json!({
        "mode": "build",
        "argv": argv,
        "env": env.into_iter().map(|(k, v)| [k, v]).collect::<Vec<_>>(),
        "cwd": cwd,
        "user": user,
        "hostname": crate::util::random_hex(6),
        "tty": false,
        "stdin": false,
        "rows": 24,
        "cols": 80,
        "network": "user",
        "dns": ["10.0.2.3"],
        "volumes": [],
        "keep_running": false,
        "layer_dev": "vdc",
        "layer_max": layer_max,
        "scratch_dev": "vdd",
    })
}

/// The VM side of a Linux build (src/vm.rs, src/vmrun.rs).
mod launcher {
    use super::*;
    use crate::vm::Drive;

    pub fn ensure_image_disk(store: &Store, image: &ImageRecord) -> Result<PathBuf> {
        crate::vmrun::ensure_image_disk(store, image)
    }

    pub fn unpack_to_disk(
        store: &Store,
        config: &ImageConfig,
        out: &Path,
        backing: Option<&Path>,
        layers: &[(PathBuf, String)],
    ) -> Result<()> {
        let arch = crate::vm::linux_image_arch(config)?;
        crate::vmrun::unpack_to_disk(store, arch, out, backing, layers)
    }

    pub fn create_qcow2(path: &Path, backing: Option<&Path>) -> Result<()> {
        crate::vm::create_qcow2(path, crate::vm::IMAGE_DISK_SIZE, backing)
    }

    /// vda = `top`, vdc = `output`, vdd = `scratch` (all qcow2); returns the exit code.
    pub fn run_build_step(
        store: &Store,
        image: &ImageConfig,
        config: &serde_json::Value,
        top: &Path,
        output: &Path,
        scratch: &Path,
    ) -> Result<i32> {
        let arch = crate::vm::linux_image_arch(image)?;
        let drive = |path: &Path, format| Drive {
            path: path.to_path_buf(),
            format,
            readonly: false,
        };
        crate::vmrun::run_foreground(
            store,
            arch,
            config,
            drive(top, "qcow2"),
            vec![drive(output, "qcow2"), drive(scratch, "qcow2")],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary directory, removed when dropped (also when a test fails).
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "kire-vmbuild-{name}-{}",
            crate::util::random_hex(6)
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn tar_of(entries: &[(&str, EntryType, u32, u64, &str)]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (path, kind, mode, owner, data_or_link) in entries {
            let mut header = Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(*mode);
            header.set_uid(*owner);
            header.set_gid(*owner);
            if *kind == EntryType::Symlink {
                header.set_size(0);
                builder
                    .append_link(&mut header, path, data_or_link)
                    .unwrap();
            } else {
                header.set_size(data_or_link.len() as u64);
                builder
                    .append_data(&mut header, path, data_or_link.as_bytes())
                    .unwrap();
            }
        }
        builder.into_inner().unwrap()
    }

    fn alpine_like() -> PathIndex {
        let mut index = PathIndex::default();
        let layer = tar_of(&[
            ("bin", EntryType::Directory, 0o755, 0, ""),
            ("bin/sh", EntryType::Regular, 0o755, 0, "elf"),
            ("usr", EntryType::Directory, 0o755, 0, ""),
            ("usr/bin", EntryType::Directory, 0o755, 0, ""),
            ("usr/local", EntryType::Directory, 0o755, 0, ""),
            ("usr/local/bin", EntryType::Directory, 0o755, 0, ""),
            ("tmp", EntryType::Directory, 0o1777, 0, ""),
            ("home", EntryType::Directory, 0o755, 0, ""),
            ("home/app", EntryType::Directory, 0o750, 1000, ""),
            ("etc", EntryType::Directory, 0o755, 0, ""),
            ("etc/motd", EntryType::Regular, 0o644, 0, "hi"),
            (
                "etc/passwd",
                EntryType::Regular,
                0o644,
                0,
                "root:x:0:0::/root:/bin/sh\n",
            ),
            ("lib64", EntryType::Symlink, 0o777, 0, "usr/lib"),
            ("usr/lib", EntryType::Directory, 0o755, 0, ""),
            ("var", EntryType::Directory, 0o755, 0, ""),
            ("var/run", EntryType::Symlink, 0o777, 0, "/run"),
            ("run", EntryType::Directory, 0o755, 0, ""),
        ]);
        index.apply_layer(&layer[..]).unwrap();
        index
    }

    fn layer_entries(path: &Path) -> BTreeMap<String, (EntryType, u32, u64, Vec<u8>)> {
        let mut archive = Archive::new(File::open(path).unwrap());
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let mut data = Vec::new();
                if entry.header().entry_type() == EntryType::Symlink {
                    data = entry.link_name_bytes().unwrap().to_vec();
                } else {
                    entry.read_to_end(&mut data).unwrap();
                }
                (
                    entry.path().unwrap().to_string_lossy().to_string(),
                    (
                        entry.header().entry_type(),
                        entry.header().mode().unwrap(),
                        entry.header().uid().unwrap(),
                        data,
                    ),
                )
            })
            .collect()
    }

    #[test]
    fn index_applies_whiteouts_and_opaque_dirs() {
        let mut index = alpine_like();
        let upper = tar_of(&[
            ("etc/.wh.motd", EntryType::Regular, 0o644, 0, ""),
            ("home/.wh..wh..opq", EntryType::Regular, 0o644, 0, ""),
            ("home/new", EntryType::Directory, 0o755, 0, ""),
            ("usr/local", EntryType::Regular, 0o644, 0, "now a file"),
        ]);
        index.apply_layer(&upper[..]).unwrap();
        assert!(index.get(Path::new("etc/motd")).is_none());
        assert!(index.get(Path::new("etc/passwd")).is_some());
        assert!(index.get(Path::new("home/app")).is_none());
        assert!(index.get(Path::new("home/new")).is_some());
        assert_eq!(index.get(Path::new("usr/local")).unwrap().kind, Kind::File);
        assert!(index.get(Path::new("usr/local/bin")).is_none());
    }

    #[test]
    fn index_resolves_symlinks_inside_the_root() {
        let index = alpine_like();
        assert_eq!(
            index.resolve(Path::new("lib64/x"), true),
            Path::new("usr/lib/x")
        );
        assert_eq!(
            index.resolve(Path::new("var/run"), false),
            Path::new("var/run")
        );
        assert_eq!(index.resolve(Path::new("var/run"), true), Path::new("run"));
        assert!(index.is_dir(Path::new("lib64")));
        assert!(index.is_dir(Path::new("tmp")));
        assert!(!index.is_dir(Path::new("etc/motd")));
        assert!(!index.is_dir(Path::new("nope")));
    }

    #[test]
    fn copy_file_into_existing_dir_without_slash() {
        let index = alpine_like();
        let ctx = temp_dir("ctx1");
        fs::write(ctx.join("tool"), b"#!/bin/sh\necho tool\n").unwrap();
        fs::set_permissions(ctx.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        let out = ctx.join("layer.tar");
        copy_layer(
            &index,
            &[ctx.join("tool")],
            "/usr/local/bin",
            &CopyOptions::default(),
            &out,
        )
        .unwrap();
        let entries = layer_entries(&out);
        let keys: Vec<&String> = entries.keys().collect();
        assert_eq!(
            keys,
            vec!["usr", "usr/local", "usr/local/bin", "usr/local/bin/tool"]
        );
        let tool = &entries["usr/local/bin/tool"];
        assert_eq!((tool.0, tool.1, tool.2), (EntryType::Regular, 0o755, 0));
        assert_eq!(tool.3, b"#!/bin/sh\necho tool\n");
    }

    #[test]
    fn copy_to_new_path_and_keeps_parent_metadata() {
        let index = alpine_like();
        let ctx = temp_dir("ctx2");
        fs::write(ctx.join("a.conf"), b"x=1").unwrap();
        let out = ctx.join("layer.tar");
        // New file name in an existing sticky dir: /tmp keeps 1777.
        copy_layer(
            &index,
            &[ctx.join("a.conf")],
            "/tmp/b.conf",
            &CopyOptions::default(),
            &out,
        )
        .unwrap();
        let entries = layer_entries(&out);
        assert_eq!(entries["tmp"].1, 0o1777);
        assert_eq!(entries["tmp/b.conf"].3, b"x=1");
        // New nested destination: parents made 0755.
        copy_layer(
            &index,
            &[ctx.join("a.conf")],
            "/opt/app/conf/",
            &CopyOptions::default(),
            &out,
        )
        .unwrap();
        let entries = layer_entries(&out);
        assert_eq!(entries["opt"].1, 0o755);
        assert_eq!(entries["opt/app/conf"].0, EntryType::Directory);
        assert!(entries.contains_key("opt/app/conf/a.conf"));
    }

    #[test]
    fn copy_dir_contents_with_chown_chmod_and_symlinked_parent() {
        let index = alpine_like();
        let ctx = temp_dir("ctx3");
        let src = ctx.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f"), b"f").unwrap();
        std::os::unix::fs::symlink("sub/f", src.join("ln")).unwrap();
        let out = ctx.join("layer.tar");
        let options = CopyOptions {
            chown: Some((1000, 1000)),
            chmod: Some(0o600),
        };
        copy_layer(
            &index,
            std::slice::from_ref(&src),
            "/lib64/app",
            &options,
            &out,
        )
        .unwrap();
        let entries = layer_entries(&out);
        // /lib64 -> usr/lib, so everything lands under usr/lib.
        assert!(
            entries.keys().all(|k| k.starts_with("usr")),
            "{:?}",
            entries.keys()
        );
        assert_eq!(entries["usr/lib"].2, 0, "existing dir keeps its owner");
        assert_eq!(entries["usr/lib/app"].2, 1000);
        assert_eq!(entries["usr/lib"].1, 0o755, "existing dir keeps its mode");
        assert_eq!(
            entries["usr/lib/app/sub"].1, 0o600,
            "--chmod applies to copied dirs"
        );
        assert_eq!(entries["usr/lib/app/sub/f"].1, 0o600);
        assert_eq!(entries["usr/lib/app/sub/f"].2, 1000);
        assert_eq!(entries["usr/lib/app/ln"].0, EntryType::Symlink);
        assert_eq!(entries["usr/lib/app/ln"].3, b"sub/f");
    }

    #[test]
    fn copy_multiple_sources_needs_dir() {
        let index = alpine_like();
        let ctx = temp_dir("ctx4");
        fs::write(ctx.join("a"), b"a").unwrap();
        fs::write(ctx.join("b"), b"b").unwrap();
        let out = ctx.join("layer.tar");
        let sources = [ctx.join("a"), ctx.join("b")];
        assert!(copy_layer(&index, &sources, "/newfile", &CopyOptions::default(), &out).is_err());
        copy_layer(&index, &sources, "/etc", &CopyOptions::default(), &out).unwrap();
        let entries = layer_entries(&out);
        assert!(entries.contains_key("etc/a") && entries.contains_key("etc/b"));
    }

    #[test]
    fn chown_names_come_from_the_image() {
        let ctx = temp_dir("chown");
        let l1 = ctx.join("l1.tar");
        let l2 = ctx.join("l2.tar");
        fs::write(
            &l1,
            tar_of(&[
                (
                    "etc/passwd",
                    EntryType::Regular,
                    0o644,
                    0,
                    "root:x:0:0::/root:/bin/sh\n",
                ),
                (
                    "etc/group",
                    EntryType::Regular,
                    0o644,
                    0,
                    "root:x:0:\nwww:x:82:\n",
                ),
            ]),
        )
        .unwrap();
        fs::write(
            &l2,
            tar_of(&[(
                "etc/passwd",
                EntryType::Regular,
                0o644,
                0,
                "root:x:0:0::/root:/bin/sh\nnginx:x:101:101::/:/sbin/nologin\n",
            )]),
        )
        .unwrap();
        let layers = vec![l1, l2];
        assert_eq!(resolve_chown("nginx", &layers).unwrap(), (101, 101));
        assert_eq!(resolve_chown("nginx:www", &layers).unwrap(), (101, 82));
        assert_eq!(resolve_chown("5:6", &layers).unwrap(), (5, 6));
        assert!(resolve_chown("nobody", &layers).is_err());
    }

    #[test]
    fn reads_length_prefixed_layer_output() {
        let dir = temp_dir("out");
        let tar = tar_of(&[
            ("etc/.wh.motd", EntryType::Regular, 0o644, 0, ""),
            ("usr/bin/curl", EntryType::Regular, 0o755, 0, "elf"),
        ]);
        let disk = dir.join("out.raw");
        let mut bytes = (tar.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(&tar);
        bytes.extend_from_slice(&[0u8; 4096]);
        fs::write(&disk, &bytes).unwrap();
        let out = dir.join("layer.tar");
        assert_eq!(read_layer_output(&disk, &out).unwrap(), 2);
        assert_eq!(fs::read(&out).unwrap(), tar);

        // Empty layer (just the end-of-archive blocks): zero entries.
        let empty = Builder::new(Vec::new()).into_inner().unwrap();
        let mut bytes = (empty.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(&empty);
        fs::write(&disk, &bytes).unwrap();
        assert_eq!(read_layer_output(&disk, &out).unwrap(), 0);

        // Nothing written (all zeros) or a length past the end: errors.
        fs::write(&disk, vec![0u8; 4096]).unwrap();
        assert!(read_layer_output(&disk, &out).is_err());
        let mut bytes = 1_000_000u64.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0u8; 100]);
        fs::write(&disk, &bytes).unwrap();
        assert!(read_layer_output(&disk, &out).is_err());
    }

    /// An opaque marker or whiteout hides lower layers only, even when it
    /// comes after the layer's own copy of the file.
    #[test]
    fn whiteouts_do_not_hide_their_own_layer() {
        let ctx = temp_dir("opq");
        let l1 = ctx.join("l1.tar");
        let l2 = ctx.join("l2.tar");
        let l3 = ctx.join("l3.tar");
        let passwd = |text: &str| ("etc/passwd", EntryType::Regular, 0o644, 0, text.to_string());
        let write = |path: &Path, entries: Vec<(&str, EntryType, u32, u64, String)>| {
            let entries: Vec<(&str, EntryType, u32, u64, &str)> = entries
                .iter()
                .map(|(p, k, m, o, d)| (*p, *k, *m, *o, d.as_str()))
                .collect();
            fs::write(path, tar_of(&entries)).unwrap();
        };
        write(&l1, vec![passwd("root:x:0:0::/root:/bin/sh\n")]);
        write(
            &l2,
            vec![
                passwd("app:x:1000:1000::/home/app:/bin/sh\n"),
                (
                    "etc/.wh..wh..opq",
                    EntryType::Regular,
                    0o644,
                    0,
                    String::new(),
                ),
            ],
        );
        let layers = vec![l1.clone(), l2.clone()];
        assert_eq!(resolve_chown("app", &layers).unwrap(), (1000, 1000));
        assert!(resolve_chown("root", &layers).is_err());
        write(
            &l3,
            vec![(
                "etc/.wh.passwd",
                EntryType::Regular,
                0o644,
                0,
                String::new(),
            )],
        );
        let layers = vec![l1, l2, l3];
        assert_eq!(
            read_file_from_layers(&layers, Path::new("etc/passwd")).unwrap(),
            None
        );
    }

    #[test]
    fn copy_options_refuse_unknown_flags() {
        let options = copy_options(&["--chmod=750".into(), "--chown=5:6".into()], &[]).unwrap();
        assert_eq!((options.chown, options.chmod), (Some((5, 6)), Some(0o750)));
        for bad in ["--from=builder", "--link", "--chmod=u+x", "--chmod=17777"] {
            assert!(copy_options(&[bad.into()], &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn layer_max_values() {
        assert_eq!(parse_layer_max("512M").unwrap(), 512 << 20);
        assert_eq!(parse_layer_max(" 2g ").unwrap(), 2 << 30);
        assert_eq!(parse_layer_max("4096").unwrap(), 4096);
        assert!(parse_layer_max("x").is_err());
        assert!(parse_layer_max("17179869184G").is_err(), "overflows");
        assert!(
            parse_layer_max("65G").is_err(),
            "larger than the scratch disk"
        );
    }

    /// Put `data` at offset 0 of a qcow2 made by `create_qcow2`, the way
    /// QEMU would: an L2 table and data clusters appended to the file.
    fn qcow2_write(path: &Path, data: &[u8]) {
        const CLUSTER: u64 = 1 << 16;
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let mut end = file.seek(SeekFrom::End(0)).unwrap().div_ceil(CLUSTER) * CLUSTER;
        let l2 = end;
        end += CLUSTER;
        file.set_len(end).unwrap();
        file.seek(SeekFrom::Start(3 * CLUSTER)).unwrap();
        file.write_all(&(l2 | 1 << 63).to_be_bytes()).unwrap();
        for (i, chunk) in data.chunks(CLUSTER as usize).enumerate() {
            let host = end;
            end += CLUSTER;
            file.seek(SeekFrom::Start(host)).unwrap();
            file.write_all(chunk).unwrap();
            file.set_len(end).unwrap();
            file.seek(SeekFrom::Start(l2 + i as u64 * 8)).unwrap();
            file.write_all(&(host | 1 << 63).to_be_bytes()).unwrap();
        }
    }

    #[test]
    fn reads_layer_output_from_qcow2() {
        let dir = temp_dir("qcow2");
        let tar = tar_of(&[("big", EntryType::Regular, 0o644, 0, &"x".repeat(200_000))]);
        let mut bytes = (tar.len() as u64).to_le_bytes().to_vec();
        bytes.extend_from_slice(&tar);
        let disk = dir.join("out.qcow2");
        crate::vm::create_qcow2(&disk, (1 << 30) + 8, None).unwrap();
        // Nothing written yet: reads as zeros.
        assert!(read_layer_output(&disk, &dir.join("none.tar")).is_err());
        qcow2_write(&disk, &bytes);
        assert!(
            fs::metadata(&disk).unwrap().len() < 1 << 20,
            "qcow2 stays small"
        );
        let out = dir.join("layer.tar");
        assert_eq!(read_layer_output(&disk, &out).unwrap(), 1);
        assert_eq!(fs::read(&out).unwrap(), tar);
    }
}
