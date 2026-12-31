use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use crate::layer;
use crate::oci::ImageConfig;
use crate::rootfs;
use crate::runtime::{self, SpawnRequest};
use crate::store::{ImageRecord, Store};
use crate::util;
use crate::vm;
use crate::vmrun;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MountSpec {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContainerState {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_digest: String,
    pub created: String,
    pub created_unix: u64,
    pub status: String,
    pub pid: i32,
    #[serde(default)]
    pub pgid: i32,
    #[serde(default)]
    pub supervisor_pid: i32,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub auto_remove: bool,
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    #[serde(default)]
    pub active_mounts: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    pub rootfs: String,
    /// "" for Haiku containers, "linux-vm" for Linux images run in a VM.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runtime: String,
}

impl ContainerState {
    pub fn is_vm(&self) -> bool {
        self.runtime == vm::RUNTIME_LINUX_VM
    }
}

#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub name: Option<String>,
    pub user_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub entrypoint: Option<Vec<String>>,
    pub mounts: Vec<MountSpec>,
    pub auto_remove: bool,
    pub allow_foreign: bool,
    pub vm: vm::VmOptions,
}

pub fn container_dir(store: &Store, id: &str) -> PathBuf {
    store.containers_dir().join(id)
}

pub fn state_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("config.json")
}

pub fn load_state(dir: &Path) -> Result<ContainerState> {
    util::read_json(&state_path(dir))
}

pub fn save_state(dir: &Path, state: &ContainerState) -> Result<()> {
    util::write_json(&state_path(dir), state)
}

pub fn find_container(store: &Store, id_or_name: &str) -> Result<PathBuf> {
    let mut prefix_matches = Vec::new();
    if store.containers_dir().is_dir() {
        for entry in fs::read_dir(store.containers_dir())? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let state_path = dir.join("state.json");
            if !state_path.is_file() {
                continue;
            }
            let state = match load_state(&dir) {
                Ok(state) => state,
                Err(_) => continue,
            };
            if state.name == id_or_name {
                return Ok(dir);
            }
            if state.id == id_or_name {
                return Ok(dir);
            }
            if state.id.starts_with(id_or_name) {
                prefix_matches.push(dir);
            }
        }
    }
    match prefix_matches.len() {
        0 => bail!("no such container: {id_or_name}"),
        1 => Ok(prefix_matches.remove(0)),
        _ => bail!("container id prefix is ambiguous: {id_or_name}"),
    }
}

pub fn list_states(store: &Store) -> Result<Vec<(PathBuf, ContainerState)>> {
    let mut out = Vec::new();
    if !store.containers_dir().is_dir() {
        return Ok(out);
    }
    for entry in fs::read_dir(store.containers_dir())? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        if let Ok(mut state) = load_state(&dir) {
            refresh_state(&dir, &mut state);
            out.push((dir, state));
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.1.created_unix));
    Ok(out)
}

fn refresh_state(dir: &Path, state: &mut ContainerState) {
    if state.status == "running" && !util::is_alive(state.pid) {
        state.status = "exited".to_string();
        state.finished_at.get_or_insert_with(util::now_rfc3339);
        state.pid = 0;
        state.pgid = 0;
        cleanup_mounts(dir, state);
        let _ = save_state(dir, state);
    }
}

