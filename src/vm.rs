//! Linux images run in a small Linux VM per container (see
//! docs/linux-vm-design.md). This module holds the pieces that need no
//! running VM: the VM kit (kernel + initramfs), accelerator and QEMU
//! detection, qcow2 disks, the config block and the QEMU command line.
//! `vmrun` starts and talks to the VMs.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::oci::ImageConfig;
use crate::store::Store;
use crate::util;

/// Release number of the VM kit this kire uses (release `vmkit-<N>` under
/// [`VMKIT_URL_BASE`]).
pub const VMKIT_VERSION: u32 = 4;
const VMKIT_SHA256_X86_64: &str =
    "3c99b417fecd6b7193c48a65d927a089ac7f17821091f0f9a17753bcf437e655";
const VMKIT_SHA256_AARCH64: &str =
    "2a590aa713204d34037d268d66efc7b76b4d46d0936dbf3e4e384280b8041462";
/// Where the `vmkit-<N>` releases live. `KIRE_VMKIT_URL` overrides it (a
/// mirror); the checksums above are checked either way.
const VMKIT_URL_BASE: &str = "https://github.com/kallisti5/kire/releases/download";

pub const RUNTIME_LINUX_VM: &str = "linux-vm";
pub const DEFAULT_MEMORY_MB: u32 = 512;
pub const DEFAULT_CPUS: u32 = 2;

// ---------------------------------------------------------------- platform

/// Guest architecture, in QEMU's spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    pub fn host() -> Option<Arch> {
        match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }

    pub fn from_oci(arch: &str) -> Option<Arch> {
        match arch {
            "amd64" | "x86_64" => Some(Arch::X86_64),
            "arm64" | "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }

    pub fn qemu_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
        }
    }

    pub fn oci_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "amd64",
            Arch::Aarch64 => "arm64",
        }
    }
}

/// True for images kire runs in a Linux VM.
pub fn is_linux_image(config: &ImageConfig) -> bool {
    config.os == "linux"
}

/// The architecture a Linux image runs as on this host, or an error that
/// says why it can't run. Only the host's own architecture is supported.
pub fn linux_image_arch(config: &ImageConfig) -> Result<Arch> {
    let host = Arch::host().context("Linux images need an x86_64 or aarch64 host")?;
    match Arch::from_oci(&config.architecture) {
        Some(arch) if arch == host => Ok(arch),
        _ => bail!(
            "image is {}; this host runs Linux images for linux/{} only",
            config.platform(),
            host.oci_name()
        ),
    }
}

/// The platform `kire pull` picks second (after Haiku) from a multi-arch index.
pub fn host_linux_platform() -> Option<(&'static str, &'static str)> {
    Arch::host().map(|arch| ("linux", arch.oci_name()))
}

// ---------------------------------------------------------------- accel/QEMU

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accel {
    Kvm,
    Nvmm,
    Tcg,
}

impl Accel {
    pub fn name(self) -> &'static str {
        match self {
            Accel::Kvm => "kvm",
            Accel::Nvmm => "nvmm",
            Accel::Tcg => "tcg",
        }
    }
}

fn device_usable(path: &str) -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok()
}

/// The accelerator for a guest of `arch`: KVM on Linux (development hosts),
/// NVMM on Renku/Haiku when /dev/misc/nvmm opens, else TCG.
/// `KIRE_VM_ACCEL=kvm|nvmm|tcg` overrides.
pub fn detect_accel(arch: Arch) -> Accel {
    if let Ok(value) = std::env::var("KIRE_VM_ACCEL") {
        match value.as_str() {
            "kvm" => return Accel::Kvm,
            "nvmm" => return Accel::Nvmm,
            "tcg" => return Accel::Tcg,
            _ => {}
        }
    }
    if Some(arch) != Arch::host() {
        return Accel::Tcg;
    }
    if cfg!(target_os = "linux") && device_usable("/dev/kvm") {
        return Accel::Kvm;
    }
    if !cfg!(target_os = "linux")
        && arch == Arch::X86_64
        && device_usable("/dev/misc/nvmm")
        && nvmm_safe(&kernel_version())
    {
        return Accel::Nvmm;
    }
    Accel::Tcg
}

/// The running kernel's version string (`uname -v`), e.g. "hrev60072+4685 Dec 27 2026".
fn kernel_version() -> String {
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut name) } != 0 {
        return String::new();
    }
    let bytes: Vec<u8> = name
        .version
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Renku kernels before hrev60072+4328 panic when a QEMU NVMM guest exits
/// (nvmm_haiku.cpp RefCount assert, fixed by RenkuOS/Source#1684). Use NVMM
/// only on a kernel known to have the fix; anything unrecognised gets TCG.
fn nvmm_safe(version: &str) -> bool {
    let Some(rest) = version
        .split_whitespace()
        .next()
        .and_then(|v| v.strip_prefix("hrev"))
    else {
        return false;
    };
    // Renku's versions are hrevBASE+N; a plain hrevBASE is upstream Haiku,
    // which doesn't have the fix.
    let Some((base, extra)) = rest.split_once('+') else {
        return false;
    };
    match (base.parse::<u64>(), extra.parse::<u64>()) {
        (Ok(base), Ok(extra)) => (base, extra) >= (60072, 4328),
        _ => false,
    }
}

