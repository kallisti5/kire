use anyhow::{bail, Context, Result};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::auth;
use crate::build::{self, BuildOptions};
use crate::container::{
    self, CreateOptions, MountSpec,
};
use crate::jail;
use crate::layer;
use crate::oci::{History, ImageConfig, MEDIA_TYPE_OCI_INDEX, MEDIA_TYPE_OCI_MANIFEST};
use crate::reference::ImageReference;
use crate::registry::RegistryClient;
use crate::rootfs;
use crate::store::{ImageRecord, Store};
use crate::util;
use crate::vm;
use crate::vmrun;

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn bootstrap(
    store: &Store,
    tag: &str,
    package_dir: &Path,
    packages: &[String],
    verbose: bool,
) -> Result<()> {
    store.ensure()?;
    let staging = store
        .tmp_dir()
        .join(format!("bootstrap-{}", util::random_hex(8)));
    let _cleanup = Cleanup(staging.clone());
    eprintln!("kire: bootstrapping a Haiku base image from {}", package_dir.display());
    let options = rootfs::BootstrapOptions {
        package_dir: package_dir.to_path_buf(),
        extra_patterns: packages.to_vec(),
        verbose,
    };
    rootfs::bootstrap(&staging, &options)?;

    let now = util::now_rfc3339();
    let mut config = ImageConfig {
        created: Some(now.clone()),
        architecture: "amd64".to_string(),
        os: "haiku".to_string(),
        ..ImageConfig::default()
    };
    config.config.env = vec![
        "PATH=/boot/system/bin:/bin".to_string(),
        "HOME=/boot/home".to_string(),
        "USER=user".to_string(),
        "LOGNAME=user".to_string(),
        "SHELL=/boot/system/bin/sh".to_string(),
        "TERM=xterm".to_string(),
    ];
    config.config.cmd = Some(vec!["/boot/system/bin/sh".to_string()]);
    config.config.working_dir = "/boot/home".to_string();
    config.config.stop_signal = Some("SIGTERM".to_string());
    let mut labels = BTreeMap::new();
    labels.insert(
        "org.kire.base".to_string(),
        "haiku-packagefs".to_string(),
    );
    labels.insert(
        "org.kire.host".to_string(),
        hostname(),
    );
    config.config.labels = Some(labels);
    let history = vec![History {
        created: Some(now),
        created_by: Some("kire bootstrap (Haiku .hpkg extraction)".to_string()),
        author: None,
        comment: None,
        empty_layer: None,
    }];
    let record = store.create_single_layer_image(Some(tag), &staging, config, history)?;
    println!("{}", record.digest);
    println!("bootstrapped {} ({})", tag, record.short_digest());
    Ok(())
}