pub fn create_container(
    store: &Store,
    image: &ImageRecord,
    options: &CreateOptions,
) -> Result<ContainerState> {
    let linux = vm::is_linux_image(&image.config);
    if !linux {
        let flags = options.vm.linux_only_flags();
        if !flags.is_empty() {
            bail!(
                "{} only apply to Linux images; {} is {}",
                flags.join(", "),
                image.short_digest(),
                image.platform()
            );
        }
    }
    if !linux
        && !options.allow_foreign
        && !image.config.os.is_empty()
        && image.config.os != "haiku"
    {
        bail!(
            "image {} is {}/{}; kire can only run Haiku binaries. \
             Use a Haiku image (kire bootstrap) or pass --allow-foreign.",
            image.digest,
            image.config.os,
            image.config.architecture
        );
    }

    let id = util::random_hex(8);
    let name = match &options.name {
        Some(name) => {
            validate_name(name)?;
            if container_name_exists(store, name)? {
                bail!("container name already in use: {name}");
            }
            name.clone()
        }
        None => format!("kire_{id}"),
    };

    let dir = container_dir(store, &id);
    if linux {
        let result = vmrun::create(store, image, options, &id, &name, &dir);
        if result.is_err() {
            let _ = fs::remove_dir_all(&dir);
        }
        return result;
    }
    let rootfs_dir = dir.join("rootfs");
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(dir.join("logs"))?;

    let image_rootfs = store.image_rootfs(&image.digest)?;
    if !image_rootfs.is_dir() {
        bail!("image {} has no root filesystem", image.digest);
    }
    rootfs::copy_tree(&image_rootfs, &rootfs_dir)
        .with_context(|| format!("creating container rootfs for {name}"))?;

    let image_cfg = image.config.config.clone();
    let env = build_env(&image_cfg, &options.env, &id);
    let argv = resolve_argv(
        &image.config,
        &options.user_args,
        options.entrypoint.as_deref(),
    )?;
    let cwd = options
        .workdir
        .clone()
        .unwrap_or_else(|| {
            if image_cfg.working_dir.is_empty() {
                if image.config.os == "haiku" {
                    "/boot/home".to_string()
                } else {
                    "/".to_string()
                }
            } else {
                image_cfg.working_dir.clone()
            }
        });
    let (uid, gid) = parse_user(options.user.as_deref().unwrap_or(&image_cfg.user))?;

    if !cwd.starts_with('/') {
        bail!("working directory must be absolute: {cwd}");
    }
    layer::ensure_dir(&rootfs_dir, Path::new(cwd.trim_start_matches('/')))
        .with_context(|| format!("creating working directory {cwd}"))?;

    let spec = make_runtime_spec(
        &id,
        &name,
        &rootfs_dir,
        &argv,
        &env,
        &cwd,
        uid,
        gid,
        &options.mounts,
        image,
    );

    let state = ContainerState {
        id: id.clone(),
        name: name.clone(),
        image: image.digest.clone(),
        image_digest: image.digest.clone(),
        created: util::now_rfc3339(),
        created_unix: util::now_unix(),
        status: "created".to_string(),
        pid: 0,
        pgid: 0,
        supervisor_pid: 0,
        exit_code: None,
        started_at: None,
        finished_at: None,
        auto_remove: options.auto_remove,
        mounts: options.mounts.clone(),
        active_mounts: Vec::new(),
        error: None,
        rootfs: rootfs_dir.to_string_lossy().to_string(),
        runtime: String::new(),
    };

    util::write_json(&config_path(&dir), &spec)?;
    save_state(&dir, &state)?;
    Ok(state)
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("container name cannot be empty");
    }
    if name == "." || name == ".." {
        bail!("invalid container name: {name}");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("invalid container name: {name}");
    }
    Ok(())
}

