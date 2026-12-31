use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::layer;
use crate::oci::{
    Descriptor, History, ImageConfig, OciManifest, RootFs, MEDIA_TYPE_OCI_CONFIG,
    MEDIA_TYPE_OCI_LAYER_GZIP, MEDIA_TYPE_OCI_MANIFEST,
};
use crate::reference::ImageReference;
use crate::util::{self, digest_hex, sha256_bytes};

#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TagIndex {
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageRecord {
    pub digest: String,
    #[serde(default)]
    pub media_type: String,
    pub manifest: OciManifest,
    pub config_digest: String,
    pub config: ImageConfig,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub size: u64,
}

impl ImageRecord {
    pub fn platform(&self) -> String {
        self.config.platform()
    }

    pub fn short_digest(&self) -> &str {
        let hex = self.digest.strip_prefix("sha256:").unwrap_or(&self.digest);
        &hex[..hex.len().min(12)]
    }
}

impl Store {
    pub fn open() -> Result<Self> {
        if let Some(root) = std::env::var_os("KIRE_ROOT") {
            return Ok(Self {
                root: PathBuf::from(root),
            });
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/boot/home"));
        let base = home.join(".local/share/kire");
        Ok(Self { root: base })
    }

    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [
            self.root.clone(),
            self.root.join("blobs/sha256"),
            self.root.join("images"),
            self.root.join("containers"),
            self.root.join("tmp"),
            self.root.join("build"),
        ] {
            fs::create_dir_all(&dir)
                .with_context(|| format!("creating store directory {}", dir.display()))?;
        }
        Ok(())
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn images_dir(&self) -> PathBuf {
        self.root.join("images")
    }

    pub fn containers_dir(&self) -> PathBuf {
        self.root.join("containers")
    }

    pub fn build_dir(&self) -> PathBuf {
        self.root.join("build")
    }

    pub fn tags_path(&self) -> PathBuf {
        self.root.join("tags.json")
    }

    pub fn blob_path(&self, digest: &str) -> Result<PathBuf> {
        let hex = digest_hex(digest)?;
        Ok(self.root.join("blobs/sha256").join(hex))
    }

    pub fn has_blob(&self, digest: &str) -> bool {
        self.blob_path(digest).map(|p| p.is_file()).unwrap_or(false)
    }

    pub fn put_blob_bytes(&self, digest: &str, bytes: &[u8]) -> Result<()> {
        let actual = sha256_bytes(bytes);
        if actual != digest {
            bail!("blob digest mismatch: expected {digest}, got {actual}");
        }
        let path = self.blob_path(digest)?;
        if path.is_file() {
            return Ok(());
        }
        util::atomic_write(&path, bytes)
    }

    pub fn put_blob_file(&self, digest: &str, source: &Path) -> Result<()> {
        let path = self.blob_path(digest)?;
        if path.is_file() {
            return Ok(());
        }
        layer::verify_blob(source, digest)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp.{}", util::random_hex(4)));
        fs::copy(source, &tmp)
            .with_context(|| format!("copying {} to {}", source.display(), tmp.display()))?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("moving blob into {}", path.display()))?;
        Ok(())
    }

