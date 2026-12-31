//! `run` and `build` modes: set up the container's root, start the
//! command, relay its stdio, serve ctl requests (signals, resize, exec),
//! reap everything, report the exit code.

use crate::b64;
use crate::json::{obj, Value};
use crate::layer::{self, PackOptions};
use crate::net;
use crate::sys::{self, check};
use crate::tar;
use crate::users;
use crate::vm::{self, Fail, R};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ROOT: &str = "/newroot";

// Linux UAPI values for dropping CAP_SYS_PTRACE from the bounding set.
// libc does not expose all of them consistently across targets.
const PR_CAPBSET_DROP: libc::c_int = 24;
const CAP_SYS_PTRACE: libc::c_ulong = 19;

/// How to start a process in the container.
#[derive(Clone, Debug)]
struct Spec {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    cwd: String,
    user: String,
    tty: bool,
    stdin: bool,
    rows: u16,
    cols: u16,
}

fn env_of(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for e in v.get("env").and_then(Value::as_arr).unwrap_or(&[]) {
        if let Some(pair) = e.as_arr() {
            if let (Some(k), Some(v)) = (
                pair.first().and_then(Value::as_str),
                pair.get(1).and_then(Value::as_str),
            ) {
                out.push((k.to_string(), v.to_string()));
            }
        } else if let Some((k, v)) = e.as_str().and_then(|s| s.split_once('=')) {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

impl Spec {
    fn from(v: &Value) -> Spec {
        Spec {
            argv: v.strings_of("argv"),
            env: env_of(v),
            cwd: v.str_of("cwd").to_string(),
            user: v.str_of("user").to_string(),
            tty: v.bool_of("tty"),
            stdin: v.get("stdin").and_then(Value::as_bool).unwrap_or(true),
            rows: v.i64_of("rows").unwrap_or(24) as u16,
            cols: v.i64_of("cols").unwrap_or(80) as u16,
        }
    }
}

fn set_env(env: &mut Vec<(String, String)>, k: &str, v: &str) {
    if !env.iter().any(|(x, _)| x == k) {
        env.push((k.to_string(), v.to_string()));
    }
}

struct Child {
    pid: i32,
    stdin: Option<File>,
    stdout: Option<File>,
    stderr: Option<File>,
    /// pty master (tty mode); output and input both go through it.
    master: Option<File>,
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// A pty pair from a given ptmx: (master, slave), both close-on-exec.
fn open_pty(ptmx: &Path) -> io::Result<(i32, i32)> {
    let c = sys::cpath(ptmx)?;
    let m =
        check(unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) })?;
    let unlock: libc::c_int = 0;
    let sl = check(unsafe { libc::ioctl(m, libc::TIOCSPTLCK as _, &unlock) }).and_then(|_| {
        check(unsafe {
            libc::ioctl(
                m,
                libc::TIOCGPTPEER as _,
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        })
    });
    match sl {
        Ok(sl) => Ok((m, sl)),
        Err(e) => {
            unsafe { libc::close(m) };
            Err(io::Error::new(
                e.kind(),
                format!("pty {}: {}", ptmx.display(), e),
            ))
        }
    }
}

/// Start `s` chrooted into the container. Callers that run concurrently
/// with the reaper must hold the state lock (see `reap_loop`).
fn spawn(s: &Spec, hostname: &str) -> R<Child> {
    let root = Path::new(ROOT);
    if s.argv.is_empty() {
        return Err(Fail::other("no command given"));
    }
    let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
    let group = fs::read_to_string(root.join("etc/group")).unwrap_or_default();
    let user = users::resolve(&s.user, &passwd, &group)?;
    let mut env = s.env.clone();
    set_env(
        &mut env,
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    );
    set_env(&mut env, "HOSTNAME", hostname);
    set_env(&mut env, "HOME", &user.home);
    if s.tty {
        set_env(&mut env, "TERM", "xterm");
    }
    let cwd = absolute_cwd(&s.cwd)?;
    // A missing cwd (WORKDIR) is created owned by the user it runs as, as
    // BuildKit does, so `USER x` + `WORKDIR /w` leaves /w writable by x.
    let _ = make_in(root, &cwd, true, |p, _| {
        let _ = sys::lchown(p, user.uid, user.gid);
    });

    let root_c = sys::cpath(root)?;
    let cwd_c = CString::new(cwd.clone()).map_err(|_| Fail::other("bad cwd"))?;
    let groups: Vec<libc::gid_t> = user.groups.clone();
    let (uid, gid, tty) = (user.uid, user.gid, s.tty);

    let mut cmd = Command::new(&s.argv[0]);
    cmd.args(&s.argv[1..]).env_clear().envs(env);
    let mut master = None;
    if s.tty {
        // The container's own devpts instance (init's /dev has none).
        let (m, sl) = open_pty(&root.join("dev/pts/ptmx"))?;
        let ws = winsize(s.rows, s.cols);
        unsafe { libc::ioctl(m, libc::TIOCSWINSZ as _, &ws) };
        let slave = unsafe { File::from_raw_fd(sl) };
        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        master = Some(unsafe { File::from_raw_fd(m) });
    } else {
        cmd.stdin(if s.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    }
    unsafe {
        cmd.pre_exec(move || {
            if libc::chroot(root_c.as_ptr()) != 0
                || libc::chdir(c"/".as_ptr()) != 0
                || libc::chdir(cwd_c.as_ptr()) != 0
            {
                return Err(io::Error::last_os_error());
            }
            // Init is non-dumpable; without CAP_SYS_PTRACE (and with it
            // removed from the bounding set so exec can't regain it), the
            // container cannot reach init's root through /proc/1/root.
            if libc::prctl(
                PR_CAPBSET_DROP,
                CAP_SYS_PTRACE,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::setsid();
            if tty && libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                || libc::setgid(gid) != 0
                || libc::setuid(uid) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| {
        let kind = if e.kind() == io::ErrorKind::NotFound {
            "notfound"
        } else {
            "other"
        };
        Fail {
            kind,
            msg: if kind == "notfound" {
                format!(
                    "exec: \"{}\": executable file not found in $PATH",
                    s.argv[0]
                )
            } else {
                format!("exec: \"{}\": {}", s.argv[0], e)
            },
        }
    })?;
    // The slave fds were moved into `cmd`; drop them so the master sees EOF.
    drop(cmd);
    let pid = child.id() as i32;
    Ok(Child {
        pid,
        stdin: child
            .stdin
            .take()
            .map(|p| unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(p)) }),
        stdout: child
            .stdout
            .take()
            .map(|p| unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(p)) }),
        stderr: child
            .stderr
            .take()
            .map(|p| unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(p)) }),
        master,
    })
}

fn exit_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        255
    }
}