fn container_name_exists(store: &Store, name: &str) -> Result<bool> {
    if !store.containers_dir().is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(store.containers_dir())? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Ok(state) = load_state(&entry.path()) {
            if state.name == name {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) fn resolve_argv(
    image: &ImageConfig,
    user_args: &[String],
    entrypoint_override: Option<&[String]>,
) -> Result<Vec<String>> {
    let entrypoint = entrypoint_override
        .map(|value| value.to_vec())
        .or_else(|| image.config.entrypoint.clone())
        .unwrap_or_default();
    let cmd = if user_args.is_empty() {
        image.config.cmd.clone().unwrap_or_default()
    } else {
        user_args.to_vec()
    };
    let mut args = Vec::new();
    if !entrypoint.is_empty() {
        args.extend(entrypoint);
    }
    args.extend(cmd);
    if args.is_empty() {
        bail!("image has no command; specify one on the command line");
    }
    Ok(args)
}

pub fn parse_user(value: &str) -> Result<(u32, u32)> {
    let value = value.trim();
    if value.is_empty() || value == "root" || value == "user" {
        return Ok((0, 0));
    }
    let (uid_text, gid_text) = match value.split_once(':') {
        Some((uid, gid)) => (uid, Some(gid)),
        None => (value, None),
    };
    let uid: u32 = uid_text
        .parse()
        .with_context(|| format!("invalid user id: {uid_text}"))?;
    let gid: u32 = match gid_text {
        Some(text) => text
            .parse()
            .with_context(|| format!("invalid group id: {text}"))?,
        None => uid,
    };
    Ok((uid, gid))
}

pub(crate) fn merge_env(base: &[String], extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for item in base {
        if let Some((key, value)) = item.split_once('=') {
            map.insert(key.to_string(), value.to_string());
        }
    }
    for (key, value) in extra {
        map.insert(key.clone(), value.clone());
    }
    map.into_iter().collect()
}

fn build_env(
    image: &crate::oci::ContainerConfig,
    extra: &[(String, String)],
    container_id: &str,
) -> Vec<(String, String)> {
    let mut env = merge_env(&image.env, extra);
    let defaults = [
        ("PATH", "/boot/system/bin:/bin"),
        ("HOME", "/boot/home"),
        ("USER", "user"),
        ("LOGNAME", "user"),
        ("SHELL", "/boot/system/bin/sh"),
        ("TERM", "xterm"),
    ];
    for (key, value) in defaults {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key.to_string(), value.to_string()));
        }
    }
    if !env.iter().any(|(key, _)| key == "KIRE_CONTAINER") {
        env.push(("KIRE_CONTAINER".to_string(), container_id.to_string()));
    }
    env.sort_by(|a, b| a.0.cmp(&b.0));
    env
}

fn make_runtime_spec(
    id: &str,
    name: &str,
    rootfs: &Path,
    argv: &[String],
    env: &[(String, String)],
    cwd: &str,
    uid: u32,
    gid: u32,
    mounts: &[MountSpec],
    image: &ImageRecord,
) -> serde_json::Value {
    let env_vec: Vec<String> = env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let mount_json: Vec<serde_json::Value> = mounts
        .iter()
        .map(|mount| {
            json!({
                "destination": mount.target,
                "type": "bind",
                "source": mount.source,
                "options": if mount.readonly { json!(["rbind", "ro"]) } else { json!(["rbind", "rw"]) }
            })
        })
        .collect();

    let mut annotations = BTreeMap::new();
    annotations.insert("org.kire.image".to_string(), image.digest.clone());
    annotations.insert("org.kire.container".to_string(), id.to_string());
    annotations.insert("org.kire.haiku.chroot".to_string(), "true".to_string());
    annotations.insert(
        "org.kire.haiku.devfs".to_string(),
        "bind:/dev".to_string(),
    );

    json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": false,
            "user": {
                "uid": uid,
                "gid": gid,
                "additionalGids": []
            },
            "args": argv,
            "env": env_vec,
            "cwd": cwd,
            "noNewPrivileges": false
        },
        "root": {
            "path": rootfs.to_string_lossy(),
            "readonly": false
        },
        "hostname": name,
        "mounts": mount_json,
        "annotations": annotations,
        "haiku": {
            "chroot": true,
            "devfs": "bind-mounted read-only from host /dev"
        }
    })
}

fn load_spec(dir: &Path) -> Result<serde_json::Value> {
    util::read_json(&config_path(dir))
}

fn spec_process(spec: &serde_json::Value) -> Result<&serde_json::Map<String, serde_json::Value>> {
    spec.get("process")
        .and_then(|value| value.as_object())
        .context("container config has no process section")
}