fn hostname() -> String {
    fs::read_to_string("/boot/system/settings/network/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "haiku".to_string())
}

pub fn pull(
    store: &Store,
    image: &str,
    platform: Option<&str>,
    username: Option<String>,
    password: Option<String>,
    insecure: bool,
) -> Result<()> {
    store.ensure()?;
    let reference = ImageReference::parse(image)?;
    let (username, password) = resolve_credentials(&reference.registry, username, password)?;
    let client = RegistryClient::new(insecure, username, password);
    let record = client.pull(store, &reference, platform)?;
    println!("{}", record.digest);
    println!(
        "pulled {} ({}, {})",
        reference.canonical_name(),
        record.short_digest(),
        record.platform()
    );
    Ok(())
}

pub fn push(
    store: &Store,
    image: &str,
    username: Option<String>,
    password: Option<String>,
    insecure: bool,
) -> Result<()> {
    let reference = ImageReference::parse(image)?;
    let (username, password) = resolve_credentials(&reference.registry, username, password)?;
    let client = RegistryClient::new(insecure, username, password);
    client.push(store, &reference)?;
    println!("pushed {}", reference.canonical_name());
    Ok(())
}

pub fn login(
    store: &Store,
    registry: &str,
    username: Option<String>,
    password: Option<String>,
    password_stdin: bool,
    get_login: bool,
    insecure: bool,
) -> Result<()> {
    let registry = auth::normalize_registry(registry)?;
    if get_login {
        match auth::username(&registry)? {
            Some(username) => {
                println!("{username}");
                return Ok(());
            }
            None => bail!("not logged in to {registry}"),
        }
    }

    let username = match username.filter(|value| !value.is_empty()) {
        Some(username) => username,
        None if password_stdin => prompt_username_from_tty()?,
        None => prompt_line("Username: ")?,
    };
    if username.is_empty() {
        bail!("username cannot be empty");
    }

    let password = if password_stdin {
        if password.is_some() {
            bail!("--password and --password-stdin cannot be used together");
        }
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text.trim_end_matches(['\r', '\n']).to_string()
    } else {
        match password {
            Some(password) => password,
            None => prompt_password("Password: ")?,
        }
    };
    if password.is_empty() {
        bail!("password cannot be empty");
    }

    let client = RegistryClient::new(
        insecure,
        Some(username.clone()),
        Some(password.clone()),
    );
    client.check_login(store, &registry)?;
    auth::store(&registry, &username, &password)?;
    println!("Login Succeeded!");
    Ok(())
}

pub fn logout(registry: &str) -> Result<()> {
    let registry = auth::normalize_registry(registry)?;
    if auth::remove(&registry)? {
        println!("Removed login credentials for {registry}");
    } else {
        println!("Not logged in to {registry}");
    }
    Ok(())
}

fn resolve_credentials(
    registry: &str,
    username: Option<String>,
    password: Option<String>,
) -> Result<(Option<String>, Option<String>)> {
    match (username, password) {
        (Some(username), Some(password)) => Ok((Some(username), Some(password))),
        (None, None) => Ok(auth::credentials(registry)?
            .map(|(username, password)| (Some(username), Some(password)))
            .unwrap_or((None, None))),
        _ => bail!(
            "provide both --username and --password, or store them with `kire login {registry}`"
        ),
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    let mut stderr = std::io::stderr().lock();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn prompt_username_from_tty() -> Result<String> {
    use std::fs::OpenOptions;
    if let Ok(mut tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") {
        write!(tty, "Username: ")?;
        tty.flush()?;
        let mut line = String::new();
        std::io::BufReader::new(tty).read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    bail!("--username is required with --password-stdin when no terminal is available")
}

fn prompt_password(prompt: &str) -> Result<String> {
    let mut stderr = std::io::stderr().lock();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;

    let stdin = std::io::stdin();
    let fd = stdin.as_raw_fd();
    let is_terminal = stdin.is_terminal();
    let mut saved: Option<libc::termios> = None;
    if is_terminal {
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } == 0 {
            let previous = term;
            term.c_lflag &= !libc::ECHO;
            unsafe {
                libc::tcsetattr(fd, libc::TCSANOW, &term);
            }
            saved = Some(previous);
        }
    }

    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if let Some(previous) = saved {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &previous);
        }
        eprintln!();
    }
    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

pub fn images(store: &Store, quiet: bool) -> Result<()> {
    let images = store.list_images()?;
    if images.is_empty() {
        return Ok(());
    }
    if quiet {
        for image in &images {
            println!("{}", image.short_digest());
        }
        return Ok(());
    }
    println!(
        "{:<28} {:<14} {:<14} {:<10} CREATED",
        "REPOSITORY:TAG", "IMAGE ID", "PLATFORM", "SIZE"
    );
    for image in images {
        let tags = store.tags_for(&image.digest)?;
        let tag = if tags.is_empty() {
            "<none>".to_string()
        } else {
            tags.join(", ")
        };
        println!(
            "{:<28} {:<14} {:<14} {:<10} {}",
            tag,
            image.short_digest(),
            image.platform(),
            util::human_size(image.size),
            image.created
        );
    }
    Ok(())
}

pub fn tag(store: &Store, source: &str, target: &str) -> Result<()> {
    let record = store.resolve_image(source)?;
    let target = ImageReference::parse(target)?.canonical_name();
    store.upsert_tag(&target, &record.digest)?;
    Ok(())
}

pub fn rmi(store: &Store, targets: &[String], force: bool) -> Result<()> {
    for target in targets {
        let record = store.resolve_image(target)?;
        let tags = store.tags_for(&record.digest)?;
        let matching_tag = tags.iter().find(|tag| tag.as_str() == target);
        if !force && tags.len() > 1 {
            if let Some(tag) = matching_tag {
                store.remove_tag(tag)?;
                println!("untagged {}", tag);
                continue;
            }
        }
        // Linux containers' and builds' disks are backed by the image's disk.
        let _users = if vm::is_linux_image(&record.config) {
            Some(lock_unused_image_disk(store, &record)?)
        } else {
            None
        };
        for tag in &tags {
            store.remove_tag(tag)?;
        }
        store.remove_image(&record.digest)?;
        println!("deleted {}", record.short_digest());
    }
    Ok(())
}

pub struct RunCommand {
    pub detach: bool,
    pub name: Option<String>,
    pub rm: bool,
    pub env: Vec<String>,
    pub env_files: Vec<PathBuf>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub entrypoint: Option<String>,
    pub volumes: Vec<String>,
    pub allow_foreign: bool,
    pub vm: crate::vm::VmOptions,
    pub image: String,
    pub command: Vec<String>,
    pub create_only: bool,
}

pub fn run(store: &Store, args: RunCommand) -> Result<i32> {
    store.ensure()?;
    let image = store.resolve_image(&args.image)?;
    let env = parse_env(&args.env, &args.env_files)?;
    let mounts = args
        .volumes
        .iter()
        .map(|value| parse_mount(value))
        .collect::<Result<Vec<_>>>()?;
    let entrypoint = args.entrypoint.map(|value| vec![value]);
    let options = CreateOptions {
        name: args.name,
        user_args: args.command,
        env,
        workdir: args.workdir,
        user: args.user,
        entrypoint,
        mounts,
        auto_remove: args.rm,
        allow_foreign: args.allow_foreign,
        vm: args.vm,
    };
    let state = container::create_container(store, &image, &options)?;
    if args.create_only {
        println!("{}", state.id);
        return Ok(0);
    }
    let state = container::start_container(store, &state.id, args.detach)?;
    if args.detach {
        if state.status == "exited" || state.status == "stopped" {
            if let Some(error) = &state.error {
                eprintln!("kire: {}", error);
            }
            return Ok(state.exit_code.unwrap_or(125));
        }
        println!("{}", state.id);
        return Ok(0);
    }
    if let Some(error) = &state.error {
        eprintln!("kire: {}", error);
    }
    Ok(state.exit_code.unwrap_or(0))
}

pub fn start(store: &Store, containers: &[String]) -> Result<()> {
    for target in containers {
        let state = container::start_container(store, target, true)?;
        if state.status == "running" {
            println!("{}", state.id);
        } else {
            if let Some(error) = &state.error {
                eprintln!("kire: {}", error);
            }
            println!("{}", state.id);
        }
    }
    Ok(())
}

pub fn stop(store: &Store, containers: &[String], timeout: u64) -> Result<()> {
    for target in containers {
        let state = container::stop_container(store, target, timeout)?;
        println!("{}", state.name);
    }
    Ok(())
}

pub fn restart(store: &Store, containers: &[String], timeout: u64) -> Result<()> {
    for target in containers {
        let _ = container::stop_container(store, target, timeout)?;
        let state = container::start_container(store, target, true)?;
        println!("{}", state.name);
    }
    Ok(())
}

pub fn ps(store: &Store, all: bool, quiet: bool) -> Result<()> {
    let states = container::list_states(store)?;
    let filtered: Vec<_> = states
        .into_iter()
        .filter(|(_, state)| all || state.status == "running")
        .collect();
    if quiet {
        for (_, state) in filtered {
            println!("{}", state.id);
        }
        return Ok(());
    }
    println!(
        "{:<16} {:<16} {:<22} {:<12} NAMES",
        "CONTAINER ID", "IMAGE", "COMMAND", "STATUS"
    );
    for (dir, state) in filtered {
        let spec = util::read_json::<serde_json::Value>(&container::config_path(&dir))
            .unwrap_or_else(|_| json!({}));
        let args = spec
            .get("process")
            .and_then(|process| process.get("args"))
            .and_then(|args| args.as_array())
            .map(|args| {
                args.iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let command = if args.len() > 20 {
            format!("{}...", &args[..20])
        } else {
            args
        };
        let image = store
            .tags_for(&state.image_digest)
            .ok()
            .and_then(|tags| tags.into_iter().next())
            .unwrap_or_else(|| {
                state
                    .image_digest
                    .strip_prefix("sha256:")
                    .map(|value| value[..value.len().min(12)].to_string())
                    .unwrap_or_else(|| state.image_digest.clone())
            });
        let status = match state.status.as_str() {
            "running" => "Up".to_string(),
            "created" => "Created".to_string(),
            "stopped" => "Stopped".to_string(),
            _ => format!(
                "Exited ({}) {}",
                state.exit_code.unwrap_or(0),
                util::format_age(
                    state
                        .finished_at
                        .as_deref()
                        .and_then(parse_rfc3339_unix)
                        .unwrap_or(state.created_unix)
                )
            ),
        };
        println!(
            "{:<16} {:<16} {:<22} {:<12} {}",
            &state.id[..state.id.len().min(12)],
            image,
            command,
            status,
            state.name
        );
    }
    Ok(())
}

pub fn rm(store: &Store, containers: &[String], force: bool) -> Result<()> {
    for target in containers {
        container::remove_container(store, target, force)?;
        println!("{}", target);
    }
    Ok(())
}

pub fn exec(
    store: &Store,
    container_id: &str,
    command: Vec<String>,
    env: Vec<String>,
    workdir: Option<String>,
    user: Option<String>,
    interactive: bool,
    tty: bool,
) -> Result<i32> {
    if command.is_empty() {
        bail!("exec requires a command");
    }
    let env = parse_env(&env, &[])?;
    container::exec_container(
        store,
        container_id,
        command,
        env,
        workdir,
        user,
        interactive,
        tty,
    )
}

pub fn logs(store: &Store, container_id: &str, follow: bool) -> Result<()> {
    container::logs(store, container_id, follow)
}

pub fn inspect(store: &Store, targets: &[String]) -> Result<()> {
    let mut values = Vec::new();
    for target in targets {
        if let Ok(value) = container::inspect_container(store, target) {
            values.push(value);
            continue;
        }
        let image = store.resolve_image(target)?;
        values.push(serde_json::to_value(&image)?);
    }
    println!("{}", serde_json::to_string_pretty(&values)?);
    Ok(())
}

pub fn build(
    store: &Store,
    context: &Path,
    tag: Option<String>,
    containerfile: Option<PathBuf>,
    build_args: &[String],
    no_pull: bool,
) -> Result<()> {
    let mut args = BTreeMap::new();
    for item in build_args {
        let (key, value) = item
            .split_once('=')
            .with_context(|| format!("--build-arg must be KEY=VALUE: {item}"))?;
        args.insert(key.to_string(), value.to_string());
    }
    let options = BuildOptions {
        tag,
        containerfile,
        build_args: args,
        no_pull,
    };
    let record = build::build(store, context, &options)?;
    println!("{}", record.digest);
    println!("built {} ({})", record.short_digest(), record.platform());
    Ok(())
}

pub fn import(store: &Store, file: &Path, reference: &str) -> Result<()> {
    store.ensure()?;
    let staging = store
        .tmp_dir()
        .join(format!("import-{}", util::random_hex(8)));
    let _cleanup = Cleanup(staging.clone());
    fs::create_dir_all(&staging)?;
    layer::apply_layer(&staging, file, "tar")?;
    let mut config = ImageConfig {
        created: Some(util::now_rfc3339()),
        architecture: "amd64".to_string(),
        os: "haiku".to_string(),
        ..ImageConfig::default()
    };
    config.config.cmd = Some(vec!["/boot/system/bin/sh".to_string()]);
    config.config.working_dir = "/boot/home".to_string();
    config.config.env = vec!["PATH=/boot/system/bin:/bin".to_string()];
    let history = vec![History {
        created: Some(util::now_rfc3339()),
        created_by: Some(format!("kire import {}", file.display())),
        author: None,
        comment: None,
        empty_layer: None,
    }];
    let tag = ImageReference::parse(reference)?.canonical_name();
    let record = store.create_single_layer_image(Some(&tag), &staging, config, history)?;
    println!("{}", record.digest);
    println!("imported {} as {}", file.display(), tag);
    Ok(())
}

pub fn export(store: &Store, reference: &str, file: &Path, gzip: bool) -> Result<()> {
    let image = store.resolve_image(reference)?;
    if crate::store::is_vm_image(&image.config) {
        bail!("export of Linux images is not supported (their files live in a VM disk); use `kire save`");
    }
    let rootfs_dir = store.image_rootfs(&image.digest)?;
    let temp = store
        .tmp_dir()
        .join(format!("export-{}.tar", util::random_hex(8)));
    layer::create_full_layer(&rootfs_dir, &temp)?;
    if gzip {
        layer::gzip_file(&temp, file)?;
        let _ = fs::remove_file(&temp);
    } else {
        fs::rename(&temp, file).or_else(|_| {
            fs::copy(&temp, file)?;
            fs::remove_file(&temp)
        })?;
    }
    println!("exported {} to {}", image.short_digest(), file.display());
    Ok(())
}

pub fn save(store: &Store, reference: &str, output: &Path) -> Result<()> {
    let image = store.resolve_image(reference)?;
    let layout = serde_json::to_vec(&json!({"imageLayoutVersion": "1.0.0"}))?;
    let index = serde_json::to_vec_pretty(&json!({
        "schemaVersion": 2,
        "mediaType": MEDIA_TYPE_OCI_INDEX,
        "manifests": [{
            "mediaType": if image.media_type.is_empty() { MEDIA_TYPE_OCI_MANIFEST } else { &image.media_type },
            "digest": &image.digest,
            "size": fs::metadata(store.blob_path(&image.digest)?)?.len(),
            "platform": {
                "architecture": &image.config.architecture,
                "os": &image.config.os,
            }
        }],
    }))?;

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::File::create(output)?;
    let mut builder = tar::Builder::new(file);
    layer::write_bytes_layer_entry(&mut builder, Path::new("oci-layout"), &layout)?;
    layer::write_bytes_layer_entry(&mut builder, Path::new("index.json"), &index)?;

    let mut blobs = vec![image.digest.clone(), image.config_digest.clone()];
    blobs.extend(image.manifest.layers.iter().map(|layer| layer.digest.clone()));
    for digest in blobs {
        let hex = util::digest_hex(&digest)?;
        let path = store.blob_path(&digest)?;
        layer::write_file_layer_entry(
            &mut builder,
            Path::new(&format!("blobs/sha256/{hex}")),
            &path,
        )?;
    }
    builder.finish()?;
    println!("saved {} to {}", image.short_digest(), output.display());
    Ok(())
}

pub fn load(store: &Store, input: &Path, tag: Option<String>) -> Result<()> {
    store.ensure()?;
    let staging = store
        .tmp_dir()
        .join(format!("load-{}", util::random_hex(8)));
    let _cleanup = Cleanup(staging.clone());
    fs::create_dir_all(&staging)?;
    layer::apply_layer(&staging, input, "tar")?;

    let index: serde_json::Value =
        util::read_json(&staging.join("index.json")).context("input is not an OCI layout archive")?;
    let descriptors = index
        .get("manifests")
        .and_then(|value| value.as_array())
        .context("OCI layout index has no manifests")?;
    let descriptor = descriptors
        .first()
        .context("OCI layout index is empty")?;
    let digest = descriptor
        .get("digest")
        .and_then(|value| value.as_str())
        .context("manifest descriptor has no digest")?;
    let hex = util::digest_hex(digest)?;
    let manifest_bytes = fs::read(staging.join("blobs/sha256").join(hex))
        .with_context(|| format!("missing manifest blob {digest}"))?;
    let manifest: crate::oci::OciManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_hex = util::digest_hex(&manifest.config.digest)?;
    let config_digest = format!("sha256:{config_hex}");
    let config_bytes = fs::read(staging.join("blobs/sha256").join(config_hex))?;
    let config: ImageConfig = serde_json::from_slice(&config_bytes)?;

    for layer_desc in &manifest.layers {
        let hex = util::digest_hex(&layer_desc.digest)?;
        let source = staging.join("blobs/sha256").join(hex);
        store.put_blob_file(&layer_desc.digest, &source)?;
    }
    store.put_blob_file(&manifest.config.digest, &staging.join("blobs/sha256").join(config_hex))?;
    store.put_blob_bytes(digest, &manifest_bytes)?;

    let rootfs_staging = staging.join("rootfs");
    // Linux layers are unpacked by the VM, never on the host.
    let unpack = !crate::store::is_vm_image(&config);
    let mut size = config_bytes.len() as u64;
    for layer_desc in &manifest.layers {
        let blob = store.blob_path(&layer_desc.digest)?;
        size += fs::metadata(&blob).map(|m| m.len()).unwrap_or(layer_desc.size);
        if unpack {
            layer::apply_layer(&rootfs_staging, &blob, &layer_desc.media_type)?;
        }
    }
    let record = ImageRecord {
        digest: digest.to_string(),
        media_type: descriptor
            .get("mediaType")
            .and_then(|value| value.as_str())
            .unwrap_or(MEDIA_TYPE_OCI_MANIFEST)
            .to_string(),
        manifest,
        config_digest,
        config,
        created: util::now_rfc3339(),
        size,
    };
    store.save_image(
        &record,
        &manifest_bytes,
        &config_bytes,
        unpack.then_some(rootfs_staging.as_path()),
    )?;
    let tag = tag.unwrap_or_else(|| format!("loaded:{}", record.short_digest()));
    let tag = ImageReference::parse(&tag)?.canonical_name();
    store.upsert_tag(&tag, &record.digest)?;
    let _ = fs::remove_dir_all(&staging);
    println!("loaded {} as {}", record.short_digest(), tag);
    Ok(())
}

fn config_hex_to_digest(hex: &str) -> String {
    format!("sha256:{hex}")
}

pub fn info(store: &Store) -> Result<()> {
    let images = store.list_images()?.len();
    let containers = container::list_states(store)?.len();
    println!("kire {}", env!("CARGO_PKG_VERSION"));
    println!("  OS:           {}", std::env::consts::OS);
    println!("  Arch:         {}", std::env::consts::ARCH);
    println!("  Store:        {}", store.root.display());
    println!("  Auth file:    {}", auth::auth_file_path().display());
    println!("  Images:       {images}");
    println!("  Containers:   {containers}");
    let dev_filter = if rootfs::dev_filter_enabled(&store.tmp_dir()) {
        "filtered"
    } else {
        "unfiltered"
    };
    let team_jail = if jail::team_jail_supported() {
        "available"
    } else {
        "unavailable"
    };
    println!("  Team jails:   {team_jail}");
    println!(
        "  Isolation:    chroot (native Haiku), bindfs /dev ({dev_filter}), \
         no namespaces or cgroups"
    );
    match vm::Arch::host() {
        Some(arch) => {
            let local = vm::local_kit(store, arch);
            let kit_version = match &local {
                Ok(Some(kit)) => kit.version.clone(),
                _ => vm::VMKIT_VERSION.to_string(),
            };
            let kit = match local {
                Ok(Some(kit)) => format!("{} ({})", kit.version, kit.dir.display()),
                Ok(None) => format!("{} (not downloaded; kire vm fetch)", vm::VMKIT_VERSION),
                Err(err) => format!("{err:#}"),
            };
            let qemu_path = vm::find_qemu(arch);
            let volumes = match &qemu_path {
                Some(path) => match vm::volume_sharing(path, &kit_version) {
                    crate::vmvol::Sharing::Live => "live (9p), read-write or :ro".to_string(),
                    crate::vmvol::Sharing::Copy(why) => format!("read-only copies ({why})"),
                },
                None => "-".to_string(),
            };
            let qemu = qemu_path
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| format!("qemu-system-{} not found", arch.qemu_name()));
            println!("  Linux images: in a VM per container (linux/{})", arch.oci_name());
            println!("  VM kit:       {kit}");
            println!("  Accelerator:  {}", vm::detect_accel(arch).name());
            println!("  QEMU:         {qemu}");
            println!("  Volumes:      {volumes}");
        }
        None => println!("  Linux images: unsupported on this architecture"),
    }
    Ok(())
}

pub fn vm_fetch(store: &Store) -> Result<()> {
    let arch = vm::Arch::host().context("Linux images need an x86_64 or aarch64 host")?;
    let kit = vm::fetch_kit(store, arch)?;
    println!("VM kit {} in {}", kit.version, kit.dir.display());
    Ok(())
}

/// Lock a Linux image's disk against new users (a container being created,
/// a build) and check that no container uses it. Hold the lock while
/// deleting the disk.
fn lock_unused_image_disk(store: &Store, image: &ImageRecord) -> Result<vm::FileLock> {
    let in_use = |store: &Store| -> Result<()> {
        if let Some((_, state)) = container::list_states(store)?
            .into_iter()
            .find(|(_, state)| state.is_vm() && state.image_digest == image.digest)
        {
            bail!(
                "image {} is used by container {}; remove the container first",
                image.short_digest(),
                state.name
            );
        }
        Ok(())
    };
    // Name the container if there is one ...
    in_use(store)?;
    let disk = vm::image_disk_path(store, &image.digest)?;
    let users = vmrun::image_disk_users_lock(&disk);
    let lock = vm::FileLock::try_exclusive(&users)?.with_context(|| {
        format!(
            "image {} is in use by another kire (a build or a container being created)",
            image.short_digest()
        )
    })?;
    // ... and check again under the lock: a container being created holds
    // it until its state is saved.
    in_use(store)?;
    Ok(lock)
}

pub fn vm_prune(store: &Store) -> Result<()> {
    let mut freed = 0u64;
    let size = |path: &Path| fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    for image in store.list_images()? {
        if !vm::is_linux_image(&image.config) {
            continue;
        }
        let disk = vm::image_disk_path(store, &image.digest)?;
        // Unfinished disks of interrupted unpacks, unless one is running.
        let leftovers = vmrun::image_disk_leftovers(&disk);
        if !leftovers.is_empty() {
            if let Some(_making) = vmrun::try_lock_image_disk_making(&disk)? {
                for leftover in leftovers {
                    freed += size(&leftover);
                    let _ = fs::remove_file(&leftover);
                }
            }
        }
        if !disk.is_file() {
            continue;
        }
        let Ok(_lock) = lock_unused_image_disk(store, &image) else {
            continue;
        };
        freed += size(&disk);
        fs::remove_file(&disk).with_context(|| format!("removing {}", disk.display()))?;
        println!("deleted disk of {}", image.short_digest());
    }
    // Work directories of unpack and build VMs whose kire was killed.
    if let Ok(entries) = fs::read_dir(store.tmp_dir()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if !vmrun::TEMP_DIR_PREFIXES.iter().any(|p| name.starts_with(p))
                || !path.join(vmrun::TEMP_DIR_LOCK).is_file()
            {
                continue;
            }
            if let Ok(Some(_lock)) = vm::FileLock::try_exclusive(&path.join(vmrun::TEMP_DIR_LOCK)) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
    println!("freed {}", util::human_size(freed));
    Ok(())
}

fn parse_env(values: &[String], files: &[PathBuf]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for file in files {
        let content = fs::read_to_string(file)
            .with_context(|| format!("reading env file {}", file.display()))?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                out.push((key.to_string(), value.to_string()));
            }
        }
    }
    for item in values {
        if let Some((key, value)) = item.split_once('=') {
            out.push((key.to_string(), value.to_string()));
        } else if let Ok(value) = std::env::var(item) {
            out.push((item.clone(), value));
        } else {
            bail!("environment variable {} is not set", item);
        }
    }
    Ok(out)
}

fn parse_mount(value: &str) -> Result<MountSpec> {
    let parts: Vec<&str> = value.splitn(3, ':').collect();
    if parts.len() < 2 {
        bail!("volume must be HOST:CONTAINER[:ro]: {value}");
    }
    let source = parts[0];
    let target = parts[1];
    if source.is_empty() || target.is_empty() {
        bail!("volume must be HOST:CONTAINER[:ro]: {value}");
    }
    if !target.starts_with('/') {
        bail!("container mount target must be absolute: {target}");
    }
    if target == "/" || target == "/dev" || target.starts_with("/dev/") {
        bail!("refusing to bind-mount over {target}");
    }
    let mut readonly = false;
    if let Some(flags) = parts.get(2) {
        for flag in flags.split(',') {
            match flag.trim() {
                "ro" | "readonly" => readonly = true,
                "rw" | "readwrite" | "" => {}
                other => bail!("unknown volume option: {other}"),
            }
        }
    }
    let source_path = fs::canonicalize(source)
        .with_context(|| format!("volume source does not exist: {source}"))?;
    if !source_path.is_dir() {
        bail!("volume source must be a directory: {source}");
    }
    Ok(MountSpec {
        source: source_path.to_string_lossy().to_string(),
        target: target.to_string(),
        readonly,
    })
}

fn parse_rfc3339_unix(value: &str) -> Option<u64> {
    // Small parser for the `YYYY-MM-DDTHH:MM:SSZ` strings this program writes.
    let date = value.get(0..10)?;
    let time = value.get(11..19)?;
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let mut parts = time.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let second: i64 = parts.next()?.parse().ok()?;
    Some(civil_to_unix(year, month, day, hour, minute, second) as u64)
}

fn civil_to_unix(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + hour * 3600 + minute * 60 + second
}

pub fn image_layer_size(store: &Store, image: &ImageRecord) -> u64 {
    image
        .manifest
        .layers
        .iter()
        .map(|layer| {
            fs::metadata(store.blob_path(&layer.digest).unwrap_or_default())
                .map(|meta| meta.len())
                .unwrap_or(layer.size)
        })
        .sum()
}
