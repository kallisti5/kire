use anyhow::{bail, Context, Result};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::util;

/// Devices that are safe and generally useful inside a container. Everything
/// else in the host's `/dev` (disks, graphics, input, USB, ...) is hidden when
/// bindfs supports filtering.
pub const DEFAULT_DEV_INCLUDE: &str =
    "null,zero,full,random,urandom,tty,ptmx,pt,tt,console,dprintf";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DevFilterMode {
    Auto,
    On,
    Off,
}

fn dev_filter_mode() -> DevFilterMode {
    let Some(value) = std::env::var("KIRE_DEV_FILTER").ok() else {
        return DevFilterMode::Auto;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" | "required" => DevFilterMode::On,
        "off" | "0" | "false" | "no" | "disabled" => DevFilterMode::Off,
        _ => DevFilterMode::Auto,
    }
}

fn normalize_patterns(value: &str) -> String {
    value
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn dev_include() -> String {
    let include = std::env::var("KIRE_DEV_INCLUDE")
        .ok()
        .map(|value| normalize_patterns(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_DEV_INCLUDE.to_string());
    with_null_device(include)
}

/// /dev/null is required by many programs, so keep it even when the user
/// customizes the allowlist.
fn with_null_device(include: String) -> String {
    if include.is_empty() {
        "null".to_string()
    } else if include.split(',').any(|pattern| pattern.trim() == "null") {
        include
    } else {
        format!("null,{include}")
    }
}

fn dev_exclude() -> Option<String> {
    std::env::var("KIRE_DEV_EXCLUDE")
        .ok()
        .map(|value| normalize_patterns(&value))
        .filter(|value| !value.is_empty())
}

/// Returns whether kire would use a filtered `/dev` mount right now.
pub fn dev_filter_enabled(tmp_dir: &Path) -> bool {
    dev_filter_mode() != DevFilterMode::Off && bindfs_filter_supported(tmp_dir)
}

/// Detects whether the installed bindfs add-on understands the `include` and
/// `exclude` mount parameters.
///
/// The reliable check is a short mount probe: mount a temporary directory with
/// `include=visible` and verify that a sibling file stays hidden. If that is
/// not possible (for example when `kire info` is run as a non-root user), fall
/// back to scanning the bindfs add-on for the parameter strings.
pub fn bindfs_filter_supported(tmp_dir: &Path) -> bool {
    static SUPPORT: OnceLock<bool> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        let started = std::time::Instant::now();
        let supported = match probe_bindfs_filter(tmp_dir) {
            Some(supported) => supported,
            None => bindfs_module_has_filter_strings(),
        };
        util::debug(format!(
            "bindfs filter support: {} ({} ms)",
            if supported { "available" } else { "unavailable" },
            started.elapsed().as_millis()
        ));
        supported
    })
}

fn probe_bindfs_filter(tmp_dir: &Path) -> Option<bool> {
    if unsafe { libc::geteuid() } != 0 || !Path::new("/boot/system/bin/mount").is_file() {
        return None;
    }

    let base = tmp_dir.join(format!("bindfs-probe-{}", util::random_hex(6)));
    let source = base.join("source");
    let target = base.join("target");
    fs::create_dir_all(&source).ok()?;
    fs::create_dir_all(&target).ok()?;
    fs::write(source.join("visible"), b"").ok()?;
    fs::write(source.join("hidden"), b"").ok()?;
    fs::write(source.join("excluded"), b"").ok()?;

    struct Cleanup {
        target: PathBuf,
        base: PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = unmount_path(&self.target);
            let _ = fs::remove_dir_all(&self.base);
        }
    }
    let _cleanup = Cleanup {
        target: target.clone(),
        base: base.clone(),
    };

    // Probe both parameters at once: `excluded` is in the include list but
    // must be removed by the exclude list, while `hidden` is not included.
    if mount_bind_filtered(
        &source,
        &target,
        true,
        Some("visible,excluded"),
        Some("excluded"),
    )
    .is_err()
    {
        return None;
    }

    Some(
        target.join("visible").exists()
            && !target.join("hidden").exists()
            && !target.join("excluded").exists(),
    )
}