/// The host always sends an absolute cwd (default "/"); refuse anything
/// else so `chdir` after `chroot` can never be resolved against init's
/// root instead of the container's.
fn absolute_cwd(cwd: &str) -> R<String> {
    if cwd.is_empty() {
        Ok("/".to_string())
    } else if cwd.starts_with('/') {
        Ok(cwd.to_string())
    } else {
        Err(Fail::other(format!(
            "working directory must be absolute: {cwd}"
        )))
    }
}

/// Copy `src` to `dst` until EOF (EIO from a pty master counts as EOF).
fn pump(mut src: File, dst: &mut dyn Write) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if dst.write_all(&buf[..n]).is_err() {
                    // Keep draining so the writer never blocks.
                    continue;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// Where stdin bytes go: a pipe (EOF = close) or a pty master (EOF = ^D).
enum Sink {
    Pipe(File),
    Pty(File),
}

impl Sink {
    fn file(&mut self) -> &mut File {
        match self {
            Sink::Pipe(f) | Sink::Pty(f) => f,
        }
    }
    fn eof(self) {
        if let Sink::Pty(mut f) = self {
            let _ = f.write_all(&[4]);
        }
    }
}

/// Not yet / EOF without a byte count / EOF after N bytes (stored N+2).
const EOF_NONE: u64 = 0;
const EOF_DRAIN: u64 = 1;

/// kire.stdin → the command. Reads on a port return 0 while kire is not
/// connected, so EOF only comes as {"t":"stdin_eof","bytes":N} on ctl:
/// then exactly N bytes (counted from the start) are forwarded before the
/// command's stdin is closed. Without "bytes", the port is drained until
/// it has been quiet for 100 ms.
fn stdin_relay(mut port: File, mut sink: Sink, eof: Arc<AtomicU64>) {
    let mut buf = vec![0u8; 32 * 1024];
    let mut total: u64 = 0;
    let mut last_data = Instant::now();
    // With a byte count, bytes that never come (QEMU discards what the host
    // wrote before init opened the port if the host closed its socket
    // meanwhile) must not hang the command: give up after 2 s without data.
    let done = |total: u64, quiet: bool, last: Instant| match eof.load(Ordering::SeqCst) {
        EOF_NONE => false,
        EOF_DRAIN => quiet,
        n if total >= n - 2 => true,
        n => {
            let stuck = quiet && last.elapsed() > Duration::from_secs(2);
            if stuck {
                vm::log(&format!(
                    "stdin: {} of {} bytes arrived; closing stdin",
                    total,
                    n - 2
                ));
            }
            stuck
        }
    };
    loop {
        if done(total, false, last_data) {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: port.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, 100) };
        if n > 0 && pfd.revents & libc::POLLIN != 0 {
            match port.read(&mut buf) {
                Ok(0) => {}
                Ok(n) => {
                    let _ = sink.file().write_all(&buf[..n]);
                    total += n as u64;
                    last_data = Instant::now();
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {}
            }
        }
        if done(total, true, last_data) {
            break;
        }
        if n > 0 {
            // POLLHUP: kire not connected; don't spin.
            thread::sleep(Duration::from_millis(100));
        }
    }
    sink.eof();
}

struct Exec {
    pid: i32,
    stdin: mpsc::Sender<Option<Vec<u8>>>,
    outputs: Vec<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    execs: HashMap<String, Exec>,
    stopping: bool,
}

struct Shared {
    state: Mutex<State>,
    main_pid: i32,
    master: Option<File>,
    stdin_eof: Arc<AtomicU64>,
    spec: Spec,
    hostname: String,
}

fn kill_group(pid: i32, sig: i32) {
    if unsafe { libc::kill(-pid, sig) } != 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

/// An output stream of an exec session → `exec_out` messages.
fn exec_output(id: String, fd: i32, mut src: File) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => vm::send(&obj(&[
                    ("t", "exec_out".into()),
                    ("id", id.as_str().into()),
                    ("fd", fd.into()),
                    ("data", b64::encode(&buf[..n]).into()),
                ])),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    })
}