/// `qemu-system-<arch>` from PATH (or `KIRE_QEMU`).
pub fn find_qemu(arch: Arch) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KIRE_QEMU") {
        return Some(PathBuf::from(path));
    }
    let path_env = std::env::var("PATH").unwrap_or_default();
    util::find_in_path(&format!("qemu-system-{}", arch.qemu_name()), &path_env)
}

pub fn require_qemu(arch: Arch) -> Result<PathBuf> {
    find_qemu(arch).with_context(|| {
        format!(
            "qemu-system-{} not found in PATH; Linux images need QEMU (pkgman install qemu)",
            arch.qemu_name()
        )
    })
}

/// Whether `qemu` can export a host folder to the guest over 9p: its
/// `-device help` lists `virtio-9p-pci` (only builds with virtfs support
/// have it). Runs QEMU once (about 25 ms on Linux).
pub fn qemu_has_9p(qemu: &Path) -> bool {
    std::process::Command::new(qemu)
        .args(["-machine", "none", "-device", "help"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|out| lists_9p(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or(false)
}

fn lists_9p(device_help: &str) -> bool {
    device_help
        .lines()
        .any(|line| line.trim_start().starts_with("name \"virtio-9p-pci\""))
}

/// Whether this start can share volumes live (9p), or why not.
/// `KIRE_VM_9P=0` (or false, no, off) turns live sharing off (read-only
/// copies only).
pub fn volume_sharing(qemu: &Path, kit_version: &str) -> crate::vmvol::Sharing {
    use crate::vmvol::Sharing;
    if let Ok(value) = std::env::var("KIRE_VM_9P") {
        if is_off(&value) {
            return Sharing::Copy(format!("turned off by KIRE_VM_9P={value}"));
        }
    }
    if !kit_has_9p(kit_version) {
        return Sharing::Copy(format!(
            "VM kit {kit_version} can't mount shared folders (kit 3 and later can)"
        ));
    }
    if !qemu_has_9p(qemu) {
        return Sharing::Copy(format!("{} has no virtio-9p-pci device", qemu.display()));
    }
    Sharing::Live
}

/// 0, false, no or off, in any case.
fn is_off(value: &str) -> bool {
    ["0", "false", "no", "off"]
        .iter()
        .any(|off| value.trim().eq_ignore_ascii_case(off))
}

/// Kits from 3 on mount 9p volumes; a KIRE_VMKIT ("dev") kit is assumed to.
fn kit_has_9p(version: &str) -> bool {
    version.parse::<u32>().map_or(true, |n| n >= 3)
}

// ---------------------------------------------------------------- VM kit

#[derive(Clone, Debug)]
pub struct Kit {
    pub dir: PathBuf,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    /// "1", or "dev" for a KIRE_VMKIT directory.
    pub version: String,
}

fn kit_sha256(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => VMKIT_SHA256_X86_64,
        Arch::Aarch64 => VMKIT_SHA256_AARCH64,
    }
}

pub fn kit_dir(store: &Store, arch: Arch) -> PathBuf {
    store
        .root
        .join("vmkit")
        .join(format!("{}-{}", VMKIT_VERSION, arch.qemu_name()))
}

fn kit_in(dir: &Path, version: String) -> Option<Kit> {
    let kernel = dir.join("kernel");
    let initramfs = dir.join("initramfs.gz");
    (kernel.is_file() && initramfs.is_file()).then(|| Kit {
        dir: dir.to_path_buf(),
        kernel,
        initramfs,
        version,
    })
}

/// The kit if it is already available (KIRE_VMKIT or the store), without
/// downloading.
pub fn local_kit(store: &Store, arch: Arch) -> Result<Option<Kit>> {
    if let Some(dir) = std::env::var_os("KIRE_VMKIT") {
        let dir = PathBuf::from(dir);
        // Either the files themselves or one subdirectory per architecture.
        let arch_dir = dir.join(arch.qemu_name());
        if let Some(kit) = kit_in(&arch_dir, "dev".into()).or_else(|| kit_in(&dir, "dev".into())) {
            return Ok(Some(kit));
        }
        bail!(
            "KIRE_VMKIT={} has no kernel and initramfs.gz",
            dir.display()
        );
    }
    Ok(kit_in(&kit_dir(store, arch), VMKIT_VERSION.to_string()))
}

/// The kit, downloading and verifying it on first use.
pub fn ensure_kit(store: &Store, arch: Arch) -> Result<Kit> {
    if let Some(kit) = local_kit(store, arch)? {
        return Ok(kit);
    }
    fetch_kit(store, arch)
}

pub fn kit_url(arch: Arch) -> String {
    let base = std::env::var("KIRE_VMKIT_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| VMKIT_URL_BASE.to_string());
    format!(
        "{}/vmkit-{n}/kire-vmkit-{n}-{a}.tar.gz",
        base.trim_end_matches('/'),
        n = VMKIT_VERSION,
        a = arch.qemu_name()
    )
}

/// Download, verify and unpack the pinned kit into `<store>/vmkit/<N>-<arch>/`.
pub fn fetch_kit(store: &Store, arch: Arch) -> Result<Kit> {
    let expected = kit_sha256(arch);
    if expected.is_empty() {
        bail!(
            "this kire has no published VM kit pinned for {} yet; \
             set KIRE_VMKIT to a directory holding kernel and initramfs.gz",
            arch.qemu_name()
        );
    }
    store.ensure()?;
    let dest = kit_dir(store, arch);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    // One download at a time; another kire may have installed it meanwhile.
    let _lock = FileLock::exclusive(&dest.with_extension("lock"))?;
    if let Some(kit) = kit_in(&dest, VMKIT_VERSION.to_string()) {
        return Ok(kit);
    }
    let url = kit_url(arch);
    eprintln!("kire: fetching VM kit {url}");
    let tmp = store
        .tmp_dir()
        .join(format!("vmkit-{}", util::random_hex(6)));
    fs::create_dir_all(&tmp)?;
    let result = (|| {
        let tarball = tmp.join("kit.tar.gz");
        crate::registry::download_url(store, &url, &tarball)?;
        let actual = util::sha256_file(&tarball)?;
        if actual != format!("sha256:{expected}") {
            bail!("VM kit checksum mismatch: expected sha256:{expected}, got {actual}");
        }
        let unpacked = tmp.join("kit");
        fs::create_dir_all(&unpacked)?;
        let file = fs::File::open(&tarball)?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        archive.unpack(&unpacked).context("unpacking the VM kit")?;
        let version = fs::read_to_string(unpacked.join("VERSION")).unwrap_or_default();
        if version.trim() != VMKIT_VERSION.to_string() {
            bail!(
                "VM kit says VERSION {:?}, expected {VMKIT_VERSION}",
                version.trim()
            );
        }
        kit_in(&unpacked, String::new()).context("VM kit has no kernel and initramfs.gz")?;
        // Only an incomplete kit is left here (a complete one was returned
        // above, under the lock).
        let _ = fs::remove_dir_all(&dest);
        fs::rename(&unpacked, &dest).context("installing the VM kit")?;
        Ok(dest)
    })();
    let _ = fs::remove_dir_all(&tmp);
    let dest = result?;
    kit_in(&dest, VMKIT_VERSION.to_string()).context("VM kit vanished after install")
}

// ---------------------------------------------------------------- locks

/// An advisory `flock` on a file, held until dropped. The lock belongs to the
/// open file, so it also goes away when the holder dies. Haiku has `flock`
/// too (libroot `flock()` -> kernel `_user_flock`, bound to the descriptor).
pub struct FileLock(fs::File);

impl FileLock {
    fn open(path: &Path, create: bool) -> std::io::Result<fs::File> {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)
    }

    fn take(path: &Path, op: libc::c_int) -> Result<Option<FileLock>> {
        let file = Self::open(path, true)
            .with_context(|| format!("opening lock file {}", path.display()))?;
        Self::lock(file, path, op)
    }

    fn lock(file: fs::File, path: &Path, op: libc::c_int) -> Result<Option<FileLock>> {
        use std::os::fd::AsRawFd;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
                return Ok(Some(FileLock(file)));
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => return Ok(None),
                // POSIX also allows EACCES for a lock held elsewhere.
                Some(libc::EACCES) if op & libc::LOCK_NB != 0 => return Ok(None),
                _ => return Err(err).with_context(|| format!("locking {}", path.display())),
            }
        }
    }

    /// Wait for an exclusive lock.
    pub fn exclusive(path: &Path) -> Result<FileLock> {
        Ok(Self::take(path, libc::LOCK_EX)?.expect("blocking flock"))
    }

    /// Wait for a shared lock.
    pub fn shared(path: &Path) -> Result<FileLock> {
        Ok(Self::take(path, libc::LOCK_SH)?.expect("blocking flock"))
    }

    /// An exclusive lock, or None if someone else holds the file locked.
    pub fn try_exclusive(path: &Path) -> Result<Option<FileLock>> {
        Self::take(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// `try_exclusive` on a lock file that must already exist: never creates
    /// one (in a directory another process may be deleting).
    pub fn try_exclusive_existing(path: &Path) -> Result<TryLock> {
        match Self::open(path, false) {
            Ok(file) => Ok(
                match Self::lock(file, path, libc::LOCK_EX | libc::LOCK_NB)? {
                    Some(lock) => TryLock::Locked(lock),
                    None => TryLock::Busy,
                },
            ),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(TryLock::Missing),
            Err(err) => Err(err).with_context(|| format!("opening lock file {}", path.display())),
        }
    }

    pub fn file(&self) -> &fs::File {
        &self.0
    }

    /// Wrap a descriptor that already holds the lock (inherited from the
    /// process that took it).
    pub fn from_file(file: fs::File) -> FileLock {
        FileLock(file)
    }
}

/// What `FileLock::try_exclusive_existing` found.
pub enum TryLock {
    Locked(FileLock),
    /// Someone else holds it.
    Busy,
    /// No lock file: nobody has used it (or it is being deleted).
    Missing,
}

// ---------------------------------------------------------------- disks

/// Image disks are qcow2 files sized like this; they only grow as written.
pub const IMAGE_DISK_SIZE: u64 = 64 << 30;

pub fn image_disk_path(store: &Store, image_digest: &str) -> Result<PathBuf> {
    Ok(store.image_dir(image_digest)?.join("linux.qcow2"))
}

/// Write an empty qcow2 (version 3, 64 KiB clusters) of `size` bytes,
/// optionally backed by another qcow2 image. Equivalent to
/// `qemu-img create -f qcow2 [-b backing -F qcow2] path size`, without
/// needing qemu-img.
pub fn create_qcow2(path: &Path, size: u64, backing: Option<&Path>) -> Result<()> {
    let bytes = qcow2_bytes(size, backing)?;
    let mut file =
        fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(())
}

const QCOW2_CLUSTER_BITS: u32 = 16;
const QCOW2_CLUSTER: usize = 1 << QCOW2_CLUSTER_BITS;

fn qcow2_bytes(size: u64, backing: Option<&Path>) -> Result<Vec<u8>> {
    // Layout: cluster 0 header, 1 refcount table, 2 refcount block, 3.. L1 table.
    let l2_entries = (QCOW2_CLUSTER / 8) as u64;
    let bytes_per_l1 = l2_entries * QCOW2_CLUSTER as u64;
    let l1_size = size.div_ceil(bytes_per_l1);
    let l1_clusters = ((l1_size * 8) as usize).div_ceil(QCOW2_CLUSTER).max(1);
    let total_clusters = 3 + l1_clusters;
    if total_clusters > QCOW2_CLUSTER / 2 {
        bail!("qcow2 disk too large: {size} bytes");
    }
    let mut out = vec![0u8; total_clusters * QCOW2_CLUSTER];
    let be32 =
        |out: &mut Vec<u8>, at: usize, v: u32| out[at..at + 4].copy_from_slice(&v.to_be_bytes());
    let be64 =
        |out: &mut Vec<u8>, at: usize, v: u64| out[at..at + 8].copy_from_slice(&v.to_be_bytes());

    out[0..4].copy_from_slice(b"QFI\xfb");
    be32(&mut out, 4, 3); // version
    be32(&mut out, 20, QCOW2_CLUSTER_BITS);
    be64(&mut out, 24, size);
    be32(&mut out, 36, l1_size as u32);
    be64(&mut out, 40, 3 * QCOW2_CLUSTER as u64); // l1_table_offset
    be64(&mut out, 48, QCOW2_CLUSTER as u64); // refcount_table_offset
    be32(&mut out, 56, 1); // refcount_table_clusters
    be32(&mut out, 96, 4); // refcount_order: 16-bit refcounts
    be32(&mut out, 100, 104); // header_length

    let mut at = 104;
    if backing.is_some() {
        // Backing format extension: "qcow2".
        be32(&mut out, at, 0xE279_2ACA);
        be32(&mut out, at + 4, 5);
        out[at + 8..at + 13].copy_from_slice(b"qcow2");
        at += 16;
    }
    at += 8; // end-of-extensions marker (zeros)
    if let Some(backing) = backing {
        let name = backing.as_os_str().as_encoded_bytes();
        if at + name.len() > QCOW2_CLUSTER {
            bail!("backing file path too long: {}", backing.display());
        }
        out[at..at + name.len()].copy_from_slice(name);
        be64(&mut out, 8, at as u64);
        be32(&mut out, 16, name.len() as u32);
    }

    // Refcount table -> refcount block at cluster 2; every metadata cluster
    // is in use once.
    be64(&mut out, QCOW2_CLUSTER, 2 * QCOW2_CLUSTER as u64);
    for cluster in 0..total_clusters {
        let at = 2 * QCOW2_CLUSTER + cluster * 2;
        out[at..at + 2].copy_from_slice(&1u16.to_be_bytes());
    }
    Ok(out)
}

/// `/dev/vd*` name of the n-th virtio disk (0 = vda, 26 = vdaa).
pub fn dev_name(index: usize) -> String {
    let mut letters = Vec::new();
    let mut i = index;
    loop {
        letters.push(b'a' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    letters.reverse();
    format!("vd{}", String::from_utf8(letters).unwrap())
}

/// The raw config block for `/dev/vdb`: "KIRECFG1", LE u32 length, JSON,
/// zero padding to a multiple of 512.
pub fn config_block(config: &serde_json::Value) -> Vec<u8> {
    let json = serde_json::to_vec(config).expect("serializing VM config");
    let mut out = Vec::with_capacity(json.len() + 512);
    out.extend_from_slice(b"KIRECFG1");
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

// ---------------------------------------------------------------- options

/// A `-p` mapping.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PortMap {
    pub proto: String,
    #[serde(default)]
    pub host_ip: String,
    pub host_port: u16,
    pub container_port: u16,
}

/// Parse `[IP:]HOST:CONTAINER[/tcp|/udp]`.
pub fn parse_publish(value: &str) -> Result<PortMap> {
    let (ports, proto) = match value.rsplit_once('/') {
        Some((ports, proto)) => (ports, proto.to_ascii_lowercase()),
        None => (value, "tcp".to_string()),
    };
    if proto != "tcp" && proto != "udp" {
        bail!("unsupported protocol in -p {value}: use tcp or udp");
    }
    let parts: Vec<&str> = ports.split(':').collect();
    let (host_ip, host, container) = match parts.as_slice() {
        [host, container] => ("", *host, *container),
        [ip, host, container] => (*ip, *host, *container),
        _ => bail!("-p must be [IP:]HOST:CONTAINER[/tcp|udp]: {value}"),
    };
    // The IP ends up inside QEMU's -netdev option string: anything but an
    // address (a comma) would add options.
    if !host_ip.is_empty() && host_ip.parse::<std::net::Ipv4Addr>().is_err() {
        bail!("invalid host IP {host_ip:?} in -p {value}: use an IPv4 address");
    }
    let port = |text: &str| -> Result<u16> {
        match text.parse::<u16>() {
            Ok(port) if port > 0 => Ok(port),
            _ => bail!("invalid port {text:?} in -p {value}"),
        }
    };
    Ok(PortMap {
        proto,
        host_ip: host_ip.to_string(),
        host_port: port(host)?,
        container_port: port(container)?,
    })
}

/// Parse `--memory`: a number with an optional b/k/m/g suffix (docker
/// style; a bare number is bytes). Returns MiB.
pub fn parse_memory(value: &str) -> Result<u32> {
    let mut text = value.trim().to_ascii_lowercase();
    if text.ends_with("kb") || text.ends_with("mb") || text.ends_with("gb") {
        text.pop();
    }
    let unit: u64 = match text.chars().last() {
        Some('k') => 1 << 10,
        Some('m') => 1 << 20,
        Some('g') => 1 << 30,
        Some('b') => 1,
        _ => 0,
    };
    let (number, unit) = if unit == 0 {
        (text.as_str(), 1)
    } else {
        (&text[..text.len() - 1], unit)
    };
    let number: u64 = number
        .parse()
        .with_context(|| format!("invalid --memory {value}: use e.g. 512m or 2g"))?;
    let mib = number.saturating_mul(unit) >> 20;
    if mib < 128 {
        bail!("--memory {value} is too small; Linux VMs need at least 128m");
    }
    u32::try_from(mib).context("--memory is too large")
}

/// Options from `run`/`create` that only Linux containers use (-i/-t are
/// accepted, and ignored, for Haiku images too).
#[derive(Clone, Debug, Default)]
pub struct VmOptions {
    pub interactive: bool,
    pub tty: bool,
    pub publish: Vec<String>,
    pub network: Option<String>,
    pub memory: Option<String>,
    pub cpus: Option<u32>,
}

impl VmOptions {
    /// The Linux-only flags that were given, for the error on Haiku images.
    pub fn linux_only_flags(&self) -> Vec<&'static str> {
        let mut flags = Vec::new();
        if !self.publish.is_empty() {
            flags.push("-p");
        }
        if self.network.is_some() {
            flags.push("--network");
        }
        if self.memory.is_some() {
            flags.push("--memory");
        }
        if self.cpus.is_some() {
            flags.push("--cpus");
        }
        flags
    }
}

/// The VM part of a Linux container's configuration, kept in config.json
/// under "kire.vm".
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct VmSettings {
    pub memory_mb: u32,
    pub cpus: u32,
    /// "user" or "none".
    pub network: String,
    #[serde(default)]
    pub ports: Vec<PortMap>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub interactive: bool,
    /// OCI user string, resolved by the guest.
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub hostname: String,
}

// ---------------------------------------------------------------- QEMU argv

#[derive(Clone, Debug)]
pub struct Drive {
    pub path: PathBuf,
    /// "qcow2" or "raw".
    pub format: &'static str,
    pub readonly: bool,
}

/// A host folder QEMU exports over virtio-9p.
#[derive(Clone, Debug)]
pub struct Share {
    /// The guest mounts it by this tag.
    pub tag: String,
    pub path: PathBuf,
    pub readonly: bool,
}

/// Everything needed to build a QEMU command line.
#[derive(Clone, Debug)]
pub struct VmSpec {
    pub arch: Arch,
    pub accel: Accel,
    pub memory_mb: u32,
    pub cpus: u32,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    /// vda, vdb, vdc… in order.
    pub drives: Vec<Drive>,
    pub shares: Vec<Share>,
    /// Directory holding ctl.sock, stdout.sock, stderr.sock, stdin.sock
    /// (kire listens; QEMU connects).
    pub sock_dir: PathBuf,
    pub console_log: PathBuf,
    /// None: --network none.
    pub ports: Option<Vec<PortMap>>,
    /// Kernel console also on a serial port, to QEMU's stdout.
    pub debug: bool,
}

pub const CHANNELS: [&str; 4] = ["ctl", "stdout", "stderr", "stdin"];

/// First PCI slot used for disks: disk n sits at slot DISK_SLOT + n/8,
/// function n%8, so the guest probes (and names) them in order.
const DISK_SLOT: usize = 8;
const LAST_SLOT: usize = 0x1e;
pub const MAX_DRIVES: usize = (LAST_SLOT - DISK_SLOT + 1) * 8;
/// 9p shares sit in the free slots 5-7, eight functions each.
const SHARE_SLOT: usize = 5;
pub const MAX_SHARES: usize = (DISK_SLOT - SHARE_SLOT) * 8;

pub fn qemu_args(spec: &VmSpec) -> Result<Vec<String>> {
    if spec.drives.len() > MAX_DRIVES {
        bail!(
            "too many disks for one VM ({} > {MAX_DRIVES})",
            spec.drives.len()
        );
    }
    if spec.shares.len() > MAX_SHARES {
        bail!(
            "too many volumes for one VM ({} > {MAX_SHARES})",
            spec.shares.len()
        );
    }
    let mut args: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(|s| s.to_string()));
    push(&[
        "-nodefaults",
        "-no-user-config",
        "-display",
        "none",
        "-no-reboot",
    ]);
    let machine = match spec.arch {
        Arch::X86_64 => "q35",
        Arch::Aarch64 => "virt",
    };
    let cpu = if spec.accel == Accel::Kvm {
        "host"
    } else {
        "max"
    };
    push(&[
        "-machine",
        machine,
        "-accel",
        spec.accel.name(),
        "-cpu",
        cpu,
    ]);
    push(&[
        "-m",
        &format!("{}M", spec.memory_mb),
        "-smp",
        &spec.cpus.to_string(),
    ]);
    push(&[
        "-kernel",
        &path_arg(&spec.kernel),
        "-initrd",
        &path_arg(&spec.initramfs),
    ]);
    let mut append = String::from("console=hvc0 quiet panic=-1 rdinit=/init");
    if spec.debug {
        append = match spec.arch {
            Arch::X86_64 => "console=ttyS0 ".to_string() + &append,
            Arch::Aarch64 => "console=ttyAMA0 ".to_string() + &append,
        };
        push(&["-serial", "stdio"]);
    } else {
        push(&["-serial", "none"]);
    }
    push(&["-monitor", "none", "-append", &append]);

    for (index, drive) in spec.drives.iter().enumerate() {
        let id = dev_name(index);
        let mut opts = format!(
            "if=none,id={id},file={},format={},file.locking=off",
            drive_path(&drive.path),
            drive.format
        );
        if drive.readonly {
            opts.push_str(",readonly=on");
        }
        let slot = DISK_SLOT + index / 8;
        let function = index % 8;
        let mut device = format!("virtio-blk-pci,drive={id},addr={slot:#04x}.{function}");
        if function == 0 {
            device.push_str(",multifunction=on");
        }
        push(&["-drive", &opts, "-device", &device]);
    }

    // security_model=none: QEMU makes files as the user running it, with the
    // modes the guest asks for, and ignores ownership changes (see the
    // design doc, "Volumes").
    for (index, share) in spec.shares.iter().enumerate() {
        let mut fsdev = format!(
            "local,id=fs{index},path={},security_model=none,multidevs=remap",
            drive_path(&share.path)
        );
        if share.readonly {
            fsdev.push_str(",readonly=on");
        }
        let slot = SHARE_SLOT + index / 8;
        let function = index % 8;
        let mut device = format!(
            "virtio-9p-pci,fsdev=fs{index},mount_tag={},addr={slot:#04x}.{function}",
            share.tag
        );
        if function == 0 {
            device.push_str(",multifunction=on");
        }
        push(&["-fsdev", &fsdev, "-device", &device]);
    }

    push(&["-device", "virtio-serial-pci,id=vser0,addr=0x02"]);
    for name in CHANNELS {
        let path = spec.sock_dir.join(format!("{name}.sock"));
        push(&[
            "-chardev",
            &format!("socket,id=ch_{name},path={}", drive_path(&path)),
            "-device",
            &format!("virtserialport,bus=vser0.0,chardev=ch_{name},name=kire.{name}"),
        ]);
    }
    push(&[
        "-chardev",
        &format!(
            "file,id=con,path={},append=on",
            drive_path(&spec.console_log)
        ),
        "-device",
        "virtconsole,bus=vser0.0,chardev=con",
    ]);

    if let Some(ports) = &spec.ports {
        let mut netdev = String::from("user,id=n0");
        for port in ports {
            netdev.push_str(&format!(
                ",hostfwd={}:{}:{}-:{}",
                port.proto, port.host_ip, port.host_port, port.container_port
            ));
        }
        push(&[
            "-netdev",
            &netdev,
            "-device",
            "virtio-net-pci,netdev=n0,addr=0x03",
        ]);
    }
    push(&["-device", "virtio-rng-pci,addr=0x04"]);
    Ok(args)
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// A path inside a QEMU option string: commas must be doubled.
fn drive_path(path: &Path) -> String {
    path.to_string_lossy().replace(',', ",,")
}

#[cfg(test)]
mod tests {
    #[test]
    fn nvmm_only_on_fixed_renku_kernels() {
        assert!(super::nvmm_safe(
            "hrev60072+4685 Dec 27 2026 10:00:00 x86_64"
        ));
        assert!(super::nvmm_safe("hrev60072+4328"));
        assert!(super::nvmm_safe("hrev60073+1"));
        assert!(!super::nvmm_safe("hrev60072+4327"));
        assert!(!super::nvmm_safe("hrev60072+3340 Dec 18 2026"));
        assert!(!super::nvmm_safe("hrev58890 Oct 1 2025"));
        assert!(!super::nvmm_safe(""));
    }

    use super::*;

    #[test]
    fn config_block_layout() {
        let block = config_block(&serde_json::json!({"mode": "run"}));
        assert_eq!(&block[..8], b"KIRECFG1");
        let len = u32::from_le_bytes(block[8..12].try_into().unwrap()) as usize;
        assert_eq!(&block[12..12 + len], br#"{"mode":"run"}"#);
        assert_eq!(block.len(), 512);
        assert!(block[12 + len..].iter().all(|b| *b == 0));
        let big = config_block(&serde_json::json!({"x": "y".repeat(600)}));
        assert_eq!(big.len(), 1024);
    }

    #[test]
    fn dev_names() {
        assert_eq!(dev_name(0), "vda");
        assert_eq!(dev_name(2), "vdc");
        assert_eq!(dev_name(25), "vdz");
        assert_eq!(dev_name(26), "vdaa");
        assert_eq!(dev_name(27), "vdab");
        assert_eq!(dev_name(52), "vdba");
    }

    #[test]
    fn qcow2_header() {
        let bytes = qcow2_bytes(IMAGE_DISK_SIZE, None).unwrap();
        assert_eq!(&bytes[..4], b"QFI\xfb");
        assert_eq!(bytes.len(), 4 * 65536);
        assert_eq!(
            u64::from_be_bytes(bytes[24..32].try_into().unwrap()),
            64 << 30
        );
        assert_eq!(u32::from_be_bytes(bytes[36..40].try_into().unwrap()), 128);
        assert_eq!(u64::from_be_bytes(bytes[8..16].try_into().unwrap()), 0);
        // refcounts of the 4 metadata clusters
        assert_eq!(
            &bytes[2 * 65536..2 * 65536 + 10],
            &[0, 1, 0, 1, 0, 1, 0, 1, 0, 0]
        );

        let backed = qcow2_bytes(1 << 30, Some(Path::new("/a/linux.qcow2"))).unwrap();
        let off = u64::from_be_bytes(backed[8..16].try_into().unwrap()) as usize;
        let len = u32::from_be_bytes(backed[16..20].try_into().unwrap()) as usize;
        assert_eq!(&backed[off..off + len], b"/a/linux.qcow2");
        assert_eq!(&backed[104..108], &0xE279_2ACAu32.to_be_bytes());
        assert_eq!(&backed[112..117], b"qcow2");
    }

    #[test]
    fn publish_parsing() {
        assert_eq!(
            parse_publish("8080:80").unwrap(),
            PortMap {
                proto: "tcp".into(),
                host_ip: "".into(),
                host_port: 8080,
                container_port: 80
            }
        );
        let udp = parse_publish("127.0.0.1:53:53/udp").unwrap();
        assert_eq!(
            (udp.proto.as_str(), udp.host_ip.as_str()),
            ("udp", "127.0.0.1")
        );
        assert!(parse_publish("80").is_err());
        assert!(parse_publish("0:80").is_err());
        assert!(parse_publish("1:2/sctp").is_err());
        assert!(parse_publish("127.0.0.1,tftp=/:8080:80").is_err());
        assert!(parse_publish("localhost:8080:80").is_err());
        assert!(parse_publish("0.0.0.0:8080:80").is_ok());
    }

    #[test]
    fn kit_url_override() {
        let default = kit_url(Arch::X86_64);
        assert!(default.starts_with(VMKIT_URL_BASE), "{default}");
        assert!(default.ends_with(&format!(
            "/vmkit-{VMKIT_VERSION}/kire-vmkit-{VMKIT_VERSION}-x86_64.tar.gz"
        )));
        std::env::set_var("KIRE_VMKIT_URL", "https://example.org/kits/");
        let mirrored = kit_url(Arch::Aarch64);
        std::env::remove_var("KIRE_VMKIT_URL");
        assert_eq!(
            mirrored,
            format!("https://example.org/kits/vmkit-{VMKIT_VERSION}/kire-vmkit-{VMKIT_VERSION}-aarch64.tar.gz")
        );
    }

    #[test]
    fn file_lock_excludes_and_frees_on_drop() {
        let path = std::env::temp_dir().join(format!("kire-lock-{}", util::random_hex(4)));
        let held = FileLock::try_exclusive(&path).unwrap().expect("free lock");
        assert!(FileLock::try_exclusive(&path).unwrap().is_none());
        drop(held);
        let shared = FileLock::shared(&path).unwrap();
        assert!(FileLock::try_exclusive(&path).unwrap().is_none());
        let other = FileLock::shared(&path).unwrap();
        drop((shared, other));
        assert!(FileLock::try_exclusive(&path).unwrap().is_some());
        let held = FileLock::try_exclusive(&path).unwrap().unwrap();
        assert!(matches!(
            FileLock::try_exclusive_existing(&path).unwrap(),
            TryLock::Busy
        ));
        drop(held);
        assert!(matches!(
            FileLock::try_exclusive_existing(&path).unwrap(),
            TryLock::Locked(_)
        ));
        let _ = fs::remove_file(&path);
        assert!(matches!(
            FileLock::try_exclusive_existing(&path).unwrap(),
            TryLock::Missing
        ));
        assert!(!path.exists(), "must not create the lock file");
    }

    /// The kit this kire pins must be the one vm/ builds: bump VMKIT_VERSION
    /// and the checksums when vm/VERSION changes and its release is out.
    #[test]
    fn pinned_kit_version_matches_vm_version() {
        assert_eq!(
            VMKIT_VERSION.to_string(),
            include_str!("../vm/VERSION").trim()
        );
    }

    #[test]
    fn memory_parsing() {
        assert_eq!(parse_memory("512m").unwrap(), 512);
        assert_eq!(parse_memory("2g").unwrap(), 2048);
        assert_eq!(parse_memory("1GB").unwrap(), 1024);
        assert_eq!(parse_memory("268435456").unwrap(), 256);
        assert!(parse_memory("64m").is_err());
        assert!(parse_memory("lots").is_err());
    }

    #[test]
    fn qemu_command_line() {
        let spec = VmSpec {
            arch: Arch::X86_64,
            accel: Accel::Nvmm,
            memory_mb: 512,
            cpus: 2,
            kernel: "/k/kernel".into(),
            initramfs: "/k/initramfs.gz".into(),
            drives: vec![
                Drive {
                    path: "/c/disk.qcow2".into(),
                    format: "qcow2",
                    readonly: false,
                },
                Drive {
                    path: "/c/config,raw".into(),
                    format: "raw",
                    readonly: true,
                },
            ],
            shares: vec![
                Share {
                    tag: "kirevol0".into(),
                    path: "/h/src,x".into(),
                    readonly: false,
                },
                Share {
                    tag: "kirevol1".into(),
                    path: "/h/ro".into(),
                    readonly: true,
                },
            ],
            sock_dir: "/r".into(),
            console_log: "/c/vm.log".into(),
            ports: Some(vec![parse_publish("8080:80").unwrap()]),
            debug: false,
        };
        let args = qemu_args(&spec).unwrap().join(" ");
        assert!(args.contains("-machine q35 -accel nvmm -cpu max"), "{args}");
        assert!(args.contains("-m 512M -smp 2"));
        assert!(
            args.contains(
                "-drive if=none,id=vda,file=/c/disk.qcow2,format=qcow2,file.locking=off \
             -device virtio-blk-pci,drive=vda,addr=0x08.0,multifunction=on"
            ),
            "{args}"
        );
        assert!(args.contains(
            "-drive if=none,id=vdb,file=/c/config,,raw,format=raw,file.locking=off,readonly=on \
             -device virtio-blk-pci,drive=vdb,addr=0x08.1"
        ), "{args}");
        assert!(
            args.contains(
                "-fsdev local,id=fs0,path=/h/src,,x,security_model=none,multidevs=remap \
             -device virtio-9p-pci,fsdev=fs0,mount_tag=kirevol0,addr=0x05.0,multifunction=on"
            ),
            "{args}"
        );
        assert!(
            args.contains(
                "-fsdev local,id=fs1,path=/h/ro,security_model=none,multidevs=remap,readonly=on \
             -device virtio-9p-pci,fsdev=fs1,mount_tag=kirevol1,addr=0x05.1 "
            ),
            "{args}"
        );
        assert!(args.contains("socket,id=ch_ctl,path=/r/ctl.sock"));
        assert!(args.contains("name=kire.stdin"));
        assert!(args.contains("-netdev user,id=n0,hostfwd=tcp::8080-:80"));
        assert!(args.contains("console=hvc0 quiet panic=-1 rdinit=/init"));

        let mut none = spec.clone();
        none.ports = None;
        none.arch = Arch::Aarch64;
        none.accel = Accel::Tcg;
        let args = qemu_args(&none).unwrap().join(" ");
        assert!(args.contains("-machine virt -accel tcg -cpu max"));
        assert!(!args.contains("netdev"));

        let mut many = spec.clone();
        many.shares = vec![spec.shares[0].clone(); MAX_SHARES + 1];
        assert!(qemu_args(&many).is_err());
        many.shares.pop();
        let args = qemu_args(&many).unwrap().join(" ");
        assert!(args.contains("mount_tag=kirevol0,addr=0x07.7"), "{args}");
    }

    #[test]
    fn ninep_detection() {
        assert!(lists_9p(
            "name \"virtio-9p-device\", bus virtio-bus\n\
             name \"virtio-9p-pci\", bus PCI, alias \"virtio-9p\"\n"
        ));
        assert!(!lists_9p(
            "name \"virtio-9p-device\", bus virtio-bus\nname \"virtio-blk-pci\"\n"
        ));
        assert!(!lists_9p(""));
        assert!(kit_has_9p("dev"));
        assert!(kit_has_9p("3"));
        assert!(!kit_has_9p("2"));
        for off in ["0", "false", "FALSE", "No", "off", " Off "] {
            assert!(is_off(off), "{off}");
        }
        for on in ["1", "yes", "on", "", "offf"] {
            assert!(!is_off(on), "{on}");
        }
        // A QEMU that can't run has no 9p.
        assert!(!qemu_has_9p(Path::new("/nonexistent/qemu-system-x86_64")));
    }

    #[test]
    fn linux_arch_selection() {
        let mut config = ImageConfig {
            os: "linux".into(),
            architecture: Arch::host().unwrap().oci_name().into(),
            ..ImageConfig::default()
        };
        assert!(is_linux_image(&config));
        assert_eq!(linux_image_arch(&config).unwrap(), Arch::host().unwrap());
        config.architecture = "s390x".into();
        assert!(linux_image_arch(&config).is_err());
        config.os = "haiku".into();
        assert!(!is_linux_image(&config));
    }
}
