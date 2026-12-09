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
    rootfs::copy_tree(&store.image_rootfs(&base.digest)?, &rootfs_dir)?;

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
    let mut shell = config
        .config
        .shell
        .clone()
        .unwrap_or_else(|| vec!["/boot/system/bin/sh".to_string(), "-c".to_string()]);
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
                layer::ensure_dir(&rootfs_dir, Path::new(workdir.trim_start_matches('/')))
                    .with_context(|| format!("creating WORKDIR {workdir}"))?;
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
                let before = layer::snapshot(&rootfs_dir)?;
                let env_pairs = merge_env(&env, &arg_values);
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
                    format!("RUN {}", instruction.args.trim()),
                    &mut new_layers,
                    &mut new_diff_ids,
                    &mut history,
                )?;
            }
            "COPY" | "ADD" => {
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
    config.config.shell = Some(shell);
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
    store.save_image(&record, &manifest_bytes, &config_bytes, Some(&rootfs_dir))?;
    if let Some(tag) = &options.tag {
        store.upsert_tag(tag, &manifest_digest)?;
    }
    let _ = fs::remove_dir_all(&build_dir);
    Ok(record)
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

fn container_rel(value: &str) -> Result<PathBuf> {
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
) -> Vec<(String, String)> {
    let mut map = env.clone();
    map.entry("PATH".to_string())
        .or_insert_with(|| "/boot/system/bin:/bin".to_string());
    map.entry("HOME".to_string())
        .or_insert_with(|| "/boot/home".to_string());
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
    fn tokenizes_quoted_words() {
        assert_eq!(
            shell_words("COPY \"hello world\" /dest").unwrap(),
            vec!["COPY", "hello world", "/dest"]
        );
    }
}
