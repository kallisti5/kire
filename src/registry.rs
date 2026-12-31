use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::layer;
use crate::oci::{
    is_index_media_type, ImageConfig, OciIndex, OciManifest, MANIFEST_ACCEPT,
};
use crate::reference::{percent_encode, ImageReference};
use crate::store::{platform_matches, ImageRecord, Store};
use crate::util;

#[derive(Clone, Debug)]
pub struct RegistryClient {
    pub insecure: bool,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Clone, Debug)]
enum Auth {
    None,
    Basic(String, String),
    Bearer(String),
}

#[derive(Clone, Debug)]
struct HttpResponse {
    code: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
    }
}

impl RegistryClient {
    pub fn new(insecure: bool, username: Option<String>, password: Option<String>) -> Self {
        Self {
            insecure,
            username,
            password,
        }
    }

    pub fn pull(
        &self,
        store: &Store,
        reference: &ImageReference,
        platform: Option<&str>,
    ) -> Result<ImageRecord> {
        store.ensure()?;
        let mut auth = self.authenticate(store, reference, "pull")?;
        let manifest_ref = reference.manifest_reference()?;
        let manifest_url = format!(
            "https://{}/v2/{}/manifests/{}",
            reference.api_registry(),
            reference.repository,
            manifest_ref
        );

        let mut response = self.get(store, &manifest_url, &[("Accept", MANIFEST_ACCEPT)], &auth)?;
        if response.code == 401 {
            auth = self.authenticate(store, reference, "pull")?;
            response = self.get(store, &manifest_url, &[("Accept", MANIFEST_ACCEPT)], &auth)?;
        }
        if response.code != 200 {
            if response.code == 401 && self.username.is_none() {
                bail!(
                    "authentication required for {}; run `kire login {}`",
                    reference.repository,
                    reference.registry
                );
            }
            bail!(
                "registry returned HTTP {} for {}: {}",
                response.code,
                manifest_url,
                response_body_text(&response)
            );
        }

        let mut media_type = response
            .header("content-type")
            .map(|value| value.split(';').next().unwrap_or(value).trim().to_string())
            .unwrap_or_default();
        let mut registry_digest = response
            .header("docker-content-digest")
            .map(|value| value.to_string());
        let manifest_bytes = response.body;

        if media_type.is_empty() {
            if let Ok(value) = serde_json::from_slice::<Value>(&manifest_bytes) {
                media_type = value
                    .get("mediaType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
            }
        }

        let (manifest_bytes, media_type) = if is_index_media_type(&media_type)
            || serde_json::from_slice::<OciIndex>(&manifest_bytes)
                .map(|index| !index.manifests.is_empty())
                .unwrap_or(false)
        {
            let index: OciIndex = serde_json::from_slice(&manifest_bytes)
                .context("parsing registry manifest index")?;
            let descriptor = choose_platform(&index, platform)?;
            let url = format!(
                "https://{}/v2/{}/manifests/{}",
                reference.api_registry(),
                reference.repository,
                descriptor.digest
            );
            let response = self.get(store, &url, &[("Accept", MANIFEST_ACCEPT)], &auth)?;
            if response.code != 200 {
                bail!(
                    "registry returned HTTP {} for platform manifest {}",
                    response.code,
                    descriptor.digest
                );
            }
            let selected_type = response
                .header("content-type")
                .map(|value| value.split(';').next().unwrap_or(value).trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| {
                    descriptor
                        .media_type
                        .clone()
                });
            registry_digest = response
                .header("docker-content-digest")
                .map(|value| value.to_string());
            (response.body, selected_type)
        } else {
            (manifest_bytes, media_type)
        };

        let manifest: OciManifest =
            serde_json::from_slice(&manifest_bytes).context("parsing image manifest")?;
        if manifest.schema_version != 2 {
            bail!("unsupported manifest schema version {}", manifest.schema_version);
        }
        let manifest_digest = util::sha256_bytes(&manifest_bytes);
        if let Some(expected) = registry_digest {
            if expected != manifest_digest {
                util::debug(format!(
                    "registry digest {expected} differs from computed {manifest_digest}"
                ));
            }
        }

        // Fetch config.
        let config_blob = self.fetch_blob(
            store,
            reference,
            &auth,
            &manifest.config.digest,
            manifest.config.size,
        )?;
        let config_bytes = fs::read(&config_blob)?;
        let config: ImageConfig =
            serde_json::from_slice(&config_bytes).context("parsing image config")?;
        let vm_image = crate::store::is_vm_image(&config);
        if vm_image {
            if let Err(err) = crate::vm::linux_image_arch(&config) {
                eprintln!("kire: warning: {err}");
            }
        } else if config.os != "haiku" {
            eprintln!(
                "kire: warning: pulled image is {}/{}; it can be stored/tagged/exported, but not run on Haiku",
                config.os, config.architecture
            );
        }

        // Fetch layers.
        let staging = store
            .tmp_dir()
            .join(format!("pull-{}-rootfs", util::random_hex(8)));
        fs::create_dir_all(&staging)?;
        let mut total_size = config_bytes.len() as u64;
        for (index, layer_desc) in manifest.layers.iter().enumerate() {
            eprintln!(
                "kire: fetching layer {}/{} {}",
                index + 1,
                manifest.layers.len(),
                layer_desc.digest
            );
            let blob = self.fetch_blob(
                store,
                reference,
                &auth,
                &layer_desc.digest,
                layer_desc.size,
            )?;
            total_size += fs::metadata(&blob)?.len();
            // Linux layers are unpacked inside the VM, never on the host.
            if !vm_image {
                layer::apply_layer(&staging, &blob, &layer_desc.media_type)?;
            }
        }

        let config_digest = manifest.config.digest.clone();
        let record = ImageRecord {
            digest: manifest_digest.clone(),
            media_type: if media_type.is_empty() {
                "application/vnd.oci.image.manifest.v1+json".to_string()
            } else {
                media_type
            },
            manifest,
            config_digest,
            config,
            created: util::now_rfc3339(),
            size: total_size,
        };
        if vm_image {
            let _ = fs::remove_dir_all(&staging);
        }
        store.save_image(
            &record,
            &manifest_bytes,
            &config_bytes,
            (!vm_image).then_some(staging.as_path()),
        )?;
        if reference.tag.is_some() {
            store.upsert_tag(&reference.canonical_name(), &record.digest)?;
        }
        Ok(record)
    }

    pub fn push(&self, store: &Store, reference: &ImageReference) -> Result<()> {
        let tag = reference
            .tag
            .clone()
            .context("push requires a tagged image reference")?;
        let record = store.resolve_image(&reference.canonical_name())?;
        let auth = self.authenticate(store, reference, "pull,push")?;

        let blobs = std::iter::once(record.config_digest.clone())
            .chain(record.manifest.layers.iter().map(|layer| layer.digest.clone()))
            .collect::<Vec<_>>();

        for digest in blobs {
            let url = format!(
                "https://{}/v2/{}/blobs/{}",
                reference.api_registry(),
                reference.repository,
                digest
            );
            let head = self.head(store, &url, &auth)?;
            if head.code == 200 {
                continue;
            }
            let start_url = format!(
                "https://{}/v2/{}/blobs/uploads/",
                reference.api_registry(),
                reference.repository
            );
            let start = self.post(store, &start_url, &auth)?;
            if start.code != 202 && start.code != 201 {
                bail!("registry refused blob upload: HTTP {}", start.code);
            }
            let location = start
                .header("location")
                .context("registry did not return an upload location")?;
            let location = resolve_location(&start_url, location);
            let separator = if location.contains('?') { '&' } else { '?' };
            let upload_url = format!("{location}{separator}digest={digest}");
            let blob_path = store.blob_path(&digest)?;
            let response = self.put_file(
                store,
                &upload_url,
                &[("Content-Type", "application/octet-stream")],
                &auth,
                &blob_path,
            )?;
            if response.code != 201 && response.code != 202 {
                bail!(
                    "blob upload failed for {}: HTTP {} {}",
                    digest,
                    response.code,
                    response_body_text(&response)
                );
            }
        }

        let manifest_path = store.image_dir(&record.digest)?.join("manifest.json");
        let manifest_bytes = fs::read(&manifest_path)?;
        let url = format!(
            "https://{}/v2/{}/manifests/{}",
            reference.api_registry(),
            reference.repository,
            tag
        );
        let response = self.put_bytes(
            store,
            &url,
            &[("Content-Type", &record.media_type)],
            &auth,
            &manifest_bytes,
        )?;
        if response.code != 201 && response.code != 202 && response.code != 200 {
            bail!(
                "manifest push failed: HTTP {} {}",
                response.code,
                response_body_text(&response)
            );
        }
        Ok(())
    }

    fn fetch_blob(
        &self,
        store: &Store,
        reference: &ImageReference,
        auth: &Auth,
        digest: &str,
        expected_size: u64,
    ) -> Result<PathBuf> {
        if store.has_blob(digest) {
            return store.blob_path(digest);
        }
        let url = format!(
            "https://{}/v2/{}/blobs/{}",
            reference.api_registry(),
            reference.repository,
            digest
        );
        let destination = store
            .tmp_dir()
            .join(format!("blob-{}.part", util::random_hex(8)));
        let response = self.download(store, &url, auth, &destination)?;
        if response.code != 200 {
            let _ = fs::remove_file(&destination);
            if response.code == 401 && self.username.is_none() {
                bail!(
                    "authentication required for {}; run `kire login {}`",
                    reference.repository,
                    reference.registry
                );
            }
            bail!(
                "registry returned HTTP {} for blob {}: {}",
                response.code,
                digest,
                response_body_text(&response)
            );
        }
        let actual_size = fs::metadata(&destination)?.len();
        if expected_size > 0 && actual_size != expected_size {
            let _ = fs::remove_file(&destination);
            bail!(
                "blob {} size mismatch: expected {}, got {}",
                digest,
                expected_size,
                actual_size
            );
        }
        layer::verify_blob(&destination, digest)?;
        store.move_blob_file(digest, &destination)?;
        store.blob_path(digest)
    }

    fn authenticate(
        &self,
        store: &Store,
        reference: &ImageReference,
        actions: &str,
    ) -> Result<Auth> {
        let url = format!("https://{}/v2/", reference.api_registry());
        let response = self.get(store, &url, &[], &Auth::None)?;
        if response.code == 200 {
            if let (Some(username), Some(password)) = (&self.username, &self.password) {
                return Ok(Auth::Basic(username.clone(), password.clone()));
            }
            return Ok(Auth::None);
        }
        if response.code != 401 {
            bail!(
                "registry {} returned HTTP {}: {}",
                reference.api_registry(),
                response.code,
                response_body_text(&response)
            );
        }
        let challenge = response
            .header("www-authenticate")
            .context("registry requested authentication without a WWW-Authenticate header")?;
        if challenge.to_ascii_lowercase().starts_with("basic") {
            return match (&self.username, &self.password) {
                (Some(username), Some(password)) => {
                    Ok(Auth::Basic(username.clone(), password.clone()))
                }
                _ => bail!(
                    "registry requires authentication; run `kire login {}` or pass --username/--password",
                    reference.registry
                ),
            };
        }
        if !challenge.to_ascii_lowercase().starts_with("bearer") {
            bail!("unsupported registry authentication scheme: {challenge}");
        }
        let params = parse_challenge(challenge);
        let realm = params
            .get("realm")
            .context("bearer challenge has no realm")?;
        let service = params.get("service");
        let scope = format!("repository:{}:{actions}", reference.repository);
        let token_url = build_token_url(
            realm,
            service.map(String::as_str),
            Some(&scope),
            self.username.as_deref(),
        );
        let token_response = self.get_with_basic(store, &token_url)?;
        if token_response.code != 200 {
            bail!(
                "token endpoint returned HTTP {}: {}",
                token_response.code,
                response_body_text(&token_response)
            );
        }
        let value: Value =
            serde_json::from_slice(&token_response.body).context("parsing registry token")?;
        let token = value
            .get("token")
            .or_else(|| value.get("access_token"))
            .and_then(|value| value.as_str())
            .context("registry token response had no token")?;
        Ok(Auth::Bearer(token.to_string()))
    }

    /// Validate username/password against a registry. This performs the same
    /// challenge dance as pull/push, but does not need a repository scope.
    pub fn check_login(&self, store: &Store, registry: &str) -> Result<()> {
        let (username, password) = match (&self.username, &self.password) {
            (Some(username), Some(password)) => (username, password),
            _ => bail!("username and password are required"),
        };
        let registry = crate::auth::normalize_registry(registry)?;
        let api_host = if registry == "docker.io" {
            "registry-1.docker.io"
        } else {
            registry.as_str()
        };
        let url = format!("https://{api_host}/v2/");
        let basic = Auth::Basic(username.clone(), password.clone());
        let response = self.get(store, &url, &[], &basic)?;
        match response.code {
            200 => Ok(()),
            401 => {
                let challenge = response
                    .header("www-authenticate")
                    .context("registry requested authentication without a WWW-Authenticate header")?;
                if challenge.to_ascii_lowercase().starts_with("basic") {
                    bail!("authentication failed for {registry}");
                }
                if !challenge.to_ascii_lowercase().starts_with("bearer") {
                    bail!("unsupported registry authentication scheme: {challenge}");
                }
                let params = parse_challenge(challenge);
                let realm = params
                    .get("realm")
                    .context("bearer challenge has no realm")?;
                let token_url = build_token_url(
                    realm,
                    params.get("service").map(String::as_str),
                    params.get("scope").map(String::as_str),
                    Some(username),
                );
                let token_response = self.get_with_basic(store, &token_url)?;
                if token_response.code != 200 {
                    bail!(
                        "authentication failed for {registry} (token endpoint HTTP {})",
                        token_response.code
                    );
                }
                let value: Value = serde_json::from_slice(&token_response.body)
                    .context("parsing registry token")?;
                if value
                    .get("token")
                    .or_else(|| value.get("access_token"))
                    .and_then(|value| value.as_str())
                    .is_none()
                {
                    bail!("authentication failed for {registry}: token response had no token");
                }
                Ok(())
            }
            403 => bail!("authentication failed for {registry}"),
            other => bail!("registry {registry} returned HTTP {other}"),
        }
    }

    fn get(
        &self,
        store: &Store,
        url: &str,
        headers: &[(&str, &str)],
        auth: &Auth,
    ) -> Result<HttpResponse> {
        self.request(store, "GET", url, headers, auth, None, None)
    }

    fn head(&self, store: &Store, url: &str, auth: &Auth) -> Result<HttpResponse> {
        self.request(store, "HEAD", url, &[], auth, None, None)
    }

    fn post(&self, store: &Store, url: &str, auth: &Auth) -> Result<HttpResponse> {
        self.request(store, "POST", url, &[], auth, None, None)
    }

    fn put_bytes(
        &self,
        store: &Store,
        url: &str,
        headers: &[(&str, &str)],
        auth: &Auth,
        data: &[u8],
    ) -> Result<HttpResponse> {
        let body = store
            .tmp_dir()
            .join(format!("put-{}.body", util::random_hex(6)));
        fs::write(&body, data)?;
        let response = self.request(store, "PUT", url, headers, auth, Some(&body), None);
        let _ = fs::remove_file(body);
        response
    }

    fn put_file(
        &self,
        store: &Store,
        url: &str,
        headers: &[(&str, &str)],
        auth: &Auth,
        file: &Path,
    ) -> Result<HttpResponse> {
        self.request(store, "PUT", url, headers, auth, Some(file), None)
    }

    fn get_with_basic(&self, store: &Store, url: &str) -> Result<HttpResponse> {
        let auth = match (&self.username, &self.password) {
            (Some(username), Some(password)) => {
                Auth::Basic(username.clone(), password.clone())
            }
            _ => Auth::None,
        };
        self.get(store, url, &[], &auth)
    }

    fn download(
        &self,
        store: &Store,
        url: &str,
        auth: &Auth,
        destination: &Path,
    ) -> Result<HttpResponse> {
        self.request(store, "GET", url, &[], auth, None, Some(destination))
    }

    fn request(
        &self,
        store: &Store,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        auth: &Auth,
        upload_file: Option<&Path>,
        output_file: Option<&Path>,
    ) -> Result<HttpResponse> {
        let tmp = store
            .tmp_dir()
            .join(format!("curl-{}", util::random_hex(8)));
        fs::create_dir_all(&tmp)?;
        let header_path = tmp.join("headers");
        let body_path = tmp.join("body");
        let write_path = output_file.unwrap_or(&body_path);

        let mut command = Command::new("curl");
        command
            .arg("-sS")
            .arg("-L")
            .arg("--retry")
            .arg("3")
            .arg("--retry-delay")
            .arg("1")
            .arg("--connect-timeout")
            .arg("20")
            .arg("--max-time")
            .arg("900");
        if method == "HEAD" {
            command.arg("-I");
        } else {
            command.arg("-X").arg(method);
        }
        command
            .arg("-D")
            .arg(&header_path)
            .arg("-o")
            .arg(write_path)
            .arg("-w")
            .arg("%{http_code}")
            .arg(url);
        if self.insecure {
            command.arg("-k");
        }
        for (name, value) in headers {
            command.arg("-H").arg(format!("{name}: {value}"));
        }
        match auth {
            Auth::None => {}
            Auth::Basic(username, password) => {
                command.arg("-u").arg(format!("{username}:{password}"));
            }
            Auth::Bearer(token) => {
                command.arg("-H").arg(format!("Authorization: Bearer {token}"));
            }
        }
        if method == "PUT" {
            if let Some(upload_file) = upload_file {
                command.arg("--upload-file").arg(upload_file);
            }
        }

        util::debug(format!("registry: {method} {url}"));
        let output = command.output().context("running curl")?;
        let code_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let code: u16 = code_text.parse().unwrap_or(0);
        let headers_map = parse_headers(&fs::read_to_string(&header_path).unwrap_or_default());
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if code == 0 {
            let _ = fs::remove_dir_all(&tmp);
            bail!("network request failed for {url}: {stderr}");
        }
        let body = if output_file.is_none() {
            fs::read(&body_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let _ = fs::remove_dir_all(&tmp);
        Ok(HttpResponse {
            code,
            headers: headers_map,
            body,
        })
    }
}

/// Plain HTTPS download (no registry auth) through the same curl wrapper the
/// registry client uses. Used for the VM kit.
pub fn download_url(store: &Store, url: &str, destination: &Path) -> Result<()> {
    let client = RegistryClient::new(false, None, None);
    let response = client.download(store, url, &Auth::None, destination)?;
    if response.code != 200 {
        let _ = fs::remove_file(destination);
        bail!("HTTP {} downloading {url}", response.code);
    }
    Ok(())
}

fn response_body_text(response: &HttpResponse) -> String {
    let text = String::from_utf8_lossy(&response.body);
    let trimmed = text.trim();
    if trimmed.len() > 500 {
        format!("{}...", &trimmed[..500])
    } else {
        trimmed.to_string()
    }
}

fn build_token_url(
    realm: &str,
    service: Option<&str>,
    scope: Option<&str>,
    account: Option<&str>,
) -> String {
    let mut params = Vec::new();
    if let Some(service) = service.filter(|value| !value.is_empty()) {
        params.push(format!("service={}", percent_encode(service)));
    }
    if let Some(scope) = scope.filter(|value| !value.is_empty()) {
        params.push(format!("scope={}", percent_encode(scope)));
    }
    if let Some(account) = account.filter(|value| !value.is_empty()) {
        params.push(format!("account={}", percent_encode(account)));
    }
    if params.is_empty() {
        realm.to_string()
    } else {
        format!(
            "{realm}{}{}",
            if realm.contains('?') { '&' } else { '?' },
            params.join("&")
        )
    }
}

fn parse_headers(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if line.to_ascii_lowercase().starts_with("http/") {
            // A redirect creates a new header block; only the final response
            // is interesting to us.
            map.clear();
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            map.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    map
}

fn parse_challenge(value: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let rest = value
        .split_once(' ')
        .map(|(_, rest)| rest)
        .unwrap_or(value);
    let mut chars = rest.chars().peekable();
    while chars.peek().is_some() {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let mut key = String::new();
        while let Some(c) = chars.peek() {
            if *c == '=' || c.is_whitespace() {
                break;
            }
            key.push(chars.next().unwrap());
        }
        if key.is_empty() {
            break;
        }
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        if chars.peek() != Some(&'=') {
            continue;
        }
        chars.next();
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '"' {
                    break;
                }
                value.push(c);
            }
        } else {
            while let Some(c) = chars.peek() {
                if *c == ',' {
                    break;
                }
                value.push(chars.next().unwrap());
            }
        }
        map.insert(key.to_ascii_lowercase(), value.trim().to_string());
    }
    map
}

fn choose_platform<'a>(index: &'a OciIndex, requested: Option<&str>) -> Result<&'a crate::oci::Descriptor> {
    if let Some(requested) = requested {
        let (os, arch, variant) = crate::store::parse_platform(requested)?;
        return index
            .manifests
            .iter()
            .find(|descriptor| {
                platform_matches(
                    descriptor.platform.as_ref(),
                    &os,
                    &arch,
                    variant.as_deref(),
                )
            })
            .with_context(|| format!("no manifest for platform {requested}"));
    }
    let linux = crate::vm::host_linux_platform().unwrap_or(("linux", "amd64"));
    for (os, arch) in [("haiku", "amd64"), linux] {
        if let Some(descriptor) = index
            .manifests
            .iter()
            .find(|descriptor| platform_matches(descriptor.platform.as_ref(), os, arch, None))
        {
            return Ok(descriptor);
        }
    }
    index
        .manifests
        .iter()
        .find(|descriptor| descriptor.platform.is_some())
        .or_else(|| index.manifests.first())
        .context("manifest index is empty")
}

fn resolve_location(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some((scheme, rest)) = base.split_once("://") {
        if let Some((host, _)) = rest.split_once('/') {
            return format!("{scheme}://{host}{location}");
        }
    }
    location.to_string()
}