fn start_exec(sh: &Shared, msg: &Value) {
    let id = msg.str_of("id").to_string();
    let mut spec = Spec::from(msg);
    if msg.get("env").is_none() {
        spec.env = sh.spec.env.clone();
    }
    if msg.get("user").is_none() {
        spec.user = sh.spec.user.clone();
    }
    if spec.cwd.is_empty() {
        spec.cwd = sh.spec.cwd.clone();
    }
    let mut st = sh.state.lock().unwrap();
    let res = if st.stopping {
        Err(Fail::other("container is stopping"))
    } else {
        spawn(&spec, &sh.hostname)
    };
    let child = match res {
        Ok(c) => c,
        Err(f) => {
            vm::log(&format!("exec {}: {}", id, f.msg));
            let code = if f.kind == "notfound" { 127 } else { 126 };
            vm::send(&obj(&[
                ("t", "exec_exit".into()),
                ("id", id.as_str().into()),
                ("code", code.into()),
                ("error", f.msg.into()),
                ("kind", f.kind.into()),
            ]));
            return;
        }
    };
    let (tx, rx) = mpsc::channel::<Option<Vec<u8>>>();
    let mut outputs = Vec::new();
    let sink = if let Some(m) = &child.master {
        outputs.push(exec_output(id.clone(), 1, m.try_clone().unwrap()));
        Some(Sink::Pty(m.try_clone().unwrap()))
    } else {
        outputs.push(exec_output(id.clone(), 1, child.stdout.unwrap()));
        outputs.push(exec_output(id.clone(), 2, child.stderr.unwrap()));
        child.stdin.map(Sink::Pipe)
    };
    if let Some(mut sink) = sink {
        thread::spawn(move || {
            while let Ok(Some(data)) = rx.recv() {
                let _ = sink.file().write_all(&data);
            }
            sink.eof();
        });
    }
    vm::send(&obj(&[
        ("t", "exec_started".into()),
        ("id", id.as_str().into()),
        ("pid", child.pid.into()),
    ]));
    st.execs.insert(
        id,
        Exec {
            pid: child.pid,
            stdin: tx,
            outputs,
        },
    );
}

