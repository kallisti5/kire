//! PID 1 plumbing: early mounts, virtio-serial ports, the config block,
//! the ctl channel, shutdown.

use crate::json::{self, obj, Value};
use crate::sys;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What went wrong, as reported in `{"t":"error"}`.
#[derive(Debug)]
pub struct Fail {
    pub kind: &'static str,
    pub msg: String,
}

impl Fail {
    pub fn other(msg: impl Into<String>) -> Fail {
        Fail {
            kind: "other",
            msg: msg.into(),
        }
    }
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::other(e.to_string())
    }
}

impl From<String> for Fail {
    fn from(msg: String) -> Fail {
        Fail::other(msg)
    }
}

pub type R<T> = Result<T, Fail>;

pub struct Ctl {
    w: Mutex<File>,
}

static CTL: OnceLock<Ctl> = OnceLock::new();

pub fn set_ctl(f: File) {
    let _ = CTL.set(Ctl { w: Mutex::new(f) });
}

/// Send one ctl message (blocks until kire is connected and reading).
pub fn send(v: &Value) {
    let mut line = v.to_json();
    line.push('\n');
    match CTL.get() {
        Some(c) => {
            let mut w = c.w.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = w.write_all(line.as_bytes()) {
                eprintln!("kire-init: ctl write: {}", e);
            }
        }
        None => eprint!("kire-init: (no ctl) {}", line),
    }
}

/// A diagnostic for vm.log (console) and kire.
pub fn log(msg: &str) {
    eprintln!("kire-init: {}", msg);
    send(&obj(&[("t", "log".into()), ("msg", msg.into())]));
}

// Linux UAPI values used by early_setup; libc does not expose all of them
// consistently across targets.
const PR_SET_DUMPABLE: libc::c_int = 4;

/// proc, sys and dev for init itself, and fds 0-2 that are open.
pub fn early_setup() {
    // Container processes are chrooted into /newroot, but /proc/1/root would
    // still lead back to init's own root unless init is not dumpable. They
    // also lack CAP_SYS_PTRACE (dropped in container::spawn).
    if unsafe {
        libc::prctl(
            PR_SET_DUMPABLE,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    } != 0
    {
        eprintln!(
            "kire-init: PR_SET_DUMPABLE: {}",
            io::Error::last_os_error()
        );
    }
    for (src, dir, fstype) in [
        ("proc", "/proc", "proc"),
        ("sysfs", "/sys", "sysfs"),
        ("devtmpfs", "/dev", "devtmpfs"),
    ] {
        let _ = fs::create_dir_all(dir);
        if let Err(e) = sys::mount(src, Path::new(dir), fstype, 0, "") {
            if e.raw_os_error() != Some(libc::EBUSY) {
                eprintln!("kire-init: {}", e);
            }
        }
    }
    for fd in 0..3 {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            let null = c"/dev/null";
            let n = unsafe { libc::open(null.as_ptr(), libc::O_RDWR) };
            if n >= 0 && n != fd {
                unsafe {
                    libc::dup2(n, fd);
                    libc::close(n);
                }
            }
        }
    }
    let _ = fs::create_dir_all("/run/kire");
}

/// The kire.* ports, all opened before init sends "ready": bytes the host
/// writes to a port the guest has not opened yet are dropped by QEMU.
pub struct Ports {
    /// ctl, for reading (writing goes through `send`).
    pub ctl: File,
    pub stdout: File,
    pub stderr: File,
    pub stdin: File,
}

pub fn open_ports() -> io::Result<Ports> {
    let ctl = find_port("kire.ctl", Duration::from_secs(10))?;
    let ports = Ports {
        ctl: ctl.try_clone()?,
        stdout: find_port("kire.stdout", Duration::from_secs(5))?,
        stderr: find_port("kire.stderr", Duration::from_secs(5))?,
        stdin: find_port("kire.stdin", Duration::from_secs(5))?,
    };
    set_ctl(ctl);
    Ok(ports)
}