    pub fn move_blob_file(&self, digest: &str, source: &Path) -> Result<()> {
        let path = self.blob_path(digest)?;
        if path.is_file() {
            let _ = fs::remove_file(source);
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(source, &path)
            .or_else(|_| {
                fs::copy(source, &path)?;
                fs::remove_file(source)
            })
            .with_context(|| format!("installing blob {}", path.display()))?;
        Ok(())
    }

    pub fn image_dir(&self, digest: &str) -> Result<PathBuf> {
        let hex = digest_hex(digest)?;
        Ok(self.images_dir().join(hex))
    }

    pub fn image_rootfs(&self, digest: &str) -> Result<PathBuf> {
        Ok(self.image_dir(digest)?.join("rootfs"))
    }

    pub fn image_record_path(&self, digest: &str) -> Result<PathBuf> {
        Ok(self.image_dir(digest)?.join("image.json"))
    }

    pub fn load_image(&self, digest: &str) -> Result<ImageRecord> {
        let path = self.image_record_path(digest)?;
        let mut record: ImageRecord = util::read_json(&path)
            .with_context(|| format!("loading image metadata {}", path.display()))?;
        if record.created.is_empty() {
            record.created = record.config.created.clone().unwrap_or_default();
        }
        Ok(record)
    }

    pub fn load_tags(&self) -> Result<TagIndex> {
        let path = self.tags_path();
        if !path.is_file() {
            return Ok(TagIndex::default());
        }
        util::read_json(&path)
    }

    pub fn save_tags(&self, tags: &TagIndex) -> Result<()> {
        util::write_json(&self.tags_path(), tags)
    }

    pub fn upsert_tag(&self, name: &str, digest: &str) -> Result<()> {
        let mut tags = self.load_tags()?;
        tags.tags.insert(name.to_string(), digest.to_string());
        self.save_tags(&tags)
    }

    pub fn remove_tag(&self, name: &str) -> Result<Option<String>> {
        let mut tags = self.load_tags()?;
        let removed = tags.tags.remove(name);
        if removed.is_some() {
            self.save_tags(&tags)?;
        }
        Ok(removed)
    }

    pub fn tags_for(&self, digest: &str) -> Result<Vec<String>> {
        let tags = self.load_tags()?;
        Ok(tags
            .tags
            .iter()
            .filter(|(_, value)| value.as_str() == digest)
            .map(|(name, _)| name.clone())
            .collect())
    }

    pub fn resolve_image(&self, name: &str) -> Result<ImageRecord> {
        if name.starts_with("sha256:") {
            return self.load_image(name);
        }
        let tags = self.load_tags()?;
        if let Some(digest) = tags.tags.get(name) {
            return self.load_image(digest);
        }
        if let Ok(reference) = ImageReference::parse(name) {
            let canonical = reference.canonical_name();
            if let Some(digest) = tags.tags.get(&canonical) {
                return self.load_image(digest);
            }
            if let Some(digest) = &reference.digest {
                if self.image_record_path(digest)?.is_file() {
                    return self.load_image(digest);
                }
            }
        }
        // Allow image IDs (or unambiguous prefixes) as shown by `images`.
        if !name.contains('/') && name.len() >= 6 {
            let mut matches = Vec::new();
            if self.images_dir().is_dir() {
                for entry in fs::read_dir(self.images_dir())? {
                    let entry = entry?;
                    if !entry.file_type()?.is_dir() {
                        continue;
                    }
                    let hex = entry.file_name().to_string_lossy().to_string();
                    if hex.starts_with(name) && entry.path().join("image.json").is_file() {
                        matches.push(format!("sha256:{hex}"));
                    }
                }
            }
            matches.sort();
            matches.dedup();
            match matches.len() {
                1 => return self.load_image(&matches[0]),
                0 => {}
                _ => bail!("image id prefix is ambiguous: {name}"),
            }
        }
        bail!("image not found: {name}")
    }

    pub fn list_images(&self) -> Result<Vec<ImageRecord>> {
        let mut images = Vec::new();
        let dir = self.images_dir();
        if !dir.is_dir() {
            return Ok(images);
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let record_path = entry.path().join("image.json");
            if record_path.is_file() {
                if let Ok(record) = util::read_json::<ImageRecord>(&record_path) {
                    if entry.path().join("rootfs").is_dir() || is_vm_image(&record.config) {
                        images.push(record);
                    }
                }
            }
        }
        images.sort_by(|a, b| a.created.cmp(&b.created).then(a.digest.cmp(&b.digest)));
        Ok(images)
    }

    pub fn save_image(
        &self,
        record: &ImageRecord,
        manifest_bytes: &[u8],
        config_bytes: &[u8],
        staging_rootfs: Option<&Path>,
    ) -> Result<()> {
        let manifest_digest = sha256_bytes(manifest_bytes);
        if record.digest != manifest_digest {
            bail!(
                "internal error: manifest digest {} does not match record {}",
                manifest_digest,
                record.digest
            );
        }
        self.put_blob_bytes(&record.digest, manifest_bytes)?;
        self.put_blob_bytes(&record.config_digest, config_bytes)?;

        let image_dir = self.image_dir(&record.digest)?;
        fs::create_dir_all(&image_dir)?;

        if let Some(staging) = staging_rootfs {
            let target = image_dir.join("rootfs");
            if target.exists() {
                fs::remove_dir_all(&target)
                    .with_context(|| format!("removing {}", target.display()))?;
            }
            fs::rename(staging, &target).or_else(|_| {
                crate::rootfs::copy_tree(staging, &target)?;
                fs::remove_dir_all(staging).ok();
                Ok::<(), anyhow::Error>(())
            })?;
        }
        if !image_dir.join("rootfs").is_dir() && !is_vm_image(&record.config) {
            bail!(
                "image {} has no root filesystem; pulling or importing it again may help",
                record.digest
            );
        }

        util::atomic_write(&image_dir.join("manifest.json"), manifest_bytes)?;
        util::atomic_write(&image_dir.join("config.json"), config_bytes)?;
        util::write_json(&image_dir.join("image.json"), record)?;
        Ok(())
    }

    pub fn install_rootfs(&self, digest: &str, staging: &Path) -> Result<()> {
        let image_dir = self.image_dir(digest)?;
        fs::create_dir_all(&image_dir)?;
        let target = image_dir.join("rootfs");
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        fs::rename(staging, &target).or_else(|_| {
            crate::rootfs::copy_tree(staging, &target)?;
            fs::remove_dir_all(staging).ok();
            Ok::<(), anyhow::Error>(())
        })?;
        Ok(())
    }

    pub fn remove_image(&self, digest: &str) -> Result<()> {
        let image_dir = self.image_dir(digest)?;
        if image_dir.exists() {
            fs::remove_dir_all(&image_dir)
                .with_context(|| format!("removing {}", image_dir.display()))?;
        }
        self.gc_blobs()?;
        Ok(())
    }

    pub fn gc_blobs(&self) -> Result<()> {
        let mut referenced = BTreeSet::new();
        let images = self.list_images()?;
        // list_images skips images whose rootfs went missing, so also scan
        // metadata directly to avoid deleting blobs that are still needed.
        if let Ok(entries) = fs::read_dir(self.images_dir()) {
            for entry in entries.flatten() {
                let path = entry.path().join("image.json");
                if let Ok(record) = util::read_json::<ImageRecord>(&path) {
                    referenced.insert(record.digest.clone());
                    referenced.insert(record.config_digest.clone());
                    for layer in &record.manifest.layers {
                        referenced.insert(layer.digest.clone());
                    }
                }
            }
        }
        let _ = images;
        let blob_dir = self.root.join("blobs/sha256");
        if blob_dir.is_dir() {
            for entry in fs::read_dir(&blob_dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().to_string();
                let digest = format!("sha256:{name}");
                if !referenced.contains(&digest) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Store an uncompressed tar as a gzip OCI layer blob.
    /// Returns `(blob_digest, diff_id, compressed_size)`.
    pub fn store_layer_tar(&self, tar_path: &Path) -> Result<(String, String, u64)> {
        let gz_path = self
            .tmp_dir()
            .join(format!("layer-{}.tar.gz", util::random_hex(8)));
        let (digest, diff_id, size) = layer::finalize_layer_blob(tar_path, &gz_path)?;
        self.move_blob_file(&digest, &gz_path)?;
        let _ = fs::remove_file(tar_path);
        Ok((digest, diff_id, size))
    }

    /// Create a one-layer image from a staged rootfs. The staging directory is
    /// moved into the image store.
    pub fn create_single_layer_image(
        &self,
        tag: Option<&str>,
        staging_rootfs: &Path,
        mut config: ImageConfig,
        history: Vec<History>,
    ) -> Result<ImageRecord> {
        let work = self
            .tmp_dir()
            .join(format!("commit-{}.tar", util::random_hex(8)));
        layer::create_full_layer(staging_rootfs, &work)?;
        let (layer_digest, diff_id, layer_size) = self.store_layer_tar(&work)?;

        config.rootfs = RootFs {
            fs_type: "layers".to_string(),
            diff_ids: vec![diff_id],
        };
        config.history = history;
        if config.created.is_none() {
            config.created = Some(util::now_rfc3339());
        }
        if config.os.is_empty() {
            config.os = "haiku".to_string();
        }
        if config.architecture.is_empty() {
            config.architecture = "amd64".to_string();
        }
        let config_bytes = serde_json::to_vec_pretty(&config)?;
        let config_digest = sha256_bytes(&config_bytes);
        self.put_blob_bytes(&config_digest, &config_bytes)?;

        let manifest = OciManifest {
            schema_version: 2,
            media_type: Some(MEDIA_TYPE_OCI_MANIFEST.to_string()),
            config: Descriptor::new(MEDIA_TYPE_OCI_CONFIG, config_digest.clone(), config_bytes.len() as u64),
            layers: vec![Descriptor::new(
                MEDIA_TYPE_OCI_LAYER_GZIP,
                layer_digest.clone(),
                layer_size,
            )],
            annotations: None,
            subject: None,
            artifact_type: None,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let digest = sha256_bytes(&manifest_bytes);
        self.put_blob_bytes(&digest, &manifest_bytes)?;

        let record = ImageRecord {
            digest: digest.clone(),
            media_type: MEDIA_TYPE_OCI_MANIFEST.to_string(),
            manifest,
            config_digest,
            config,
            created: util::now_rfc3339(),
            size: layer_size + manifest_bytes.len() as u64,
        };
        self.save_image(&record, &manifest_bytes, &config_bytes, Some(staging_rootfs))?;
        if let Some(tag) = tag {
            self.upsert_tag(tag, &digest)?;
        }
        Ok(record)
    }
}

/// Linux images run in a VM: their layers are never unpacked on the host, so
/// they have no `rootfs/` directory in the store.
pub fn is_vm_image(config: &ImageConfig) -> bool {
    config.os == "linux"
}

pub fn parse_platform(value: &str) -> Result<(String, String, Option<String>)> {
    let parts: Vec<&str> = value.split('/').collect();
    if parts.len() < 2 {
        bail!("platform must be os/architecture[/variant], e.g. haiku/amd64");
    }
    Ok((
        parts[0].to_string(),
        parts[1].to_string(),
        parts.get(2).map(|s| s.to_string()),
    ))
}

pub fn platform_matches(
    platform: Option<&crate::oci::Platform>,
    os: &str,
    arch: &str,
    variant: Option<&str>,
) -> bool {
    let Some(platform) = platform else {
        return false;
    };
    let p_os = platform.os.as_deref().unwrap_or("");
    let p_arch = platform.architecture.as_deref().unwrap_or("");
    let arch_matches = p_arch == arch
        || (arch == "amd64" && p_arch == "x86_64")
        || (arch == "x86_64" && p_arch == "amd64");
    if p_os != os || !arch_matches {
        return false;
    }
    match variant {
        Some(variant) => platform.variant.as_deref().unwrap_or("") == variant,
        None => true,
    }
}