fn handle_ctl(sh: &Shared, msg: &Value) {
    match msg.str_of("t") {
        "stdin_eof" => sh.stdin_eof.store(
            match msg.i64_of("bytes") {
                Some(n) if n >= 0 => n as u64 + 2,
                _ => EOF_DRAIN,
            },
            Ordering::SeqCst,
        ),
        "signal" => kill_group(sh.main_pid, msg.i64_of("sig").unwrap_or(15) as i32),
        "resize" => {
            if let Some(m) = &sh.master {
                let ws = winsize(
                    msg.i64_of("rows").unwrap_or(24) as u16,
                    msg.i64_of("cols").unwrap_or(80) as u16,
                );
                unsafe { libc::ioctl(m.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
            }
        }
        "exec" => start_exec(sh, msg),
        t @ ("exec_stdin" | "exec_stdin_eof" | "exec_signal" | "exec_resize") => {
            let st = sh.state.lock().unwrap();
            let Some(e) = st.execs.get(msg.str_of("id")) else {
                return;
            };
            match t {
                "exec_stdin" => match b64::decode(msg.str_of("data")) {
                    Ok(d) => {
                        let _ = e.stdin.send(Some(d));
                    }
                    Err(err) => vm::log(&format!("exec_stdin: {}", err)),
                },
                "exec_stdin_eof" => {
                    let _ = e.stdin.send(None);
                }
                "exec_signal" => kill_group(e.pid, msg.i64_of("sig").unwrap_or(15) as i32),
                _ => {}
            }
        }
        other => vm::log(&format!("unknown ctl message {:?}", other)),
    }
}

/// Lines from kire.ctl. Reads return 0 while kire is disconnected: wait.
fn ctl_reader(port: File, sh: Arc<Shared>) {
    let mut r = BufReader::new(port);
    let mut line = String::new();
    loop {
        match r.read_line(&mut line) {
            Ok(0) => thread::sleep(Duration::from_millis(50)),
            Ok(_) if line.ends_with('\n') => {
                let text = line.trim();
                if !text.is_empty() {
                    match crate::json::parse(text) {
                        Ok(v) => handle_ctl(&sh, &v),
                        Err(e) => vm::log(&format!("bad ctl message: {}", e)),
                    }
                }
                line.clear();
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                eprintln!("kire-init: ctl read: {}", e);
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Reap every child (we are PID 1: orphans come to us too) until the main
/// command exits; returns its exit code. waitid(WNOWAIT) first, then the
/// state lock, then the real wait: so a pid is never reaped while
/// `start_exec` is between fork and recording the pid (std's spawn also
/// waits on a child whose exec failed).
fn reap_loop(sh: &Shared) -> i32 {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if r != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                thread::sleep(Duration::from_millis(20));
            }
            continue;
        }
        let pid = unsafe { info.si_pid() };
        let mut st = sh.state.lock().unwrap();
        let mut status = 0;
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
            continue;
        }
        let code = exit_code(status);
        if pid == sh.main_pid {
            st.stopping = true;
            return code;
        }
        let id = st
            .execs
            .iter()
            .find(|(_, e)| e.pid == pid)
            .map(|(k, _)| k.clone());
        if let Some(id) = id {
            let e = st.execs.remove(&id).unwrap();
            thread::spawn(move || {
                for h in e.outputs {
                    let _ = h.join();
                }
                vm::send(&obj(&[
                    ("t", "exec_exit".into()),
                    ("id", id.as_str().into()),
                    ("code", code.into()),
                ]));
            });
        }
    }
}

/// Kill whatever is left and reap it.
fn kill_all() {
    unsafe { libc::kill(-1, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut status = 0;
        let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if r < 0 {
            break; // ECHILD: all gone
        }
        if r == 0 {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// `path` as the container sees it, relative to `root`: symlinks are
/// followed with `root` as `/`, so an absolute link target or `..` never
/// leaves the root (the image's `/var/run -> /run` means the container's
/// /run, not init's). Parts that do not exist are kept as given.
fn resolve_in(root: &Path, path: &str) -> io::Result<Vec<String>> {
    let mut todo: Vec<String> = path.split('/').rev().map(str::to_string).collect();
    let mut out: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                out.pop();
                continue;
            }
            _ => {}
        }
        let mut p = root.to_path_buf();
        p.extend(&out);
        p.push(&part);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                let target = fs::read_link(&p)?;
                let target = target.to_string_lossy();
                if target.starts_with('/') {
                    out.clear();
                }
                todo.extend(target.split('/').rev().map(str::to_string));
            }
            _ => out.push(part),
        }
    }
    Ok(out)
}

/// Resolve `path` inside `root` (see `resolve_in`) and create what is
/// missing of it: directories, and a file at the end unless `dir`.
/// `created(path, rel)` is called for each thing made.
fn make_in(
    root: &Path,
    path: &str,
    dir: bool,
    mut created: impl FnMut(&Path, &str),
) -> io::Result<PathBuf> {
    let parts = resolve_in(root, path)?;
    let mut p = root.to_path_buf();
    let mut rel = String::new();
    for (i, part) in parts.iter().enumerate() {
        p.push(part);
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(part);
        if fs::symlink_metadata(&p).is_err() {
            if dir || i + 1 < parts.len() {
                fs::create_dir(&p)?;
            } else {
                File::create(&p)?;
            }
            created(&p, &rel);
        }
    }
    Ok(p)
}

/// Create `rel` inside the root if it is missing, remembering what we made.
fn ensure(root: &Path, rel: &str, dir: bool, stubs: &mut HashSet<Vec<u8>>) -> io::Result<PathBuf> {
    make_in(root, rel, dir, |_, r| {
        stubs.insert(r.as_bytes().to_vec());
    })
}

fn setup_dev(dev: &Path) -> io::Result<()> {
    sys::mount(
        "tmpfs",
        dev,
        "tmpfs",
        libc::MS_NOSUID,
        "mode=755,size=65536k",
    )?;
    for (name, major, minor) in [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
    ] {
        let p = dev.join(name);
        sys::mknod(&p, libc::S_IFCHR | 0o666, major, minor)?;
        sys::chmod(&p, 0o666)?;
    }
    for (name, target) in [
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("core", "/proc/kcore"),
    ] {
        std::os::unix::fs::symlink(target, dev.join(name))?;
    }
    fs::create_dir(dev.join("pts"))?;
    fs::create_dir(dev.join("shm"))?;
    sys::mount(
        "devpts",
        &dev.join("pts"),
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        "newinstance,ptmxmode=0666,mode=0620,gid=5",
    )?;
    sys::mount(
        "shm",
        &dev.join("shm"),
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV,
        "mode=1777,size=65536k",
    )?;
    Ok(())
}

fn setup_mounts(root: &Path, stubs: &mut HashSet<Vec<u8>>) -> R<()> {
    let nosuid = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let proc_ = ensure(root, "proc", true, stubs)?;
    sys::mount("proc", &proc_, "proc", nosuid, "")?;
    let sys_ = ensure(root, "sys", true, stubs)?;
    sys::mount("sysfs", &sys_, "sysfs", nosuid | libc::MS_RDONLY, "")?;
    if let Err(e) = sys::mount("cgroup2", &sys_.join("fs/cgroup"), "cgroup2", nosuid, "") {
        eprintln!("kire-init: {}", e);
    }
    let dev = ensure(root, "dev", true, stubs)?;
    setup_dev(&dev)?;
    Ok(())
}

/// /etc/hosts, /etc/hostname, /etc/resolv.conf: written in init's own
/// /run/kire and bind-mounted, so the image's files stay untouched (and
/// never end up in a build layer).
fn setup_etc(root: &Path, cfg: &Value, hostname: &str, stubs: &mut HashSet<Vec<u8>>) -> R<()> {
    let user_net = cfg.str_of("network") != "none";
    let ip = if user_net { "10.0.2.15" } else { "127.0.1.1" };
    let hosts = format!(
        "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n{}\t{}\n",
        ip, hostname
    );
    let mut resolv = String::new();
    for d in cfg.strings_of("dns") {
        resolv.push_str(&format!("nameserver {}\n", d));
    }
    if resolv.is_empty() && user_net {
        resolv.push_str("nameserver 10.0.2.3\n");
    }
    for (name, content) in [
        ("hosts", hosts),
        ("hostname", format!("{}\n", hostname)),
        ("resolv.conf", resolv),
    ] {
        let src = Path::new("/run/kire").join(name);
        fs::write(&src, content)?;
        // A symlink (Debian's resolv.conf -> /run/...) is followed inside
        // the root and the mount goes on its target, made if missing.
        let target = ensure(root, &format!("etc/{}", name), false, stubs)?;
        sys::mount(src.to_str().unwrap(), &target, "", libc::MS_BIND, "")?;
    }
    Ok(())
}

/// 9p mount options for live volumes (see the design doc, "Volumes").
const NINEP_OPTS: &str = "trans=virtio,version=9p2000.L,msize=512000,cache=mmap,access=client";

/// Volumes, in two kinds. `"kind":"9p"`: the host folder itself, shared by
/// QEMU under mount tag `tag`, mounted at `target` (read-only if
/// `readonly`). No kind (or `"tar"`): a read-only copy, a tar on `dev`
/// unpacked into a tmpfs at `target` and mounted read-only; nothing is
/// written back. Any other kind is refused.
fn setup_volumes(root: &Path, cfg: &Value, stubs: &mut HashSet<Vec<u8>>) -> R<()> {
    for v in cfg.get("volumes").and_then(Value::as_arr).unwrap_or(&[]) {
        let target = v.str_of("target").to_string();
        let kind = v.str_of("kind");
        if !matches!(kind, "" | "tar" | "9p") {
            return Err(Fail::other(format!(
                "volume {}: kind {:?} is not supported by this VM kit",
                target, kind
            )));
        }
        let rel = layer::clean(target.as_bytes())
            .ok_or_else(|| Fail::other(format!("bad volume target {}", target)))?;
        let rel = String::from_utf8_lossy(&rel).into_owned();
        let path = ensure(root, &rel, true, stubs)?;
        if kind == "9p" {
            let flags = if v.bool_of("readonly") {
                libc::MS_RDONLY
            } else {
                0
            };
            sys::mount(v.str_of("tag"), &path, "9p", flags, NINEP_OPTS)
                .map_err(|e| Fail::other(format!("volume {}: {}", target, e)))?;
            continue;
        }
        sys::mount("kirevol", &path, "tmpfs", 0, "mode=755")?;
        let dev = format!("/dev/{}", v.str_of("dev"));
        let f = File::open(&dev)
            .map_err(|e| Fail::other(format!("volume {}: {}: {}", target, dev, e)))?;
        layer::apply(&path, BufReader::with_capacity(1 << 20, f), false)
            .map_err(|e| Fail::other(format!("volume {}: {}", target, e)))?;
        sys::mount("", &path, "", libc::MS_REMOUNT | libc::MS_RDONLY, "")?;
    }
    Ok(())
}

/// Write a tar of `dir` to `dev` after a `header_len`-byte header that
/// `header(n)` fills in once the tar's length n is known. Returns n.
fn tar_to_dev(
    dir: &Path,
    dev: &str,
    opt: &PackOptions,
    header_len: u64,
    max: u64,
    header: impl Fn(u64) -> Vec<u8>,
) -> io::Result<u64> {
    let mut f = OpenOptions::new().read(true).write(true).open(dev)?;
    let size = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&vec![0u8; header_len as usize])?;
    struct Limited<W: Write> {
        w: W,
        left: u64,
    }
    impl<W: Write> Write for Limited<W> {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if b.len() as u64 > self.left {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "does not fit on its disk",
                ));
            }
            let n = self.w.write(b)?;
            self.left -= n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.w.flush()
        }
    }
    let limit = size.saturating_sub(header_len).min(max);
    let mut w = tar::Writer::new(Limited {
        w: BufWriter::with_capacity(1 << 20, &f),
        left: limit,
    });
    layer::pack(dir, &mut w, opt)?;
    let n = w.written + 1024;
    w.finish()?.w.flush()?;
    // Data on the disk before the header that makes it valid, and the
    // header before we report success: a VM killed in between leaves no
    // valid header over stale data.
    f.sync_all()?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&header(n))?;
    f.sync_all()?;
    Ok(n)
}