fn bindfs_module_has_filter_strings() -> bool {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("KIRE_BINDFS_MODULE") {
        candidates.push(PathBuf::from(path));
    }
    candidates.extend([
        PathBuf::from("/boot/system/add-ons/kernel/file_systems/bindfs"),
        PathBuf::from("/boot/system/non-packaged/add-ons/kernel/file_systems/bindfs"),
        PathBuf::from("/boot/home/config/non-packaged/add-ons/kernel/file_systems/bindfs"),
    ]);

    for path in candidates {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if bytes_contain(&bytes, b"include\0") && bytes_contain(&bytes, b"exclude\0") {
            return true;
        }
    }
    false
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

pub const DEFAULT_PACKAGE_PATTERNS: &[&str] = &[
    "haiku-r1*",
    "haiku_datatranslators-*",
    "bash-*",
    "coreutils-*",
    "gcc_syslibs-*",
    "ncurses6-*",
    "readline-*",
    "gettext_libintl-*",
    "libiconv-*",
    "tar-*",
    "gzip-*",
    "bzip2-*",
    "xz_utils-*",
    "zstd-*",
    "zlib-*",
    "brotli-*",
    "nghttp2-*",
    "libidn2-*",
    "libunistring-*",
    "libpcre2-*",
    "curl-*",
    "ca_root_certificates-*",
    "openssl3-*",
    "findutils-*",
    "grep-*",
    "sed-*",
    "gawk-*",
    "diffutils-*",
    "which-*",
    "less-*",
];

#[derive(Clone, Debug)]
pub struct BootstrapOptions {
    pub package_dir: PathBuf,
    pub extra_patterns: Vec<String>,
    pub verbose: bool,
}

pub fn bootstrap(dest: &Path, options: &BootstrapOptions) -> Result<Vec<String>> {
    if dest.exists() {
        fs::remove_dir_all(dest)
            .with_context(|| format!("removing old bootstrap rootfs {}", dest.display()))?;
    }
    fs::create_dir_all(dest)?;

    let mut patterns: Vec<String> = DEFAULT_PACKAGE_PATTERNS
        .iter()
        .map(|s| s.to_string())
        .collect();
    patterns.extend(options.extra_patterns.iter().cloned());

    let mut package_files: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(&options.package_dir).with_context(|| {
        format!(
            "reading package directory {}",
            options.package_dir.display()
        )
    })? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".hpkg") {
            continue;
        }
        if patterns
            .iter()
            .any(|pattern| glob_match(pattern, name.trim_end_matches(".hpkg")))
        {
            package_files.push(entry.path());
        }
    }
    package_files.sort();

    if package_files.is_empty() {
        bail!(
            "no packages matched in {}; is this a Haiku system?",
            options.package_dir.display()
        );
    }

    let system_root = dest.join("boot/system");
    fs::create_dir_all(&system_root)?;
    let package_bin = if Path::new("/boot/system/bin/package").is_file() {
        PathBuf::from("/boot/system/bin/package")
    } else {
        PathBuf::from("package")
    };

    let mut extracted = Vec::new();
    for package in &package_files {
        if options.verbose {
            eprintln!("kire: extracting {}", package.display());
        }
        let output = Command::new(&package_bin)
            .arg("extract")
            .arg("-C")
            .arg(&system_root)
            .arg(package)
            .output()
            .with_context(|| format!("running {} extract", package_bin.display()))?;
        if !output.status.success() {
            bail!(
                "failed to extract {}: {}",
                package.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        extracted.push(
            package
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
        );
    }

    create_skeleton(dest)?;
    let copied = copy_missing_dependencies(dest)?;
    if options.verbose {
        eprintln!(
            "kire: bootstrap extracted {} packages and copied {} shared libraries",
            extracted.len(),
            copied
        );
    }
    Ok(extracted)
}

fn glob_match(pattern: &str, value: &str) -> bool {
    // The package patterns used here only need a trailing `*`.
    if let Some(prefix) = pattern.strip_suffix('*') {
        value.starts_with(prefix)
    } else {
        pattern == value
    }
}

pub fn create_skeleton(root: &Path) -> Result<()> {
    for dir in [
        "boot/home",
        "boot/system/cache/tmp",
        "boot/system/var",
        "boot/system/settings/etc",
        "boot/system/package-links",
        "dev",
    ] {
        fs::create_dir_all(root.join(dir))?;
    }
    fs::create_dir_all(root.join("boot/system/cache/tmp"))?;
    let _ = fs::set_permissions(
        root.join("boot/system/cache/tmp"),
        fs::Permissions::from_mode(0o1777),
    );

    // Absolute symlinks are safe here: the kernel resolves them inside the
    // chroot, never against the host root.
    for (target, link) in [
        ("/boot/system/bin", "bin"),
        ("/boot/system/lib", "lib"),
        ("/boot/system/settings/etc", "etc"),
        ("/boot/system", "system"),
        ("/boot/system/package-links", "packages"),
        ("/boot/system/cache/tmp", "tmp"),
        ("/boot/system/var", "var"),
        ("/boot/home", "home"),
        ("/boot", "Haiku"),
    ] {
        replace_symlink(root, link, target)?;
    }
    Ok(())
}

fn replace_symlink(root: &Path, link: &str, target: &str) -> Result<()> {
    let path = root.join(link);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            if fs::read_link(&path).ok().as_deref() == Some(Path::new(target)) {
                return Ok(());
            }
            fs::remove_file(&path)?;
        } else if meta.file_type().is_dir() {
            return Ok(());
        } else {
            fs::remove_file(&path)?;
        }
    }
    std::os::unix::fs::symlink(target, &path)
        .with_context(|| format!("creating symlink {}", path.display()))?;
    Ok(())
}

