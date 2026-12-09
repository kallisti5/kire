use anyhow::{bail, Context, Result};

/// A parsed OCI/Docker image reference.
///
/// Examples accepted:
///   alpine
///   alpine:3.20
///   docker.io/library/alpine:latest
///   ghcr.io/example/project:v1
///   localhost:5000/team/image@sha256:...
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageReference {
    /// Registry hostname, without a scheme. `docker.io` for shorthand names.
    pub registry: String,
    /// Repository path inside the registry, e.g. `library/alpine`.
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageReference {
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        if value.is_empty() {
            bail!("empty image reference");
        }
        if value.contains(char::is_whitespace) {
            bail!("invalid image reference: {value}");
        }

        let (name_part, digest) = match value.split_once('@') {
            Some((name, digest)) => {
                validate_digest(digest)?;
                (name, Some(digest.to_string()))
            }
            None => (value, None),
        };

        let (registry, repository) = if let Some((first, rest)) = name_part.split_once('/') {
            let looks_like_registry = first.contains('.')
                || first.contains(':')
                || first == "localhost"
                || first.starts_with("localhost:");
            if looks_like_registry {
                (first.to_string(), rest.to_string())
            } else {
                ("docker.io".to_string(), name_part.to_string())
            }
        } else {
            ("docker.io".to_string(), name_part.to_string())
        };

        if repository.is_empty() {
            bail!("image reference has an empty repository: {value}");
        }
        let mut repository = repository.trim_matches('/').to_string();
        if registry == "docker.io" && !repository.contains('/') {
            repository = format!("library/{repository}");
        }

        let mut tag = None;
        if digest.is_none() {
            if let Some((repo, candidate)) = repository.rsplit_once(':') {
                if !candidate.is_empty() && !candidate.contains('/') {
                    if candidate.contains('@') {
                        bail!("invalid image reference: {value}");
                    }
                    tag = Some(candidate.to_string());
                    repository = repo.to_string();
                }
            }
            if tag.is_none() {
                tag = Some("latest".to_string());
            }
        }

        let registry = normalize_registry(&registry)?;
        if repo_is_invalid(&repository) {
            bail!("invalid repository name: {repository}");
        }
        Ok(ImageReference {
            registry,
            repository,
            tag,
            digest,
        })
    }

    /// Name used for local tags. Docker Hub shorthand is preserved.
    pub fn canonical_name(&self) -> String {
        let repo = if self.registry == "docker.io" {
            self.repository
                .strip_prefix("library/")
                .unwrap_or(&self.repository)
        } else {
            &self.repository
        };
        match (&self.digest, &self.tag) {
            (Some(digest), _) => {
                if self.registry == "docker.io" {
                    format!("{repo}@{digest}")
                } else {
                    format!("{}/{repo}@{digest}", self.registry)
                }
            }
            (None, Some(tag)) => {
                if self.registry == "docker.io" {
                    format!("{repo}:{tag}")
                } else {
                    format!("{}/{repo}:{tag}", self.registry)
                }
            }
            (None, None) => repo.to_string(),
        }
    }

    /// The host used to talk to the registry API.
    pub fn api_registry(&self) -> &str {
        match self.registry.as_str() {
            "docker.io" => "registry-1.docker.io",
            other => other,
        }
    }

    /// The value used in `/v2/<name>/manifests/<reference>`.
    pub fn manifest_reference(&self) -> Result<String> {
        if let Some(digest) = &self.digest {
            Ok(digest.clone())
        } else {
            self.tag
                .clone()
                .with_context(|| "image reference has neither tag nor digest")
        }
    }

    pub fn display_name(&self) -> String {
        self.canonical_name()
    }

    pub fn with_tag(&self, tag: &str) -> Self {
        let mut out = self.clone();
        out.digest = None;
        out.tag = Some(tag.to_string());
        out
    }
}

fn normalize_registry(registry: &str) -> Result<String> {
    if registry.is_empty() {
        bail!("empty registry name");
    }
    // A scheme is not part of an OCI reference, but accepting it here makes
    // copy/pasted values friendlier.
    let registry = registry
        .strip_prefix("https://")
        .or_else(|| registry.strip_prefix("http://"))
        .unwrap_or(registry)
        .trim_end_matches('/');
    if registry.contains('/') {
        bail!("invalid registry name: {registry}");
    }
    Ok(registry.to_string())
}

fn validate_digest(digest: &str) -> Result<()> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        bail!("unsupported digest (only sha256 is supported): {digest}");
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("malformed sha256 digest: {digest}");
    }
    Ok(())
}

fn repo_is_invalid(repo: &str) -> bool {
    repo.is_empty()
        || repo.starts_with('/')
        || repo.ends_with('/')
        || repo.contains("//")
        || repo
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

pub fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shorthand() {
        let r = ImageReference::parse("alpine").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag.as_deref(), Some("latest"));
        assert_eq!(r.canonical_name(), "alpine:latest");
    }

    #[test]
    fn parses_registry_with_port() {
        let r = ImageReference::parse("localhost:5000/team/app:v1").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.repository, "team/app");
        assert_eq!(r.tag.as_deref(), Some("v1"));
        assert_eq!(r.canonical_name(), "localhost:5000/team/app:v1");
    }

    #[test]
    fn parses_digest() {
        let d = format!("sha256:{}", "a".repeat(64));
        let r = ImageReference::parse(&format!("ghcr.io/foo/bar@{d}")).unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "foo/bar");
        assert_eq!(r.tag, None);
        assert_eq!(r.digest.as_deref(), Some(d.as_str()));
    }

    #[test]
    fn parses_docker_hub_explicit() {
        let r = ImageReference::parse("docker.io/library/busybox:1.36").unwrap();
        assert_eq!(r.repository, "library/busybox");
        assert_eq!(r.canonical_name(), "busybox:1.36");
    }
}
