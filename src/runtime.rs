use anyhow::{bail, Context, Result};
use std::collections::VecDeque;
use std::ffi::{CString, OsString};
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use crate::util;

#[derive(Clone, Debug)]
pub struct SpawnRequest {
    pub rootfs: PathBuf,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub uid: u32,
    pub gid: u32,
    pub detached: bool,
    pub log_path: Option<PathBuf>,
    pub setsid: bool,
}

pub fn spawn_in_rootfs(request: &SpawnRequest) -> Result<Child> {
    if request.argv.is_empty() {
        bail!("no command specified");
    }
    let executable = resolve_executable(&request.rootfs, &request.argv[0], &request.env)?;
    let cwd = if request.cwd.is_empty() {
        "/".to_string()
    } else {
        request.cwd.clone()
    };

    let root_c = CString::new(request.rootfs.as_os_str().as_encoded_bytes())
        .context("rootfs path contains a NUL byte")?;
    let cwd_c = CString::new(cwd.as_bytes()).context("working directory contains a NUL byte")?;
    let uid = request.uid;
    let gid = request.gid;
    let setsid = request.setsid;

    let mut command = Command::new(&executable);
    command.args(&request.argv[1..]);
    command.env_clear();
    for (key, value) in &request.env {
        command.env(key, value);
    }

    if request.detached {
        command.stdin(Stdio::null());
        if let Some(log_path) = &request.log_path {
            if let Some(parent) = log_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
                .with_context(|| format!("opening log {}", log_path.display()))?;
            command.stdout(Stdio::from(file.try_clone()?));
            command.stderr(Stdio::from(file));
        } else {
            command.stdout(Stdio::null());
            command.stderr(Stdio::null());
        }
    }

    unsafe {
        command.pre_exec(move || {
            if setsid && libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::umask(0o022);
            if libc::chroot(root_c.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::chdir(cwd_c.as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if uid != 0 && libc::setgroups(0, std::ptr::null()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if gid != 0 && libc::setgid(gid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if uid != 0 && libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    command
        .spawn()
        .with_context(|| format!("starting {} in {}", executable, request.rootfs.display()))
}

pub fn run_in_rootfs(request: &SpawnRequest) -> Result<ExitStatus> {
    let mut child = spawn_in_rootfs(request)?;
    Ok(child.wait()?)
}

/// Resolve a container-absolute path below the rootfs, following symlinks while
/// treating absolute link targets as relative to the rootfs (not the host).
pub fn resolve_in_root(root: &Path, path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<OsString> = VecDeque::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(part) => queue.push_back(part.to_os_string()),
            Component::Prefix(_) => bail!("unsupported path prefix"),
        }
    }

    let mut links = 0;
    while let Some(component) = queue.pop_front() {
        if component == ".." {
            resolved.pop();
            continue;
        }
        let candidate_rel = resolved.join(&component);
        let candidate_host = root.join(&candidate_rel);
        let meta = fs::symlink_metadata(&candidate_host);
        if let Ok(meta) = &meta {
            if meta.file_type().is_symlink() {
                links += 1;
                if links > 40 {
                    bail!("too many symlinks resolving {}", path.display());
                }
                let target = fs::read_link(&candidate_host)?;
                let base = if target.is_absolute() {
                    PathBuf::new()
                } else {
                    resolved.clone()
                };
                let combined = base.join(target);
                let mut new_queue = VecDeque::new();
                for component in combined.components() {
                    match component {
                        Component::RootDir | Component::CurDir => {}
                        Component::ParentDir => new_queue.push_back(OsString::from("..")),
                        Component::Normal(part) => new_queue.push_back(part.to_os_string()),
                        Component::Prefix(_) => bail!("unsupported symlink target"),
                    }
                }
                while let Some(item) = queue.pop_front() {
                    new_queue.push_back(item);
                }
                queue = new_queue;
                resolved = PathBuf::new();
                continue;
            }
        }
        resolved = candidate_rel;
    }
    Ok(root.join(resolved))
}

fn resolve_executable(
    root: &Path,
    name: &str,
    env: &[(String, String)],
) -> Result<String> {
    if name.contains('/') {
        let path = if name.starts_with('/') {
            PathBuf::from(name)
        } else {
            PathBuf::from("/").join(name)
        };
        let resolved = resolve_in_root(root, &path)?;
        if !resolved.is_file() {
            bail!("executable not found in container: {name}");
        }
        return Ok(path.to_string_lossy().to_string());
    }

    let path_env = env
        .iter()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.as_str())
        .unwrap_or("/boot/system/bin:/bin");
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        if resolve_in_root(root, &candidate).map(|p| p.is_file()).unwrap_or(false) {
            return Ok(candidate.to_string_lossy().to_string());
        }
    }
    bail!("executable not found in container PATH: {name}")
}

pub fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().context("locating current executable")
}

pub fn spawn_supervisor(store_root: &Path, container_id: &str, log_path: &Path) -> Result<Child> {
    let exe = current_exe()?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;

    let mut command = Command::new(exe);
    command
        .arg("__supervise")
        .arg(container_id)
        .env("KIRE_ROOT", store_root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::from(file));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("starting container supervisor")
}

pub fn wait_for_pid_exit(pid: i32, timeout_ms: u64) -> bool {
    let mut waited = 0u64;
    while waited < timeout_ms {
        if !util::is_alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        waited += 100;
    }
    !util::is_alive(pid)
}

pub fn signal_name_to_number(name: &str) -> Option<i32> {
    let upper = name.trim().to_ascii_uppercase();
    let number = match upper.as_str() {
        "SIGTERM" | "TERM" | "15" => libc::SIGTERM,
        "SIGKILL" | "KILL" | "9" => libc::SIGKILL,
        "SIGINT" | "INT" | "2" => libc::SIGINT,
        "SIGHUP" | "HUP" | "1" => libc::SIGHUP,
        "SIGQUIT" | "QUIT" | "3" => libc::SIGQUIT,
        "SIGUSR1" | "USR1" | "10" => libc::SIGUSR1,
        "SIGUSR2" | "USR2" | "12" => libc::SIGUSR2,
        _ => return None,
    };
    Some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_absolute_and_relative_symlinks_inside_root() {
        let base = std::env::temp_dir().join(format!(
            "kire-runtime-{}",
            util::random_hex(6)
        ));
        let root = base.join("root");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/bash"), b"x").unwrap();
        std::os::unix::fs::symlink("/real", root.join("bin")).unwrap();
        std::os::unix::fs::symlink("bash", root.join("real/sh")).unwrap();
        assert_eq!(
            resolve_in_root(&root, Path::new("/bin/sh")).unwrap(),
            root.join("real/bash")
        );
        std::fs::remove_dir_all(base).unwrap();
    }
}