pub fn copy_tree(source: &Path, dest: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(source)
        .with_context(|| format!("stat {}", source.display()))?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        if let Ok(existing) = fs::symlink_metadata(dest) {
            if existing.file_type().is_symlink() {
                fs::remove_file(dest)?;
            } else if existing.is_dir() {
                fs::remove_dir_all(dest)?;
            } else {
                fs::remove_file(dest)?;
            }
        }
        std::os::unix::fs::symlink(&target, dest)
            .with_context(|| format!("creating symlink {}", dest.display()))?;
    } else if meta.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dest.join(entry.file_name()))?;
        }
        fs::set_permissions(dest, fs::Permissions::from_mode(meta.permissions().mode()))?;
    } else if meta.is_file() {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, dest)
            .with_context(|| format!("copying {} to {}", source.display(), dest.display()))?;
        fs::set_permissions(dest, fs::Permissions::from_mode(meta.permissions().mode()))?;
    }
    Ok(())
}

fn mount_binary() -> PathBuf {
    if Path::new("/boot/system/bin/mount").is_file() {
        PathBuf::from("/boot/system/bin/mount")
    } else {
        PathBuf::from("mount")
    }
}

fn unmount_binary() -> PathBuf {
    if Path::new("/boot/system/bin/unmount").is_file() {
        PathBuf::from("/boot/system/bin/unmount")
    } else {
        PathBuf::from("unmount")
    }
}

fn bindfs_parameters(
    source: &Path,
    include: Option<&str>,
    exclude: Option<&str>,
) -> String {
    let mut params = format!("source={}", source.display());
    if let Some(include) = include.filter(|value| !value.is_empty()) {
        params.push_str(";include=");
        params.push_str(include);
    }
    if let Some(exclude) = exclude.filter(|value| !value.is_empty()) {
        params.push_str(";exclude=");
        params.push_str(exclude);
    }
    params
}

pub fn mount_bind(source: &Path, target: &Path, readonly: bool) -> Result<()> {
    mount_bind_filtered(source, target, readonly, None, None)
}