pub fn container(cfg: &Value, build: bool, ports: vm::Ports) -> R<()> {
    let vm::Ports {
        ctl,
        stdout: stdout_port,
        stderr: stderr_port,
        stdin: stdin_port,
    } = ports;
    let root = Path::new(ROOT);
    fs::create_dir_all(root)?;
    let mut stubs: HashSet<Vec<u8>> = HashSet::new();
    if build {
        fs::create_dir_all("/lower")?;
        fs::create_dir_all("/scratch")?;
        sys::mount("/dev/vda", Path::new("/lower"), "ext4", libc::MS_RDONLY, "")?;
        let scratch = format!("/dev/{}", non_empty(cfg.str_of("scratch_dev"), "vdd"));
        vm::mke2fs(&scratch, None)?;
        sys::mount(&scratch, Path::new("/scratch"), "ext4", 0, "noinit_itable")?;
        fs::create_dir_all("/scratch/upper")?;
        fs::create_dir_all("/scratch/work")?;
        sys::mount(
            "overlay",
            root,
            "overlay",
            0,
            "lowerdir=/lower,upperdir=/scratch/upper,workdir=/scratch/work,redirect_dir=off,index=off,metacopy=off",
        )?;
    } else {
        sys::mount("/dev/vda", root, "ext4", 0, "noinit_itable")?;
    }
    let hostname = non_empty(cfg.str_of("hostname"), "kire").to_string();
    setup_mounts(root, &mut stubs)?;
    let _ = sys::check(unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) });
    let user_net = cfg.str_of("network") != "none";
    net::setup(user_net).map_err(|e| Fail::other(e.to_string()))?;
    setup_etc(root, cfg, &hostname, &mut stubs)?;
    setup_volumes(root, cfg, &mut stubs)?;

    let spec = Spec::from(cfg);

    let child = spawn(&spec, &hostname)?;
    vm::send(&obj(&[("t", "started".into()), ("pid", child.pid.into())]));

    // Relays for the main command; each says when it is done.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let mut relays = 0;
    let stdin_eof = Arc::new(AtomicU64::new(EOF_NONE));
    let mut out_src = Vec::new();
    let mut stdin_sink = None;
    if let Some(m) = &child.master {
        out_src.push((m.try_clone()?, stdout_port));
        if spec.stdin {
            stdin_sink = Some(Sink::Pty(m.try_clone()?));
        }
    } else {
        out_src.push((child.stdout.unwrap(), stdout_port));
        out_src.push((child.stderr.unwrap(), stderr_port));
        stdin_sink = child.stdin.map(Sink::Pipe);
    }
    for (src, mut port) in out_src {
        let tx = done_tx.clone();
        relays += 1;
        thread::spawn(move || {
            pump(src, &mut port);
            let _ = tx.send(());
        });
    }
    if let Some(sink) = stdin_sink {
        let eof = stdin_eof.clone();
        thread::spawn(move || stdin_relay(stdin_port, sink, eof));
    }
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        main_pid: child.pid,
        master: child.master,
        stdin_eof,
        spec: spec.clone(),
        hostname: hostname.clone(),
    });
    {
        let sh = shared.clone();
        thread::spawn(move || ctl_reader(ctl, sh));
    }

    let code = reap_loop(&shared);
    kill_all();
    let deadline = Instant::now() + Duration::from_secs(30);
    for _ in 0..relays {
        let left = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            vm::log("output relay did not finish (is kire reading?)");
            break;
        }
    }

    if build && code == 0 {
        let layer_dev = format!("/dev/{}", non_empty(cfg.str_of("layer_dev"), "vdc"));
        let max = cfg
            .i64_of("layer_max")
            .map(|n| n as u64)
            .unwrap_or(u64::MAX);
        // Unmount the merged view so the upper dir is final.
        unsafe { libc::sync() };
        vm::unmount_under(ROOT);
        let opt = PackOptions {
            overlay: true,
            skip_if_empty: stubs,
            lower: Some(PathBuf::from("/lower")),
        };
        let n = tar_to_dev(Path::new("/scratch/upper"), &layer_dev, &opt, 8, max, |n| {
            n.to_le_bytes().to_vec()
        })
        .map_err(|e| Fail::other(format!("writing the layer to {}: {}", layer_dev, e)))?;
        eprintln!("kire-init: layer: {} bytes", n);
    }
    vm::send(&obj(&[("t", "exit".into()), ("code", code.into())]));
    if build && code == 0 {
        vm::send(&obj(&[("t", "done".into())]));
    }
    Ok(())
}