/// /dev/vportNpM whose /sys/class/virtio-ports/vportNpM/name is `name`.
pub fn find_port(name: &str, wait: Duration) -> io::Result<File> {
    let start = Instant::now();
    loop {
        if let Ok(rd) = fs::read_dir("/sys/class/virtio-ports") {
            for e in rd.flatten() {
                let n = fs::read_to_string(e.path().join("name")).unwrap_or_default();
                if n.trim_end() == name {
                    let dev = Path::new("/dev").join(e.file_name());
                    return OpenOptions::new().read(true).write(true).open(&dev);
                }
            }
        }
        if start.elapsed() > wait {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("virtio port {} not found", name),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// /dev/vdb: "KIRECFG1", u32 LE length, JSON.
pub fn read_config() -> R<Value> {
    let mut f =
        File::open("/dev/vdb").map_err(|e| Fail::other(format!("config disk /dev/vdb: {}", e)))?;
    let mut head = [0u8; 12];
    f.read_exact(&mut head)?;
    if &head[..8] != b"KIRECFG1" {
        return Err(Fail::other("config disk /dev/vdb has no KIRECFG1 header"));
    }
    let len = u32::from_le_bytes(head[8..12].try_into().unwrap()) as usize;
    if len > 16 << 20 {
        return Err(Fail::other("config block too large"));
    }
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf)?;
    let text = String::from_utf8(buf).map_err(|_| Fail::other("config is not UTF-8"))?;
    json::parse(&text).map_err(Fail::other)
}

/// Bytes 1080..1082 of an ext2/3/4 filesystem are its magic 0xEF53.
pub fn has_ext4(dev: &str) -> io::Result<bool> {
    let mut f = File::open(dev)?;
    f.seek(SeekFrom::Start(1080))?;
    let mut m = [0u8; 2];
    f.read_exact(&mut m)?;
    Ok(m == [0x53, 0xEF])
}

/// A UUID as mke2fs takes it: 8-4-4-4-12 hex digits.
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Make ext4 on `dev`. With `uuid`, the filesystem UUID and the directory
/// hash seed are fixed, so the same image always gives the same filesystem
/// metadata (its checksums are seeded from the UUID).
pub fn mke2fs(dev: &str, uuid: Option<&str>) -> R<()> {
    let mut ext = "lazy_itable_init=1,lazy_journal_init=1".to_string();
    let mut cmd = std::process::Command::new("/sbin/mke2fs");
    cmd.args(["-t", "ext4", "-q", "-F", "-m", "0"]);
    if let Some(u) = uuid {
        if !is_uuid(u) {
            return Err(Fail::other(format!("bad filesystem uuid {:?}", u)));
        }
        cmd.args(["-U", u]);
        ext.push_str(",hash_seed=");
        ext.push_str(u);
    }
    let st = cmd
        .args(["-E", &ext, dev])
        .status()
        .map_err(|e| Fail::other(format!("/sbin/mke2fs: {}", e)))?;
    if !st.success() {
        return Err(Fail::other(format!("mke2fs {} failed: {}", dev, st)));
    }
    Ok(())
}

fn unescape_mount(s: &str) -> String {
    // /proc/mounts escapes space, tab, newline and backslash as \ooo.
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unmount everything mounted under `prefix` (deepest/latest first).
pub fn unmount_under(prefix: &str) {
    let text = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let points: Vec<String> = text
        .lines()
        .filter_map(|l| l.split(' ').nth(1).map(unescape_mount))
        .filter(|p| p == prefix || p.starts_with(&format!("{}/", prefix)))
        .collect();
    for p in points.iter().rev() {
        let path = Path::new(p);
        if sys::umount(path, 0).is_err() {
            let _ = sys::mount("", path, "", libc::MS_REMOUNT | libc::MS_RDONLY, "");
            if let Err(e) = sys::umount(path, libc::MNT_DETACH) {
                eprintln!("kire-init: umount {}: {}", p, e);
            }
        }
    }
}

/// Sync, unmount the container's filesystems and power off.
pub fn shutdown() -> ! {
    unsafe { libc::sync() };
    for p in ["/newroot", "/lower", "/scratch"] {
        unmount_under(p);
    }
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_POWER_OFF);
    }
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn error(f: &Fail) {
    eprintln!("kire-init: error: {}", f.msg);
    send(&obj(&[
        ("t", "error".into()),
        ("kind", f.kind.into()),
        ("msg", f.msg.clone().into()),
    ]));
}

#[cfg(test)]
mod tests {
    #[test]
    fn uuids() {
        assert!(super::is_uuid("0123abcd-4567-89ab-CDEF-0123456789ab"));
        for bad in [
            "",
            "0123abcd45678-9ab-cdef-0123456789ab",
            "-E x",
            "0123abcd-4567-89ab-cdef-0123456789a,",
        ] {
            assert!(!super::is_uuid(bad), "{}", bad);
        }
    }
}
