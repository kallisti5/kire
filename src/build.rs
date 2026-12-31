use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::layer;
use crate::oci::{
    Descriptor, History, OciManifest, RootFs,
    MEDIA_TYPE_OCI_CONFIG, MEDIA_TYPE_OCI_LAYER_GZIP, MEDIA_TYPE_OCI_MANIFEST,
};
use crate::reference::ImageReference;
use crate::registry::RegistryClient;
use crate::rootfs;
use crate::runtime::{self, SpawnRequest};
use crate::store::{ImageRecord, Store};
use crate::util;
use crate::vmbuild::{LinuxBuild, NewLayer};

#[derive(Clone, Debug, Default)]
pub struct BuildOptions {
    pub tag: Option<String>,
    pub containerfile: Option<PathBuf>,
    pub build_args: BTreeMap<String, String>,
    pub no_pull: bool,
}

struct BuildDirGuard(PathBuf);

impl Drop for BuildDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Debug)]
struct Instruction {
    name: String,
    args: String,
    line: usize,
}

pub fn build(store: &Store, context: &Path, options: &BuildOptions) -> Result<ImageRecord> {
    store.ensure()?;
    let context = fs::canonicalize(context)
        .with_context(|| format!("opening build context {}", context.display()))?;
    if !context.is_dir() {
        bail!("build context is not a directory: {}", context.display());
    }
    let containerfile = match &options.containerfile {
        Some(path) => path.clone(),
        None => {
            let mut found = None;
            for name in ["Containerfile", "Dockerfile"] {
                let candidate = context.join(name);
                if candidate.is_file() {
                    found = Some(candidate);
                    break;
                }
            }
            found.with_context(|| {
                format!(
                    "no Containerfile or Dockerfile in {}",
                    context.display()
                )
            })?
        }
    };
    let instructions = parse_containerfile(&containerfile)?;
    let from_count = instructions
        .iter()
        .filter(|instruction| instruction.name == "FROM")
        .count();
    if from_count == 0 {
        bail!("{} has no FROM instruction", containerfile.display());
    }
    if from_count > 1 {
        bail!("multi-stage builds are not supported yet (multiple FROM lines)");
    }
    let from = instructions
        .iter()
        .find(|instruction| instruction.name == "FROM")
        .with_context(|| format!("{} has no FROM instruction", containerfile.display()))?;
    let from_words = shell_words(&from.args)?;
    let from_ref = from_words
        .iter()
        .find(|word| !word.starts_with("--"))
        .with_context(|| "FROM instruction has no image")?;
    let base = match store.resolve_image(from_ref) {
        Ok(image) => image,
        Err(_) if !options.no_pull => {
            let reference = ImageReference::parse(from_ref)?;
            let (username, password) = crate::auth::credentials(&reference.registry)?
                .map(|(username, password)| (Some(username), Some(password)))
                .unwrap_or((None, None));
            let client = RegistryClient::new(false, username, password);
            client.pull(store, &reference, None)?
        }
        Err(err) => return Err(err),
    };

    let build_id = util::random_hex(8);
    let build_dir = store.build_dir().join(&build_id);
    let _build_guard = BuildDirGuard(build_dir.clone());
    let rootfs_dir = build_dir.join("rootfs");
    let work_dir = build_dir.join("work");
    fs::create_dir_all(&work_dir)?;
    // Linux images: layers stay packed; RUN steps run in a VM (vmbuild.rs).
    let linux = crate::store::is_vm_image(&base.config);
    let mut vm_build = if linux {
        Some(LinuxBuild::new(store, &base, build_dir.join("vm"))?)
    } else {
        rootfs::copy_tree(&store.image_rootfs(&base.digest)?, &rootfs_dir)?;
        None
    };

    let mut config = base.config.clone();
    let mut env = config
        .config
        .env
        .iter()
        .filter_map(|item| item.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect::<BTreeMap<_, _>>();
    let mut workdir = if config.config.working_dir.is_empty() {
        if config.os == "haiku" {
            "/boot/home".to_string()
        } else {
            "/".to_string()
        }
    } else {
        config.config.working_dir.clone()
    };
    let mut entrypoint = config.config.entrypoint.clone();
    let mut cmd = config.config.cmd.clone();
    let mut user = config.config.user.clone();
    let mut shell_set = config.config.shell.is_some();
    let default_shell = if linux { "/bin/sh" } else { "/boot/system/bin/sh" };
    let mut shell = config
        .config
        .shell
        .clone()
        .unwrap_or_else(|| vec![default_shell.to_string(), "-c".to_string()]);
    let mut labels = config.config.labels.clone().unwrap_or_default();
    let mut exposed = config.config.exposed_ports.clone().unwrap_or_default();
    let mut volumes = config.config.volumes.clone().unwrap_or_default();
    let mut arg_values = options.build_args.clone();
    let mut new_layers: Vec<Descriptor> = Vec::new();
    let mut new_diff_ids: Vec<String> = Vec::new();
    let mut history: Vec<History> = config.history.clone();

    for instruction in &instructions {
        match instruction.name.as_str() {
            "FROM" => {}
            "ARG" => {
                for word in shell_words(&instruction.args)? {
                    let (key, value) = word
                        .split_once('=')
                        .map(|(key, value)| (key.to_string(), Some(value.to_string())))
                        .unwrap_or((word, None));
                    if let Some(value) = value {
                        arg_values.entry(key).or_insert(value);
                    }
                }
                history.push(empty_history(format!("ARG {}", instruction.args)));
            }
            "ENV" => {
                let pairs = parse_env(&instruction.args, &arg_values, &env)?;
                for (key, value) in pairs {
                    env.insert(key, value);
                }
                history.push(empty_history(format!("ENV {}", instruction.args)));
            }
            "WORKDIR" => {
                let value = expand(instruction.args.trim(), &arg_values, &env);
                workdir = if value.starts_with('/') {
                    value
                } else {
                    Path::new(&workdir).join(value).to_string_lossy().to_string()
                };
                // Linux: the guest creates a missing working directory itself.
                if vm_build.is_none() {
                    layer::ensure_dir(&rootfs_dir, Path::new(workdir.trim_start_matches('/')))
                        .with_context(|| format!("creating WORKDIR {workdir}"))?;
                }
                history.push(empty_history(format!("WORKDIR {workdir}")));
            }
            "USER" => {
                user = expand(instruction.args.trim(), &arg_values, &env);
                config.config.user = user.clone();
                history.push(empty_history(format!("USER {user}")));
            }
            "CMD" => {
                cmd = Some(parse_command(
                    &instruction.args,
                    &shell,
                    &arg_values,
                    &env,
                )?);
                history.push(empty_history("CMD".to_string()));
            }
            "ENTRYPOINT" => {
                entrypoint = Some(parse_command(
                    &instruction.args,
                    &shell,
                    &arg_values,
                    &env,
                )?);
                history.push(empty_history("ENTRYPOINT".to_string()));
            }
            "SHELL" => {
                shell = parse_json_array(&instruction.args)?.with_context(|| {
                    "SHELL must use JSON array syntax, e.g. [\"/bin/sh\", \"-c\"]"
                })?;
                shell_set = true;
                history.push(empty_history("SHELL".to_string()));
            }
            "LABEL" => {
                for word in shell_words(&instruction.args)? {
                    if let Some((key, value)) = word.split_once('=') {
                        labels.insert(
                            key.to_string(),
                            expand(value, &arg_values, &env),
                        );
                    }
                }
                history.push(empty_history("LABEL".to_string()));
            }
            "EXPOSE" => {
                for word in shell_words(&instruction.args)? {
                    exposed.insert(word, serde_json::json!({}));
                }
                history.push(empty_history("EXPOSE".to_string()));
            }
            "VOLUME" => {
                let values = parse_json_array(&instruction.args)?
                    .unwrap_or(shell_words(&instruction.args)?);
                for value in values {
                    volumes.insert(value, serde_json::json!({}));
                }
                history.push(empty_history("VOLUME".to_string()));
            }
            "RUN" => {
                let argv = if let Some(argv) = parse_json_array(&instruction.args)? {
                    argv
                } else {
                    let mut argv = shell.clone();
                    argv.push(expand(
                        instruction.args.trim(),
                        &arg_values,
                        &env,
                    ));
                    argv
                };
                let created_by = format!("RUN {}", instruction.args.trim());
                if let Some(vm_build) = &mut vm_build {
                    let env_pairs = merge_env(&env, &arg_values, true);
                    let layer = vm_build
                        .run(store, argv, env_pairs, &workdir, &user)
                        .with_context(|| {
                            format!("RUN failed at line {}: {}", instruction.line, instruction.args)
                        })?;
                    match layer {
                        Some(layer) => push_layer(
                            layer,
                            created_by,
                            &mut new_layers,
                            &mut new_diff_ids,
                            &mut history,
                        ),
                        None => history.push(empty_history(created_by)),
                    }
                    continue;
                }
                let before = layer::snapshot(&rootfs_dir)?;
                let env_pairs = merge_env(&env, &arg_values, false);
                let (uid, gid) = crate::container::parse_user(&user)?;
                let request = SpawnRequest {
                    rootfs: rootfs_dir.clone(),
                    argv,
                    env: env_pairs,
                    cwd: workdir.clone(),
                    uid,
                    gid,
                    detached: false,
                    log_path: None,
                    setsid: false,
                    team_jail: false,
                };
                let status = runtime::run_in_rootfs(&request)
                    .with_context(|| format!("RUN failed at line {}", instruction.line))?;
                if !status.success() {
                    bail!(
                        "RUN failed at line {} with {}: {}",
                        instruction.line,
                        status,
                        instruction.args
                    );
                }
                let after = layer::snapshot(&rootfs_dir)?;
                commit_layer(
                    store,
                    &rootfs_dir,
                    &work_dir,
                    &before,
                    &after,
                    created_by,
                    &mut new_layers,
                    &mut new_diff_ids,
                    &mut history,
                )?;
            }
            "COPY" | "ADD" => {
                if let Some(vm_build) = &mut vm_build {
                    let (flags, words) = parse_copy_flags(&instruction.args)?;
                    let layer = copy_linux(vm_build, store, &context, &workdir, &flags, &words, &arg_values, &env)
                        .with_context(|| {
                            format!("{} failed at line {}", instruction.name, instruction.line)
                        })?;
                    push_layer(
                        layer,
                        format!("{} {}", instruction.name, instruction.args.trim()),
                        &mut new_layers,
                        &mut new_diff_ids,
                        &mut history,
                    );
                    continue;
                }
                let words = parse_copy_words(&instruction.args)?;
                let before = layer::snapshot(&rootfs_dir)?;
                copy_into_rootfs(
                    &context,
                    &rootfs_dir,
                    &workdir,
                    &words,
                    &arg_values,
                    &env,
                )
                .with_context(|| format!("{} failed at line {}", instruction.name, instruction.line))?;
                let after = layer::snapshot(&rootfs_dir)?;
                commit_layer(
                    store,
                    &rootfs_dir,
                    &work_dir,
                    &before,
                    &after,
                    format!("{} {}", instruction.name, instruction.args.trim()),
                    &mut new_layers,
                    &mut new_diff_ids,
                    &mut history,
                )?;
            }
            "ONBUILD" | "HEALTHCHECK" | "STOPSIGNAL" => {
                eprintln!(
                    "kire: ignoring {} at line {}",
                    instruction.name, instruction.line
                );
                history.push(empty_history(format!("{} {}", instruction.name, instruction.args)));
            }
            other => bail!("unsupported Containerfile instruction {other} at line {}", instruction.line),
        }
    }

    config.config.env = env
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    config.config.working_dir = workdir;
    config.config.entrypoint = entrypoint;
    config.config.cmd = cmd;
    config.config.user = user;
    // Haiku images always record SHELL (as before Linux support); Linux
    // ones only when set, like Docker.
    config.config.shell = if shell_set || !linux { Some(shell) } else { None };
    config.config.labels = if labels.is_empty() { None } else { Some(labels) };
    config.config.exposed_ports = if exposed.is_empty() { None } else { Some(exposed) };
    config.config.volumes = if volumes.is_empty() { None } else { Some(volumes) };
    config.history = history;
    config.created = Some(util::now_rfc3339());
    config.rootfs = RootFs {
        fs_type: "layers".to_string(),
        diff_ids: {
            let mut ids = config.rootfs.diff_ids.clone();
            ids.extend(new_diff_ids);
            ids
        },
    };
    if config.os.is_empty() {
        config.os = "haiku".to_string();
    }
    if config.architecture.is_empty() {
        config.architecture = "amd64".to_string();
    }

    let config_bytes = serde_json::to_vec_pretty(&config)?;
    let config_digest = util::sha256_bytes(&config_bytes);
    store.put_blob_bytes(&config_digest, &config_bytes)?;

    let mut layers = base.manifest.layers.clone();
    layers.extend(new_layers);
    let manifest = OciManifest {
        schema_version: 2,
        media_type: Some(MEDIA_TYPE_OCI_MANIFEST.to_string()),
        config: Descriptor::new(
            MEDIA_TYPE_OCI_CONFIG,
            config_digest.clone(),
            config_bytes.len() as u64,
        ),
        layers: layers.clone(),
        annotations: None,
        subject: None,
        artifact_type: None,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_digest = util::sha256_bytes(&manifest_bytes);
    store.put_blob_bytes(&manifest_digest, &manifest_bytes)?;

    let size = layers.iter().map(|layer| layer.size).sum::<u64>() + config_bytes.len() as u64;
    let record = ImageRecord {
        digest: manifest_digest.clone(),
        media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
        manifest,
        config_digest,
        config,
        created: util::now_rfc3339(),
        size,
    };
    let staging = if linux { None } else { Some(rootfs_dir.as_path()) };
    store.save_image(&record, &manifest_bytes, &config_bytes, staging)?;
    if let Some(tag) = &options.tag {
        store.upsert_tag(tag, &manifest_digest)?;
    }
    let _ = fs::remove_dir_all(&build_dir);
    Ok(record)
}

fn push_layer(
    layer: NewLayer,
    created_by: String,
    new_layers: &mut Vec<Descriptor>,
    new_diff_ids: &mut Vec<String>,
    history: &mut Vec<History>,
) {
    new_layers.push(layer.descriptor);
    new_diff_ids.push(layer.diff_id);
    history.push(History {
        created: Some(util::now_rfc3339()),
        created_by: Some(created_by),
        author: None,
        comment: None,
        empty_layer: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn copy_linux(
    vm_build: &mut LinuxBuild,
    store: &Store,
    context: &Path,
    workdir: &str,
    flags: &[String],
    words: &[String],
    build_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<NewLayer> {
    let destination = expand(words.last().unwrap(), build_args, env);
    let destination = if destination.starts_with('/') {
        destination
    } else {
        // Keep a trailing '/': it means "into this directory".
        let slash = if destination.ends_with('/') { "/" } else { "" };
        format!(
            "{}{slash}",
            Path::new(workdir).join(&destination).to_string_lossy().trim_end_matches('/')
        )
    };
    let mut sources = Vec::new();
    for source in &words[..words.len() - 1] {
        sources.push(resolve_context_path(context, &expand(source, build_args, env))?);
    }
    let flags: Vec<String> = flags.iter().map(|flag| expand(flag, build_args, env)).collect();
    vm_build.copy(store, &sources, &destination, &flags)
}

fn commit_layer(
    store: &Store,
    rootfs_dir: &Path,
    work_dir: &Path,
    before: &layer::Snapshot,
    after: &layer::Snapshot,
    created_by: String,
    new_layers: &mut Vec<Descriptor>,
    new_diff_ids: &mut Vec<String>,
    history: &mut Vec<History>,
) -> Result<()> {
    let changes = layer::diff(before, after);
    if changes.added_or_changed.is_empty() && changes.deleted.is_empty() {
        history.push(empty_history(created_by));
        return Ok(());
    }
    let tar_path = work_dir.join(format!("layer-{}.tar", util::random_hex(8)));
    layer::create_diff_layer(rootfs_dir, before, after, &tar_path)?;
    let (digest, diff_id, size) = store.store_layer_tar(&tar_path)?;
    new_layers.push(Descriptor::new(
        MEDIA_TYPE_OCI_LAYER_GZIP,
        digest,
        size,
    ));
    new_diff_ids.push(diff_id);
    history.push(History {
        created: Some(util::now_rfc3339()),
        created_by: Some(created_by),
        author: None,
        comment: None,
        empty_layer: None,
    });
    Ok(())
}

fn empty_history(created_by: String) -> History {
    History {
        created: Some(util::now_rfc3339()),
        created_by: Some(created_by),
        author: None,
        comment: None,
        empty_layer: Some(true),
    }
}

fn parse_containerfile(path: &Path) -> Result<Vec<Instruction>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    let mut logical_lines: Vec<(usize, String)> = Vec::new();
    let mut pending = String::new();
    let mut start_line = 0;
    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim_end();
        if pending.is_empty() {
            start_line = line_number;
        }
        if let Some(stripped) = line.strip_suffix('\\') {
            pending.push_str(stripped);
            pending.push(' ');
            continue;
        }
        if !pending.is_empty() {
            pending.push_str(line);
            logical_lines.push((start_line, pending.trim().to_string()));
            pending.clear();
        } else {
            logical_lines.push((line_number, line.trim().to_string()));
        }
    }
    if !pending.is_empty() {
        logical_lines.push((start_line, pending.trim().to_string()));
    }

    let mut instructions = Vec::new();
    for (line_number, line) in logical_lines {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").to_ascii_uppercase();
        let args = parts.next().unwrap_or("").trim().to_string();
        if name.is_empty() {
            continue;
        }
        instructions.push(Instruction {
            name,
            args,
            line: line_number,
        });
    }
    Ok(instructions)
}

fn parse_env(
    args: &str,
    build_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>> {
    let words = shell_words(args)?;
    if words.is_empty() {
        bail!("ENV needs at least one assignment");
    }
    let mut out = Vec::new();
    if !words[0].contains('=') {
        let key = words[0].clone();
        let value = words[1..].join(" ");
        out.push((key, expand(&value, build_args, env)));
        return Ok(out);
    }
    for word in words {
        let (key, value) = word
            .split_once('=')
            .with_context(|| format!("ENV assignment without '=': {word}"))?;
        out.push((key.to_string(), expand(value, build_args, env)));
    }
    Ok(out)
}

fn parse_command(
    args: &str,
    shell: &[String],
    build_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    if let Some(mut array) = parse_json_array(args)? {
        for item in &mut array {
            *item = expand(item, build_args, env);
        }
        return Ok(array);
    }
    let mut argv = shell.to_vec();
    argv.push(expand(args.trim(), build_args, env));
    Ok(argv)
}

fn parse_json_array(args: &str) -> Result<Option<Vec<String>>> {
    let trimmed = args.trim();
    if !trimmed.starts_with('[') {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(trimmed)
        .with_context(|| format!("invalid JSON array: {trimmed}"))?;
    let array = value
        .as_array()
        .with_context(|| format!("expected a JSON array: {trimmed}"))?;
    let mut out = Vec::new();
    for item in array {
        out.push(
            item.as_str()
                .with_context(|| "JSON command arrays must contain strings")?
                .to_string(),
        );
    }
    Ok(Some(out))
}

fn parse_copy_words(args: &str) -> Result<Vec<String>> {
    if let Some(values) = parse_json_array(args)? {
        return Ok(values);
    }
    let words = shell_words(args)?;
    let words: Vec<String> = words
        .into_iter()
        .filter(|word| !word.starts_with("--"))
        .collect();
    if words.len() < 2 {
        bail!("COPY/ADD needs at least one source and a destination");
    }
    Ok(words)
}

/// Linux builds: split COPY/ADD arguments into leading `--flag=value`
/// options and the sources + destination (shell words or a JSON array).
fn parse_copy_flags(args: &str) -> Result<(Vec<String>, Vec<String>)> {
    let mut flags = Vec::new();
    let mut rest = args.trim_start();
    while rest.starts_with("--") {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        flags.push(rest[..end].to_string());
        rest = rest[end..].trim_start();
    }
    let words = match parse_json_array(rest)? {
        Some(values) => values,
        None => shell_words(rest)?,
    };
    if words.len() < 2 {
        bail!("COPY/ADD needs at least one source and a destination");
    }
    Ok((flags, words))
}

fn copy_into_rootfs(
    context: &Path,
    rootfs_dir: &Path,
    workdir: &str,
    words: &[String],
    build_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let destination = expand(words.last().unwrap(), build_args, env);
    let destination = if destination.starts_with('/') {
        destination
    } else {
        Path::new(workdir).join(destination).to_string_lossy().to_string()
    };
    let destination_rel = container_rel(&destination)?;
    let multiple = words.len() > 2;
    let destination_host = if destination_rel.as_os_str().is_empty() {
        rootfs_dir.to_path_buf()
    } else {
        let parent = layer::resolve_parent(rootfs_dir, &destination_rel)?;
        parent.join(destination_rel.file_name().unwrap())
    };
    let mut destination_is_dir = destination.ends_with('/') || multiple;
    if !destination_is_dir {
        if let Ok(meta) = fs::symlink_metadata(&destination_host) {
            if meta.is_dir() || meta.file_type().is_symlink() {
                destination_is_dir =
                    layer::ensure_dir(rootfs_dir, &destination_rel).is_ok();
            }
        }
    }
    if multiple && !destination_is_dir {
        bail!("COPY with multiple sources requires a directory destination");
    }

    for source in &words[..words.len() - 1] {
        let source = expand(source, build_args, env);
        let source_path = resolve_context_path(context, &source)?;
        if source_path.is_dir() {
            // Docker semantics: COPY a directory copies its contents into the
            // destination, it does not create destination/<source-name>.
            let target_dir = layer::ensure_dir(rootfs_dir, &destination_rel)?;
            for entry in fs::read_dir(&source_path)? {
                let entry = entry?;
                rootfs::copy_tree(&entry.path(), &target_dir.join(entry.file_name()))?;
            }
        } else {
            let target = if destination_is_dir {
                let target_dir = layer::ensure_dir(rootfs_dir, &destination_rel)?;
                target_dir.join(source_path.file_name().unwrap_or_default())
            } else {
                destination_host.clone()
            };
            if let Ok(meta) = fs::symlink_metadata(&target) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    fs::remove_dir_all(&target)?;
                } else {
                    fs::remove_file(&target)?;
                }
            }
            rootfs::copy_tree(&source_path, &target)?;
        }
    }
    Ok(())
}

fn resolve_context_path(context: &Path, value: &str) -> Result<PathBuf> {
    let value = value.trim_start_matches("./");
    let relative = Path::new(value);
    if relative.is_absolute() {
        bail!("build context paths must be relative: {value}");
    }
    let mut clean = PathBuf::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => clean.push(part),
            std::path::Component::CurDir => {}
            _ => bail!("build context path escapes the context: {value}"),
        }
    }
    let path = context.join(clean);
    let canonical = fs::canonicalize(&path)
        .with_context(|| format!("COPY source not found in build context: {value}"))?;
    if !canonical.starts_with(context) {
        bail!("COPY source escapes the build context: {value}");
    }
    Ok(canonical)
}

pub(crate) fn container_rel(value: &str) -> Result<PathBuf> {
    if !value.starts_with('/') {
        bail!("container destination must be absolute: {value}");
    }
    let mut rel = PathBuf::new();
    for component in Path::new(value).components() {
        match component {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => rel.push(part),
            _ => bail!("container destination may not contain '..': {value}"),
        }
    }
    Ok(rel)
}

fn rootfs_path(rootfs_dir: &Path, container_path: &str) -> Result<PathBuf> {
    Ok(rootfs_dir.join(container_rel(container_path)?))
}

fn merge_env(
    env: &BTreeMap<String, String>,
    build_args: &BTreeMap<String, String>,
    linux: bool,
) -> Vec<(String, String)> {
    let mut map = env.clone();
    if linux {
        // HOME is set by the guest from the user's passwd entry.
        map.entry("PATH".to_string()).or_insert_with(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()
        });
    } else {
        map.entry("PATH".to_string())
            .or_insert_with(|| "/boot/system/bin:/bin".to_string());
        map.entry("HOME".to_string())
            .or_insert_with(|| "/boot/home".to_string());
    }
    for (key, value) in build_args {
        map.entry(key.clone()).or_insert_with(|| value.clone());
    }
    map.into_iter().collect()
}

fn expand(value: &str, build_args: &BTreeMap<String, String>, env: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() {
            out.push('$');
            break;
        }
        if chars[i + 1] == '{' {
            if let Some(end) = chars[i + 2..].iter().position(|c| *c == '}') {
                let name: String = chars[i + 2..i + 2 + end].iter().collect();
                if let Some(val) = env.get(&name).or_else(|| build_args.get(&name)) {
                    out.push_str(val);
                }
                i = i + 3 + end;
                continue;
            }
        }
        let mut name = String::new();
        let mut j = i + 1;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            name.push(chars[j]);
            j += 1;
        }
        if name.is_empty() {
            out.push('$');
            i += 1;
        } else {
            if let Some(val) = env.get(&name).or_else(|| build_args.get(&name)) {
                out.push_str(val);
            }
            i = j;
        }
    }
    out
}