fn spec_args(spec: &serde_json::Value) -> Vec<String> {
    spec_process(spec)
        .ok()
        .and_then(|process| process.get("args"))
        .and_then(|args| args.as_array())
        .map(|args| {
            args.iter()
                .filter_map(|value| value.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn spec_env(spec: &serde_json::Value) -> Vec<(String, String)> {
    spec_process(spec)
        .ok()
        .and_then(|process| process.get("env"))
        .and_then(|env| env.as_array())
        .map(|env| {
            env.iter()
                .filter_map(|value| value.as_str())
                .filter_map(|value| value.split_once('='))
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn spec_cwd(spec: &serde_json::Value) -> String {
    spec_process(spec)
        .ok()
        .and_then(|process| process.get("cwd"))
        .and_then(|cwd| cwd.as_str())
        .unwrap_or("/")
        .to_string()
}

fn spec_user(spec: &serde_json::Value) -> (u32, u32) {
    let user = spec_process(spec).ok().and_then(|p| p.get("user"));
    let uid = user
        .and_then(|u| u.get("uid"))
        .and_then(|u| u.as_u64())
        .unwrap_or(0) as u32;
    let gid = user
        .and_then(|u| u.get("gid"))
        .and_then(|u| u.as_u64())
        .unwrap_or(0) as u32;
    (uid, gid)
}

pub fn start_container(
    store: &Store,
    id_or_name: &str,
    detached: bool,
) -> Result<ContainerState> {
    let dir = find_container(store, id_or_name)?;
    let mut state = load_state(&dir)?;
    // Held while a Linux container runs, until its supervisor is done.
    let mut run_lock = None;
    if state.is_vm() {
        run_lock = Some(vmrun::claim_container(&dir, &state.name)?);
        state = load_state(&dir)?;
    }
    if state.status == "running" {
        if util::is_alive(state.pid) {
            bail!("container {} is already running", state.name);
        }
        state.status = "exited".to_string();
        state.pid = 0;
        state.pgid = 0;
        cleanup_mounts(&dir, &mut state);
    }
    cleanup_mounts(&dir, &mut state);
    state.status = "created".to_string();
    state.pid = 0;
    state.pgid = 0;
    state.exit_code = None;
    state.error = None;
    state.started_at = None;
    state.finished_at = None;
    save_state(&dir, &state)?;

    if state.is_vm() && !detached {
        return vmrun::start_foreground(store, &dir, state);
    }
    setup_mounts(store, &dir, &mut state)?;
    save_state(&dir, &state)?;

    if detached {
        let log = dir.join("logs/supervisor.log");
        if let Some(lock) = &run_lock {
            vmrun::begin_lock_handover(lock);
        }
        let spawned = runtime::spawn_supervisor(&store.root, &state.id, &log);
        if run_lock.take().is_some() {
            vmrun::end_lock_handover();
        }
        let child = match spawned {
            Ok(child) => child,
            Err(err) => {
                cleanup_mounts(&dir, &mut state);
                save_state(&dir, &state)?;
                return Err(err);
            }
        };
        state.supervisor_pid = child.id() as i32;
        save_state(&dir, &state)?;
        // Wait for the supervisor to launch the container (or to fail).
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let current = match load_state(&dir) {
                Ok(current) => current,
                Err(_) if !dir.exists() && state.auto_remove => {
                    let mut done = state.clone();
                    done.status = "exited".to_string();
                    done.pid = 0;
                    done.active_mounts.clear();
                    return Ok(done);
                }
                Err(err) => return Err(err),
            };
            if current.status == "running" {
                return Ok(current);
            }
            if current.status == "exited" || current.status == "stopped" {
                return Ok(current);
            }
            if !util::is_alive(state.supervisor_pid) && current.status == "created" {
                let mut failed = current;
                failed.status = "exited".to_string();
                failed.exit_code = Some(125);
                failed.error = Some("container supervisor exited unexpectedly".to_string());
                cleanup_mounts(&dir, &mut failed);
                save_state(&dir, &failed)?;
                return Ok(failed);
            }
        }
        cleanup_mounts(&dir, &mut state);
        save_state(&dir, &state)?;
        bail!("timed out waiting for container {} to start", state.name);
    }

    let spec = load_spec(&dir)?;
    let (argv, env, cwd, uid, gid) = spec_parts(&spec);
    let rootfs_dir = dir.join("rootfs");
    let request = SpawnRequest {
        rootfs: rootfs_dir,
        argv,
        env,
        cwd,
        uid,
        gid,
        detached: false,
        log_path: None,
        setsid: false,
        team_jail: true,
    };
    let mut child = match runtime::spawn_in_rootfs(&request) {
        Ok(child) => child,
        Err(err) => {
            state.status = "exited".to_string();
            state.exit_code = Some(126);
            state.error = Some(format!("{err:#}"));
            state.finished_at = Some(util::now_rfc3339());
            cleanup_mounts(&dir, &mut state);
            save_state(&dir, &state)?;
            if state.auto_remove {
                let _ = fs::remove_dir_all(&dir);
            }
            return Ok(state);
        }
    };
    state.status = "running".to_string();
    state.pid = child.id() as i32;
    state.started_at = Some(util::now_rfc3339());
    save_state(&dir, &state)?;
    let status = child.wait()?;
    finish_from_status(&dir, &mut state, status);
    cleanup_mounts(&dir, &mut state);
    save_state(&dir, &state)?;
    if state.auto_remove {
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(state)
}

fn spec_parts(spec: &serde_json::Value) -> (Vec<String>, Vec<(String, String)>, String, u32, u32) {
    (
        spec_args(spec),
        spec_env(spec),
        spec_cwd(spec),
        spec_user(spec).0,
        spec_user(spec).1,
    )
}

fn finish_from_status(dir: &Path, state: &mut ContainerState, status: ExitStatus) {
    state.status = if state.status == "running" {
        "exited".to_string()
    } else {
        state.status.clone()
    };
    state.exit_code = Some(match status.code() {
        Some(code) => code,
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|sig| 128 + sig).unwrap_or(1)
            }
            #[cfg(not(unix))]
            {
                1
            }
        }
    });
    state.finished_at = Some(util::now_rfc3339());
    state.supervisor_pid = 0;
    state.pid = 0;
    state.pgid = 0;
    let _ = save_state(dir, state);
}

pub fn supervise(store: &Store, id: &str) -> Result<i32> {
    let dir = find_container(store, id)?;
    let mut state = load_state(&dir)?;
    if state.status == "running" {
        bail!("container {} is already running", state.name);
    }
    if state.is_vm() {
        return vmrun::supervise(store, &dir, state);
    }
    let spec = load_spec(&dir)?;
    let (argv, env, cwd, uid, gid) = spec_parts(&spec);
    let log_path = dir.join("logs/stdio.log");
    let request = SpawnRequest {
        rootfs: dir.join("rootfs"),
        argv,
        env,
        cwd,
        uid,
        gid,
        detached: true,
        log_path: Some(log_path),
        setsid: false,
        team_jail: true,
    };
    let mut child = match runtime::spawn_in_rootfs(&request) {
        Ok(child) => child,
        Err(err) => {
            state.status = "exited".to_string();
            state.exit_code = Some(125);
            state.error = Some(format!("{err:#}"));
            state.finished_at = Some(util::now_rfc3339());
            cleanup_mounts(&dir, &mut state);
            save_state(&dir, &state)?;
            if state.auto_remove {
                let _ = fs::remove_dir_all(&dir);
            }
            return Ok(125);
        }
    };

    state.status = "running".to_string();
    state.pid = child.id() as i32;
    state.pgid = unsafe { libc::getpgrp() };
    state.supervisor_pid = std::process::id() as i32;
    state.started_at = Some(util::now_rfc3339());
    state.finished_at = None;
    state.exit_code = None;
    save_state(&dir, &state)?;

    let status = child.wait()?;
    finish_from_status(&dir, &mut state, status);
    state.status = "exited".to_string();
    state.pgid = 0;
    cleanup_mounts(&dir, &mut state);
    save_state(&dir, &state)?;

    let code = state.exit_code.unwrap_or(0);
    if state.auto_remove {
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(code)
}

pub fn stop_container(store: &Store, id_or_name: &str, timeout_secs: u64) -> Result<ContainerState> {
    let dir = find_container(store, id_or_name)?;
    let mut state = load_state(&dir)?;
    if state.is_vm() {
        return vmrun::stop(store, &dir, state, timeout_secs);
    }
    if state.status != "running" || !util::is_alive(state.pid) {
        state.status = "stopped".to_string();
        state.pid = 0;
        state.pgid = 0;
        cleanup_mounts(&dir, &mut state);
        save_state(&dir, &state)?;
        return Ok(state);
    }

    let target = if state.pgid > 0 { state.pgid } else { state.pid };
    if state.pgid > 0 {
        util::signal_group(target, libc::SIGTERM);
    } else {
        let _ = util::signal_pid(target, libc::SIGTERM);
    }

    let exited = runtime::wait_for_pid_exit(state.pid, timeout_secs * 1000);
    if !exited {
        if state.pgid > 0 {
            util::signal_group(target, libc::SIGKILL);
        } else {
            let _ = util::signal_pid(target, libc::SIGKILL);
        }
        let _ = runtime::wait_for_pid_exit(state.pid, 2000);
    }

    state.status = "stopped".to_string();
    state.pid = 0;
    state.pgid = 0;
    state.supervisor_pid = 0;
    state.exit_code = Some(if exited { 143 } else { 137 });
    state.finished_at = Some(util::now_rfc3339());
    cleanup_mounts(&dir, &mut state);
    save_state(&dir, &state)?;
    Ok(state)
}

pub fn remove_container(store: &Store, id_or_name: &str, force: bool) -> Result<()> {
    let dir = find_container(store, id_or_name)?;
    let mut state = load_state(&dir)?;
    // A Linux container's supervisor may still be saving its final state
    // after the VM exited: it counts as running until it is done.
    let mut run_lock = None;
    let mut busy = false;
    if state.is_vm() {
        match vmrun::lock_container(&dir)? {
            vm::TryLock::Locked(lock) => run_lock = Some(lock),
            vm::TryLock::Busy => busy = true,
            vm::TryLock::Missing => {}
        }
    }
    if busy || (state.status == "running" && util::is_alive(state.pid)) {
        if !force {
            bail!(
                "container {} is running; stop it first or use --force",
                state.name
            );
        }
        run_lock = None;
        let _ = stop_container(store, &state.id, 10)?;
        if !dir.exists() {
            // --rm containers remove themselves when they stop.
            return Ok(());
        }
        state = load_state(&dir)?;
        if state.is_vm() {
            match vmrun::lock_container(&dir)? {
                vm::TryLock::Locked(lock) => run_lock = Some(lock),
                vm::TryLock::Missing => {}
                vm::TryLock::Busy => bail!("container {} is still running", state.name),
            }
        }
    }
    if state.is_vm() {
        let _ = fs::remove_dir_all(vmrun::run_dir(store, &state.id));
    }
    cleanup_mounts(&dir, &mut state);
    fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    drop(run_lock);
    Ok(())
}

pub fn exec_container(
    store: &Store,
    id_or_name: &str,
    argv: Vec<String>,
    env_extra: Vec<(String, String)>,
    workdir: Option<String>,
    user: Option<String>,
    interactive: bool,
    tty: bool,
) -> Result<i32> {
    let dir = find_container(store, id_or_name)?;
    let mut state = load_state(&dir)?;
    refresh_state(&dir, &mut state);
    if state.status != "running" || !util::is_alive(state.pid) {
        bail!("container {} is not running", state.name);
    }
    if state.is_vm() {
        return vmrun::exec(
            store,
            &dir,
            &state,
            argv,
            env_extra,
            workdir,
            user,
            interactive,
            tty,
        );
    }
    let spec = load_spec(&dir)?;
    let mut env = spec_env(&spec);
    for (key, value) in env_extra {
        env.retain(|(existing, _)| existing != &key);
        env.push((key, value));
    }
    let (uid, gid) = match user {
        Some(user) => parse_user(&user)?,
        None => spec_user(&spec),
    };
    let cwd = workdir.unwrap_or_else(|| spec_cwd(&spec));
    let request = SpawnRequest {
        rootfs: dir.join("rootfs"),
        argv,
        env,
        cwd,
        uid,
        gid,
        detached: false,
        log_path: None,
        setsid: false,
        team_jail: false,
    };
    let status = runtime::run_in_rootfs(&request)?;
    Ok(exit_status_code(status))
}

fn exit_status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|sig| 128 + sig).unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

pub fn setup_mounts(store: &Store, dir: &Path, state: &mut ContainerState) -> Result<()> {
    if state.is_vm() {
        // Volumes of Linux containers are disks attached by vmrun.
        return Ok(());
    }
    let rootfs_dir = dir.join("rootfs");
    if rootfs::mount_dev(&rootfs_dir, &store.tmp_dir())? {
        state.active_mounts.push("dev".to_string());
    }

    for mount in state.mounts.clone() {
        if !mount.target.starts_with('/') {
            bail!("mount target must be absolute: {}", mount.target);
        }
        if mount.target == "/" || mount.target == "/dev" || mount.target.starts_with("/dev/") {
            bail!("refusing to bind-mount over {}", mount.target);
        }
        let relative = mount.target.trim_start_matches('/');
        if relative.split('/').any(|part| part == "..") {
            bail!("mount target may not contain '..': {}", mount.target);
        }
        let target = layer::ensure_dir(&rootfs_dir, Path::new(relative))
            .with_context(|| format!("preparing mount target {}", mount.target))?;
        rootfs::mount_bind(Path::new(&mount.source), &target, mount.readonly)
            .with_context(|| format!("mounting {} at {}", mount.source, mount.target))?;
        state.active_mounts.push(mount.target.clone());
    }
    Ok(())
}

pub fn cleanup_mounts(dir: &Path, state: &mut ContainerState) {
    if state.is_vm() {
        state.active_mounts.clear();
        return;
    }
    let rootfs_dir = dir.join("rootfs");
    let active = state.active_mounts.clone();
    for target in active.iter().rev() {
        let path = if target == "dev" {
            rootfs_dir.join("dev")
        } else {
            rootfs_dir.join(target.trim_start_matches('/'))
        };
        let _ = rootfs::unmount_path(&path);
    }
    // Best effort even if state was interrupted before active_mounts was saved.
    let _ = rootfs::unmount_dev(&rootfs_dir);
    state.active_mounts.clear();
}

pub fn logs(store: &Store, id_or_name: &str, follow: bool) -> Result<()> {
    let dir = find_container(store, id_or_name)?;
    let path = dir.join("logs/stdio.log");
    if !path.is_file() {
        return Ok(());
    }
    use std::io::{Read, Seek, Write};
    let mut file = fs::File::open(&path)?;
    let mut stdout = std::io::stdout();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n > 0 {
            stdout.write_all(&buffer[..n])?;
            stdout.flush()?;
            continue;
        }
        if !follow {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let state = load_state(&dir).ok();
        let running = state
            .as_ref()
            .map(|s| s.status == "running" && util::is_alive(s.pid))
            .unwrap_or(false);
        if !running {
            // Drain anything written just before exit.
            file.stream_position()?;
            let n = file.read(&mut buffer)?;
            if n > 0 {
                stdout.write_all(&buffer[..n])?;
                stdout.flush()?;
            }
            break;
        }
    }
    Ok(())
}

pub fn inspect_container(store: &Store, id_or_name: &str) -> Result<serde_json::Value> {
    let dir = find_container(store, id_or_name)?;
    let mut state = load_state(&dir)?;
    refresh_state(&dir, &mut state);
    let spec = load_spec(&dir)?;
    Ok(json!({
        "Id": state.id,
        "Name": state.name,
        "Image": state.image,
        "State": state,
        "Config": spec,
    }))
}

pub fn image_for_state(store: &Store, state: &ContainerState) -> Option<ImageRecord> {
    store.load_image(&state.image_digest).ok()
}

pub fn layer_size_for_image(store: &Store, image: &ImageRecord) -> u64 {
    image
        .manifest
        .layers
        .iter()
        .map(|layer| {
            store
                .blob_path(&layer.digest)
                .ok()
                .and_then(|path| fs::metadata(path).ok())
                .map(|meta| meta.len())
                .unwrap_or(layer.size)
        })
        .sum()
}

pub fn copy_image_rootfs(store: &Store, image: &ImageRecord, dest: &Path) -> Result<()> {
    let source = store.image_rootfs(&image.digest)?;
    if !source.is_dir() {
        bail!("image {} has no rootfs", image.digest);
    }
    rootfs::copy_tree(&source, dest)
}

pub fn apply_image_layers(store: &Store, image: &ImageRecord, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for layer in &image.manifest.layers {
        let blob = store.blob_path(&layer.digest)?;
        if !blob.is_file() {
            bail!("missing layer blob {}", layer.digest);
        }
        layer::apply_layer(dest, &blob, &layer.media_type)?;
    }
    Ok(())
}