pub fn mount_bind_filtered(
    source: &Path,
    target: &Path,
    readonly: bool,
    include: Option<&str>,
    exclude: Option<&str>,
) -> Result<()> {
    fs::create_dir_all(target)
        .with_context(|| format!("creating mount target {}", target.display()))?;
    let mount_bin = mount_binary();
    let mut cmd = Command::new(&mount_bin);
    cmd.arg("-t").arg("bindfs");
    if readonly {
        cmd.arg("-ro");
    }
    cmd.arg("-p")
        .arg(bindfs_parameters(source, include, exclude))
        .arg(target);
    let output = cmd
        .output()
        .with_context(|| format!("running {}", mount_bin.display()))?;
    if !output.status.success() {
        bail!(
            "bind mounting {} on {} failed: {}",
            source.display(),
            target.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn unmount_path(target: &Path) -> Result<()> {
    let unmount_bin = unmount_binary();
    let output = Command::new(&unmount_bin)
        .arg(target)
        .output()
        .with_context(|| format!("running {}", unmount_bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            util::debug(format!(
                "unmount {}: {}",
                target.display(),
                stderr.trim()
            ));
        }
    }
    Ok(())
}

fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let Ok(parent_metadata) = fs::metadata(parent) else {
        return false;
    };
    metadata.dev() != parent_metadata.dev()
}

pub fn mount_dev(rootfs: &Path, tmp_dir: &Path) -> Result<bool> {
    let target = rootfs.join("dev");
    if is_mount_point(&target) {
        return Ok(false);
    }
    fs::create_dir_all(&target)?;

    let mode = dev_filter_mode();
    if mode != DevFilterMode::Off && bindfs_filter_supported(tmp_dir) {
        let include = dev_include();
        let exclude = dev_exclude();
        mount_bind_filtered(
            Path::new("/dev"),
            &target,
            true,
            Some(&include),
            exclude.as_deref(),
        )
        .context("mounting filtered /dev")?;
        return Ok(true);
    }

    if mode == DevFilterMode::On {
        bail!(
            "KIRE_DEV_FILTER is enabled, but bindfs does not support \
             include/exclude filters"
        );
    }

    mount_bind(Path::new("/dev"), &target, true)?;
    Ok(true)
}

pub fn unmount_dev(rootfs: &Path) -> Result<()> {
    unmount_path(&rootfs.join("dev"))
}

fn copy_missing_dependencies(root: &Path) -> Result<usize> {
    let host_lib_dirs = [
        PathBuf::from("/boot/system/lib"),
        PathBuf::from("/boot/system/lib/x86_64"),
        PathBuf::from("/boot/system/non-packaged/lib"),
        PathBuf::from("/boot/home/config/non-packaged/lib"),
    ];
    let dest_lib = root.join("boot/system/lib");
    fs::create_dir_all(&dest_lib)?;

    let mut files = Vec::new();
    walk_files(root, &mut files)?;

    let mut queue: VecDeque<String> = VecDeque::new();
    for file in &files {
        if is_elf(file) {
            for needed in elf_needed(file).unwrap_or_default() {
                queue.push_back(needed);
            }
        }
    }

    let mut seen = HashSet::new();
    let mut copied = 0usize;
    while let Some(name) = queue.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        if dest_lib.join(&name).is_file() {
            continue;
        }
        let mut found = None;
        for dir in &host_lib_dirs {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                found = Some(candidate);
                break;
            }
        }
        let Some(source) = found else {
            continue;
        };
        let target = dest_lib.join(&name);
        fs::copy(&source, &target)
            .with_context(|| format!("copying dependency {}", source.display()))?;
        copied += 1;
        if is_elf(&target) {
            for needed in elf_needed(&target).unwrap_or_default() {
                queue.push_back(needed);
            }
        }
    }
    Ok(copied)
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            walk_files(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn is_elf(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).is_ok() && magic == [0x7f, b'E', b'L', b'F']
}

fn elf_needed(path: &Path) -> Result<Vec<String>> {
    let data = fs::read(path)?;
    if data.len() < 64 || &data[..4] != b"\x7fELF" {
        return Ok(Vec::new());
    }
    if data[4] != 2 || data[5] != 1 {
        // Only 64-bit little-endian Haiku objects are relevant.
        return Ok(Vec::new());
    }
    let read_u16 = |off: usize| -> Option<u16> {
        data.get(off..off + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        data.get(off..off + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let read_u64 = |off: usize| -> Option<u64> {
        data.get(off..off + 8).map(|b| {
            u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
        })
    };

    let Some(shoff) = read_u64(40) else {
        return Ok(Vec::new());
    };
    let Some(shentsize) = read_u16(58) else {
        return Ok(Vec::new());
    };
    let Some(shnum) = read_u16(60) else {
        return Ok(Vec::new());
    };
    let shentsize = shentsize as usize;

    let mut sections = Vec::new();
    for i in 0..shnum as usize {
        let off = shoff as usize + i * shentsize;
        let Some(sh_type) = read_u32(off + 4) else {
            break;
        };
        let Some(sh_offset) = read_u64(off + 24) else {
            break;
        };
        let Some(sh_size) = read_u64(off + 32) else {
            break;
        };
        let Some(sh_link) = read_u32(off + 40) else {
            break;
        };
        sections.push((sh_type, sh_offset as usize, sh_size as usize, sh_link as usize));
    }

    let Some((_, dynamic_offset, dynamic_size, strtab_index)) =
        sections.iter().find(|(ty, _, _, _)| *ty == 6).copied()
    else {
        return Ok(Vec::new());
    };
    let Some((_, strtab_offset, strtab_size, _)) = sections.get(strtab_index).copied() else {
        return Ok(Vec::new());
    };

    let mut needed = Vec::new();
    let mut off = dynamic_offset;
    let end = dynamic_offset.saturating_add(dynamic_size);
    while off + 16 <= end && off + 16 <= data.len() {
        let tag = i64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        let value = u64::from_le_bytes(data[off + 8..off + 16].try_into().unwrap()) as usize;
        if tag == 0 {
            break;
        }
        if tag == 1 {
            let str_off = strtab_offset.saturating_add(value);
            if str_off < strtab_offset.saturating_add(strtab_size) && str_off < data.len() {
                let rest = &data[str_off..];
                let len = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
                if let Ok(name) = std::str::from_utf8(&rest[..len]) {
                    needed.push(name.to_string());
                }
            }
        }
        off += 16;
    }
    Ok(needed)
}

/// List files below a directory, without following symlinks.
pub fn list_paths(root: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut out = BTreeSet::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let dir = root.join(&rel);
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let child = rel.join(entry.file_name());
            out.insert(child.clone());
            let meta = fs::symlink_metadata(root.join(&child))?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(child);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindfs_parameters_include_and_exclude() {
        assert_eq!(
            bindfs_parameters(Path::new("/dev"), None, None),
            "source=/dev"
        );
        assert_eq!(
            bindfs_parameters(Path::new("/dev"), Some("null,zero"), None),
            "source=/dev;include=null,zero"
        );
        assert_eq!(
            bindfs_parameters(Path::new("/dev"), Some("null"), Some("disk")),
            "source=/dev;include=null;exclude=disk"
        );
        assert_eq!(
            bindfs_parameters(Path::new("/dev"), Some(""), Some("")),
            "source=/dev"
        );
    }

    #[test]
    fn finds_filter_strings_in_module_bytes() {
        assert!(bytes_contain(b"....include\0exclude\0....", b"include\0"));
        assert!(bytes_contain(b"....include\0exclude\0....", b"exclude\0"));
        assert!(!bytes_contain(b"....include\0....", b"exclude\0"));
        assert!(!bytes_contain(b"anything", b""));
    }

    #[test]
    fn normalizes_device_pattern_lists() {
        assert_eq!(normalize_patterns("null, zero , random"), "null,zero,random");
        assert_eq!(normalize_patterns(" null ,, zero "), "null,zero");
        assert_eq!(normalize_patterns("   "), "");
    }

    #[test]
    fn custom_dev_include_always_keeps_null() {
        assert_eq!(
            with_null_device("zero,random".to_string()),
            "null,zero,random"
        );
        assert_eq!(
            with_null_device("null,zero".to_string()),
            "null,zero"
        );
        assert_eq!(with_null_device("n*".to_string()), "null,n*");
        assert_eq!(with_null_device(String::new()), "null");
    }

    #[test]
    fn default_dev_include_covers_basic_devices() {
        for name in ["null", "zero", "random", "urandom", "tty", "ptmx"] {
            assert!(
                DEFAULT_DEV_INCLUDE.split(',').any(|entry| entry == name),
                "missing default device {name}"
            );
        }
        assert!(
            !DEFAULT_DEV_INCLUDE.split(',').any(|entry| entry == "disk"),
            "disk must not be exposed by default"
        );
    }
}