fn shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if quote.is_some() {
        bail!("unterminated quote in: {input}");
    }
    if !current.is_empty() {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_simple_variables() {
        let mut args = BTreeMap::new();
        args.insert("FOO".to_string(), "bar".to_string());
        assert_eq!(expand("x/$FOO/${FOO}", &args, &BTreeMap::new()), "x/bar/bar");
    }

    #[test]
    fn splits_copy_flags_from_words() {
        let (flags, words) =
            parse_copy_flags("--chown=app:app --chmod=755 [\"a b\", \"/dst/\"]").unwrap();
        assert_eq!(flags, vec!["--chown=app:app", "--chmod=755"]);
        assert_eq!(words, vec!["a b", "/dst/"]);
        let (flags, words) = parse_copy_flags("src /dst").unwrap();
        assert!(flags.is_empty());
        assert_eq!(words, vec!["src", "/dst"]);
    }

    /// A Linux base image in a fresh store: one gzip layer, os linux/arm64.
    fn linux_base(store: &Store) -> ImageRecord {
        use crate::oci::{ImageConfig, MEDIA_TYPE_OCI_CONFIG};
        let tar_path = store.tmp_dir().join("base.tar");
        let mut builder = tar::Builder::new(fs::File::create(&tar_path).unwrap());
        for (path, kind, mode, data) in [
            ("etc", tar::EntryType::Directory, 0o755, ""),
            ("etc/passwd", tar::EntryType::Regular, 0o644, "root:x:0:0::/root:/bin/sh\napp:x:1000:1000::/home/app:/bin/sh\n"),
            ("etc/motd", tar::EntryType::Regular, 0o644, "welcome\n"),
            ("usr", tar::EntryType::Directory, 0o755, ""),
            ("usr/local", tar::EntryType::Directory, 0o755, ""),
            ("usr/local/bin", tar::EntryType::Directory, 0o755, ""),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            builder.append_data(&mut header, path, data.as_bytes()).unwrap();
        }
        builder.into_inner().unwrap();
        let (digest, diff_id, size) = store.store_layer_tar(&tar_path).unwrap();
        let mut config = ImageConfig {
            os: "linux".into(),
            architecture: "arm64".into(),
            rootfs: RootFs { fs_type: "layers".into(), diff_ids: vec![diff_id] },
            history: vec![History { created_by: Some("base".into()), ..Default::default() }],
            ..Default::default()
        };
        config.config.env = vec!["PATH=/usr/bin:/bin".into()];
        config.config.cmd = Some(vec!["/bin/sh".into()]);
        let config_bytes = serde_json::to_vec(&config).unwrap();
        let config_digest = util::sha256_bytes(&config_bytes);
        let manifest = OciManifest {
            schema_version: 2,
            media_type: Some(MEDIA_TYPE_OCI_MANIFEST.into()),
            config: Descriptor::new(MEDIA_TYPE_OCI_CONFIG, config_digest.clone(), config_bytes.len() as u64),
            layers: vec![Descriptor::new(MEDIA_TYPE_OCI_LAYER_GZIP, digest, size)],
            annotations: None,
            subject: None,
            artifact_type: None,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let record = ImageRecord {
            digest: util::sha256_bytes(&manifest_bytes),
            media_type: MEDIA_TYPE_OCI_MANIFEST.into(),
            manifest,
            config_digest,
            config,
            created: util::now_rfc3339(),
            size,
        };
        store.save_image(&record, &manifest_bytes, &config_bytes, None).unwrap();
        let tag = ImageReference::parse("linuxbase:test").unwrap().canonical_name();
        store.upsert_tag(&tag, &record.digest).unwrap();
        record
    }

    fn layer_paths(store: &Store, descriptor: &Descriptor) -> Vec<(String, u64)> {
        let blob = store.blob_path(&descriptor.digest).unwrap();
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(blob).unwrap()));
        archive
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.path().unwrap().to_string_lossy().to_string(), e.header().uid().unwrap())
            })
            .collect()
    }

    /// A Linux build without RUN needs no VM: check the layers, config,
    /// history and manifest, then save and load the result.
    #[test]
    fn builds_linux_image_without_run_and_round_trips_save_load() {
        let root = std::env::temp_dir().join(format!("kire-build-test-{}", util::random_hex(6)));
        let _cleanup = BuildDirGuard(root.clone());
        let store = Store::with_root(root.join("store"));
        store.ensure().unwrap();
        let base = linux_base(&store);

        let ctx = root.join("ctx");
        fs::create_dir_all(ctx.join("app")).unwrap();
        fs::write(ctx.join("hello.sh"), "#!/bin/sh\necho hello\n").unwrap();
        fs::write(ctx.join("app/main.txt"), "main").unwrap();
        fs::write(
            ctx.join("Containerfile"),
            "FROM linuxbase:test\n\
             ENV GREETING=hi OWNER=app\n\
             COPY hello.sh /usr/local/bin\n\
             WORKDIR /srv\n\
             COPY --chown=$OWNER app ./\n\
             LABEL org.example=yes\n\
             CMD [\"hello.sh\"]\n",
        )
        .unwrap();
        let options = BuildOptions { tag: Some("built:linux".into()), no_pull: true, ..Default::default() };
        let image = build(&store, &ctx, &options).unwrap();

        assert_eq!(image.config.os, "linux");
        assert_eq!(image.config.architecture, "arm64");
        assert!(!store.image_rootfs(&image.digest).unwrap().exists());
        let layers = &image.manifest.layers;
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0].digest, base.manifest.layers[0].digest);
        let diff_ids = &image.config.rootfs.diff_ids;
        assert_eq!(diff_ids.len(), 3);
        for (layer, diff_id) in layers.iter().zip(diff_ids) {
            let blob = store.blob_path(&layer.digest).unwrap();
            assert_eq!(util::sha256_file(&blob).unwrap(), layer.digest);
            assert_eq!(fs::metadata(&blob).unwrap().len(), layer.size);
            let mut raw = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(fs::File::open(&blob).unwrap()), &mut raw).unwrap();
            assert_eq!(&util::sha256_bytes(&raw), diff_id);
        }
        let copy1 = layer_paths(&store, &layers[1]);
        assert!(copy1.contains(&("usr/local/bin/hello.sh".to_string(), 0)), "{copy1:?}");
        let copy2 = layer_paths(&store, &layers[2]);
        assert!(copy2.contains(&("srv/main.txt".to_string(), 1000)), "{copy2:?}");

        // History: base + ENV, COPY, WORKDIR, COPY, LABEL, CMD; only the
        // COPYs carry layers.
        let history = &image.config.history;
        assert_eq!(history.len(), 7);
        let with_layers = history.iter().filter(|h| h.empty_layer != Some(true)).count();
        assert_eq!(with_layers, 3);
        assert_eq!(history[2].created_by.as_deref(), Some("COPY hello.sh /usr/local/bin"));
        assert!(image.config.config.env.contains(&"GREETING=hi".to_string()));
        assert_eq!(image.config.config.working_dir, "/srv");
        assert_eq!(image.config.config.cmd, Some(vec!["hello.sh".to_string()]));
        assert!(image.config.config.shell.is_none());
        assert_eq!(image.manifest.config.digest, image.config_digest);
        let stored_config = fs::read(store.blob_path(&image.config_digest).unwrap()).unwrap();
        assert_eq!(util::sha256_bytes(&stored_config), image.config_digest);
        assert!(store.list_images().unwrap().iter().any(|i| i.digest == image.digest));

        // save, then load into an empty store: same digests, no rootfs.
        let archive = root.join("built.tar");
        crate::commands::save(&store, "built:linux", &archive).unwrap();
        let store2 = Store::with_root(root.join("store2"));
        crate::commands::load(&store2, &archive, Some("again:linux".into())).unwrap();
        let loaded = store2.resolve_image("again:linux").unwrap();
        assert_eq!(loaded.digest, image.digest);
        assert_eq!(loaded.config.os, "linux");
        assert!(!store2.image_rootfs(&loaded.digest).unwrap().exists());
        for layer in &loaded.manifest.layers {
            assert!(store2.has_blob(&layer.digest));
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn tokenizes_quoted_words() {
        assert_eq!(
            shell_words("COPY \"hello world\" /dest").unwrap(),
            vec!["COPY", "hello world", "/dest"]
        );
    }

    /// A Haiku build's config (timestamps and layer ids aside) is the
    /// same as before Linux support: SHELL is always recorded, COPY flags
    /// are ignored. KIRE_PRINT_HAIKU_CONFIG=1 prints it for comparing.
    #[test]
    fn haiku_build_config_is_unchanged() {
        let root = std::env::temp_dir().join(format!("kire-haiku-build-{}", util::random_hex(6)));
        let _cleanup = BuildDirGuard(root.clone());
        let store = Store::with_root(root.join("store"));
        store.ensure().unwrap();
        let staging = root.join("base");
        fs::create_dir_all(staging.join("boot/home")).unwrap();
        fs::write(staging.join("boot/home/readme"), "base\n").unwrap();
        let tag = ImageReference::parse("haikubase:test").unwrap().canonical_name();
        store
            .create_single_layer_image(Some(&tag), &staging, crate::oci::ImageConfig::default(), Vec::new())
            .unwrap();
        let ctx = root.join("ctx");
        fs::create_dir_all(&ctx).unwrap();
        fs::write(ctx.join("f.txt"), "f\n").unwrap();
        fs::write(ctx.join("g.txt"), "g\n").unwrap();
        fs::write(
            ctx.join("Containerfile"),
            "FROM haikubase:test\n\
             ARG V=1\n\
             ENV A=b PATH=/boot/system/bin\n\
             WORKDIR /app\n\
             COPY --chown=user f.txt ./\n\
             COPY [\"g.txt\", \"/g/\"]\n\
             LABEL l=1\n\
             EXPOSE 80\n\
             VOLUME /data\n\
             USER user\n\
             ENTRYPOINT [\"/bin/x\"]\n\
             CMD [\"y\"]\n",
        )
        .unwrap();
        let options = BuildOptions { tag: Some("built:haiku".into()), no_pull: true, ..Default::default() };
        let image = build(&store, &ctx, &options).unwrap();
        let bytes = fs::read(store.blob_path(&image.config_digest).unwrap()).unwrap();
        let mut config: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        config.as_object_mut().unwrap().remove("created");
        config["rootfs"]["diff_ids"] = serde_json::Value::Null;
        for h in config["history"].as_array_mut().unwrap() {
            h.as_object_mut().unwrap().remove("created");
        }
        let text = serde_json::to_string_pretty(&config).unwrap();
        if std::env::var_os("KIRE_PRINT_HAIKU_CONFIG").is_some() {
            println!("HAIKU-CONFIG-BEGIN\n{text}\nHAIKU-CONFIG-END");
        }
        assert_eq!(config["config"]["Shell"], serde_json::json!(["/boot/system/bin/sh", "-c"]), "{text}");
        assert_eq!(image.manifest.layers.len(), 3);
    }
}