fn non_empty<'a>(s: &'a str, default: &'a str) -> &'a str {
    if s.is_empty() {
        default
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kire-init-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cwd_must_be_absolute() {
        assert_eq!(absolute_cwd("").unwrap(), "/");
        assert_eq!(absolute_cwd("/tmp").unwrap(), "/tmp");
        assert!(absolute_cwd("tmp").is_err());
        assert!(absolute_cwd("./tmp").is_err());
    }

    /// Debian's `/var/run -> /run` (absolute) and a relative link that
    /// climbs above the root both resolve inside it.
    #[test]
    fn paths_resolve_inside_the_root() {
        let d = tmpdir("resolve");
        let root = d.join("root");
        fs::create_dir_all(root.join("run")).unwrap();
        fs::create_dir_all(root.join("var")).unwrap();
        fs::create_dir_all(root.join("etc")).unwrap();
        symlink("/run", root.join("var/run")).unwrap();
        symlink("../../../../run/x/stub.conf", root.join("etc/resolv.conf")).unwrap();
        symlink("loop", root.join("loop")).unwrap();
        assert_eq!(resolve_in(&root, "/var/run/app").unwrap(), ["run", "app"]);
        assert_eq!(
            resolve_in(&root, "var/./run/../run/app/").unwrap(),
            ["run", "app"]
        );
        assert_eq!(resolve_in(&root, "/../..").unwrap(), Vec::<String>::new());
        assert!(resolve_in(&root, "/loop/x").is_err());

        let mut stubs = HashSet::new();
        let vol = ensure(&root, "var/run/app", true, &mut stubs).unwrap();
        assert_eq!(vol, root.join("run/app"));
        assert!(root.join("run/app").is_dir());
        let conf = ensure(&root, "etc/resolv.conf", false, &mut stubs).unwrap();
        assert_eq!(conf, root.join("run/x/stub.conf"));
        assert!(conf.is_file());
        // The image's symlink is left alone.
        assert!(fs::symlink_metadata(root.join("etc/resolv.conf"))
            .unwrap()
            .file_type()
            .is_symlink());
        let mut want: Vec<&[u8]> = vec![b"run/app", b"run/x", b"run/x/stub.conf"];
        let mut got: Vec<&[u8]> = stubs.iter().map(Vec::as_slice).collect();
        want.sort();
        got.sort();
        assert_eq!(got, want);
        // A WORKDIR under the link.
        let mut made = Vec::new();
        let w = make_in(&root, "/var/run/w/x", true, |_, r| made.push(r.to_string())).unwrap();
        assert_eq!(w, root.join("run/w/x"));
        assert_eq!(made, ["run/w", "run/w/x"]);
        fs::remove_dir_all(&d).unwrap();
    }
}
