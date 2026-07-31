use crate::error::{DockerError, Result};
use bollard::auth::DockerCredentials;
use bollard::image::{BuildImageOptions, PushImageOptions, TagImageOptions};
use bollard::Docker;
use futures::StreamExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct DockerClient {
    docker: Docker,
}

#[derive(Debug, Clone)]
/// Parameters for building a Docker image from a context and Dockerfile.
pub struct BuildConfig {
    /// Dockerfile path relative to build context.
    pub dockerfile: String,
    /// Build context directory path.
    pub context: String,
    /// Tags to apply; first tag is used as primary build tag.
    pub tags: Vec<String>,
    /// Build arguments passed to Docker build.
    pub build_args: HashMap<String, String>,
}

#[derive(Debug, Clone)]
/// Parameters for pushing an image tag to a registry.
pub struct PushConfig {
    /// Repository/image name.
    pub image: String,
    /// Tag to push.
    pub tag: String,
    /// Optional registry hostname/prefix.
    pub registry: Option<String>,
    /// Optional registry credentials.
    pub credentials: Option<DockerCredentials>,
}

impl DockerClient {
    pub async fn new() -> Result<Self> {
        let docker = Docker::connect_with_local_defaults()
            .map_err(|e| DockerError::Bollard(e.to_string()))?;

        // Verify connection
        docker
            .ping()
            .await
            .map_err(|_| DockerError::DaemonNotAccessible)?;

        Ok(Self { docker })
    }

    pub async fn version(&self) -> Result<String> {
        let version = self
            .docker
            .version()
            .await
            .map_err(|e| DockerError::Bollard(e.to_string()))?;

        Ok(version.version.unwrap_or_else(|| "unknown".to_string()))
    }

    pub async fn build_image<F>(&self, config: &BuildConfig, on_progress: F) -> Result<String>
    where
        F: Fn(&str),
    {
        let context_path = Path::new(&config.context);
        let tar_path = self
            .create_build_context(context_path, &config.dockerfile)
            .await?;
        let tar_content = Self::read_tarball_bytes(&tar_path).await?;

        let primary_tag = config
            .tags
            .first()
            .cloned()
            .unwrap_or_else(|| "latest".to_string());

        let build_options = BuildImageOptions {
            dockerfile: config.dockerfile.clone(),
            t: primary_tag.clone(),
            rm: true,
            forcerm: true,
            buildargs: config.build_args.clone(),
            ..Default::default()
        };

        let mut stream = self
            .docker
            .build_image(build_options, None, Some(tar_content.into()));
        let mut image_id = String::new();
        let build_result = async {
            while let Some(result) = stream.next().await {
                match result {
                    Ok(output) => {
                        if let Some(stream_msg) = output.stream {
                            let msg = stream_msg.trim();
                            if !msg.is_empty() {
                                on_progress(msg);
                            }
                        }
                        if let Some(aux) = output.aux {
                            if let Some(id) = aux.id {
                                image_id = id;
                            }
                        }
                        if let Some(error) = output.error {
                            return Err(DockerError::BuildFailed(error).into());
                        }
                    }
                    Err(e) => {
                        return Err(DockerError::BuildFailed(e.to_string()).into());
                    }
                }
            }
            Ok::<(), crate::error::ApiForgeError>(())
        }
        .await;

        // Clean up temp tar file regardless of build outcome.
        let _ = tokio::fs::remove_file(&tar_path).await;
        build_result?;

        // Tag with additional tags
        for tag in config.tags.iter().skip(1) {
            self.tag_image(&primary_tag, tag).await?;
        }

        Ok(image_id)
    }

    async fn read_tarball_bytes(tar_path: &Path) -> Result<Vec<u8>> {
        let tar_path = tar_path.to_path_buf();

        tokio::task::spawn_blocking(move || {
            use std::io::{BufReader, Read};

            let file = std::fs::File::open(&tar_path).map_err(|e| {
                DockerError::BuildFailed(format!("Failed to open tarball {:?}: {}", tar_path, e))
            })?;
            let size = file.metadata().map(|m| m.len()).unwrap_or(0) as usize;

            let mut reader = BufReader::new(file);
            let mut bytes = Vec::with_capacity(size);
            reader.read_to_end(&mut bytes).map_err(|e| {
                DockerError::BuildFailed(format!("Failed to read tarball {:?}: {}", tar_path, e))
            })?;

            Ok(bytes)
        })
        .await
        .map_err(|e| DockerError::BuildFailed(format!("Tarball read task join failed: {}", e)))?
    }

    async fn create_build_context(&self, context_path: &Path, dockerfile: &str) -> Result<PathBuf> {
        let context_path = context_path.to_path_buf();
        let dockerfile = dockerfile.replace('\\', "/");
        tokio::task::spawn_blocking(move || {
            Self::create_build_context_sync(&context_path, &dockerfile)
        })
        .await
        .map_err(|e| DockerError::BuildFailed(format!("Build context task join failed: {}", e)))?
    }

    fn create_build_context_sync(context_path: &Path, dockerfile: &str) -> Result<PathBuf> {
        use std::fs::File as StdFile;
        use std::io::BufWriter;

        let tar_path =
            std::env::temp_dir().join(format!("docker_context_{}.tar", uuid::Uuid::new_v4()));

        // Respect the project's .dockerignore (if any) so the build context
        // matches Docker's own behavior instead of hardcoded skips.
        let ignore = DockerIgnore::load(context_path);

        // Create tar archive using Rust tar crate (cross-platform)
        let tar_file = StdFile::create(&tar_path)
            .map_err(|e| DockerError::BuildFailed(format!("Failed to create tar file: {}", e)))?;
        let writer = BufWriter::new(tar_file);
        let mut archive = tar::Builder::new(writer);

        // Recursively add all files from context directory
        Self::add_dir_to_tar(
            &mut archive,
            context_path,
            Path::new(""),
            &ignore,
            dockerfile,
        )?;

        archive
            .finish()
            .map_err(|e| DockerError::BuildFailed(format!("Failed to finalize tar: {}", e)))?;

        Ok(tar_path)
    }

    /// Recursively adds directory contents to the tar archive, honoring
    /// `.dockerignore`. The `.git` directory is always excluded (it is never a
    /// build input and would bloat the context) and the configured Dockerfile
    /// is always included even if a pattern would otherwise match it.
    fn add_dir_to_tar<W: std::io::Write>(
        archive: &mut tar::Builder<W>,
        base_path: &Path,
        relative_path: &Path,
        ignore: &DockerIgnore,
        dockerfile: &str,
    ) -> Result<()> {
        let full_path = base_path.join(relative_path);

        let entries = std::fs::read_dir(&full_path).map_err(|e| {
            DockerError::BuildFailed(format!("Failed to read directory {:?}: {}", full_path, e))
        })?;

        for entry in entries {
            let entry = entry
                .map_err(|e| DockerError::BuildFailed(format!("Failed to read entry: {}", e)))?;

            let file_name = entry.file_name();
            let entry_relative = relative_path.join(&file_name);
            let entry_path = entry.path();
            // Context-relative path with forward slashes, for matching.
            let rel = entry_relative.to_string_lossy().replace('\\', "/");

            // The repo's git metadata is never a build input.
            if rel == ".git" || rel.starts_with(".git/") {
                continue;
            }

            let metadata = entry.metadata().map_err(|e| {
                DockerError::BuildFailed(format!(
                    "Failed to get metadata for {:?}: {}",
                    entry_path, e
                ))
            })?;

            let is_dockerfile = rel == dockerfile;

            if metadata.is_dir() {
                // Prune ignored directories for speed, unless the Dockerfile
                // lives inside one (then we must descend to reach it).
                let dockerfile_inside = dockerfile.starts_with(&format!("{}/", rel));
                if !is_dockerfile && !dockerfile_inside && ignore.is_ignored(&rel) {
                    continue;
                }
                Self::add_dir_to_tar(archive, base_path, &entry_relative, ignore, dockerfile)?;
            } else if metadata.is_file() {
                if !is_dockerfile && ignore.is_ignored(&rel) {
                    continue;
                }
                let mut file = std::fs::File::open(&entry_path).map_err(|e| {
                    DockerError::BuildFailed(format!("Failed to open file {:?}: {}", entry_path, e))
                })?;

                archive
                    .append_file(entry_relative, &mut file)
                    .map_err(|e| {
                        DockerError::BuildFailed(format!(
                            "Failed to add file {:?} to tar: {}",
                            entry_path, e
                        ))
                    })?;
            }
        }

        Ok(())
    }

    pub async fn tag_image(&self, source: &str, target: &str) -> Result<()> {
        let (repo, tag) = parse_image_tag(target);

        let options = TagImageOptions { repo, tag };

        self.docker
            .tag_image(source, Some(options))
            .await
            .map_err(|e| DockerError::TagFailed(e.to_string()))?;

        Ok(())
    }

    pub async fn push_image<F>(&self, config: &PushConfig, on_progress: F) -> Result<()>
    where
        F: Fn(&str),
    {
        let image_name = if let Some(ref registry) = config.registry {
            format!("{}/{}", registry, config.image)
        } else {
            config.image.clone()
        };

        let full_image = format!("{}:{}", image_name, config.tag);

        let options = PushImageOptions {
            tag: config.tag.clone(),
        };

        let mut stream =
            self.docker
                .push_image(&image_name, Some(options), config.credentials.clone());

        while let Some(result) = stream.next().await {
            match result {
                Ok(output) => {
                    if let Some(status) = output.status {
                        on_progress(&status);
                    }
                    if let Some(error) = output.error {
                        return Err(DockerError::PushFailed(error).into());
                    }
                }
                Err(e) => {
                    return Err(DockerError::PushFailed(e.to_string()).into());
                }
            }
        }

        on_progress(&format!("Pushed {}", full_image));
        Ok(())
    }

    pub async fn image_exists(&self, image: &str, tag: &str) -> Result<bool> {
        let full_name = format!("{}:{}", image, tag);
        match self.docker.inspect_image(&full_name).await {
            Ok(_) => Ok(true),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(false),
            Err(e) => Err(DockerError::Bollard(e.to_string()).into()),
        }
    }
}

fn parse_image_tag(image: &str) -> (String, String) {
    if let Some((repo, tag)) = image.rsplit_once(':') {
        (repo.to_string(), tag.to_string())
    } else {
        (image.to_string(), "latest".to_string())
    }
}

/// A compiled `.dockerignore` ruleset. Patterns are matched against
/// context-relative, forward-slash paths. Supports comments, `!` negation
/// (last match wins), `*`/`?` single-segment globs, and `**` cross-segment
/// globs — the common subset of Docker's ignore syntax.
///
/// Limitation: re-including a file via `!` when its parent directory is
/// excluded is not supported (ignored directories are pruned for speed).
struct DockerIgnore {
    rules: Vec<IgnoreRule>,
}

struct IgnoreRule {
    negated: bool,
    re: regex::Regex,
}

impl DockerIgnore {
    fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    fn load(context_root: &Path) -> Self {
        match std::fs::read_to_string(context_root.join(".dockerignore")) {
            Ok(content) => Self::parse(&content),
            Err(_) => Self::empty(),
        }
    }

    fn parse(content: &str) -> Self {
        let mut rules = Vec::new();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, pattern) = match line.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, line),
            };
            if let Some(re) = compile_dockerignore_pattern(pattern) {
                rules.push(IgnoreRule { negated, re });
            }
        }
        Self { rules }
    }

    /// Whether `rel` (context-relative, forward-slash) is excluded.
    fn is_ignored(&self, rel: &str) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.re.is_match(rel) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// Translate a `.dockerignore` glob into an anchored regex that also matches
/// anything nested under a matched directory (so `node_modules` excludes
/// `node_modules/pkg/index.js`).
fn compile_dockerignore_pattern(pattern: &str) -> Option<regex::Regex> {
    let pattern = pattern.trim_start_matches("./");
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
    if pattern.is_empty() {
        return None;
    }

    let bytes = pattern.as_bytes();
    let mut re = String::from("^");
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        match c {
            '*' => {
                if bytes.get(i + 1).map(|b| *b as char) == Some('*') {
                    // "**" — matches across path separators.
                    i += 1;
                    if bytes.get(i + 1).map(|b| *b as char) == Some('/') {
                        // "**/" collapses to an optional leading path.
                        i += 1;
                        re.push_str("(?:.*/)?");
                    } else {
                        re.push_str(".*");
                    }
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                re.push('\\');
                re.push(c);
            }
            other => re.push(other),
        }
        i += 1;
    }
    // Match the path itself or any descendant (directory semantics).
    re.push_str("(?:/.*)?$");
    regex::Regex::new(&re).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignore(patterns: &str) -> DockerIgnore {
        DockerIgnore::parse(patterns)
    }

    #[test]
    fn matches_directory_and_contents() {
        let ig = ignore("node_modules\ntarget\n");
        assert!(ig.is_ignored("node_modules"));
        assert!(ig.is_ignored("node_modules/pkg/index.js"));
        assert!(ig.is_ignored("target/debug/app"));
        assert!(!ig.is_ignored("src/main.rs"));
    }

    #[test]
    fn root_anchored_suffix_glob() {
        let ig = ignore("*.log");
        assert!(ig.is_ignored("server.log"));
        // `*` does not cross a path separator, matching Docker semantics.
        assert!(!ig.is_ignored("logs/server.log"));
    }

    #[test]
    fn double_star_crosses_segments() {
        let ig = ignore("**/*.tmp");
        assert!(ig.is_ignored("a.tmp"));
        assert!(ig.is_ignored("a/b/c.tmp"));
        assert!(!ig.is_ignored("a/b/c.txt"));
    }

    #[test]
    fn negation_reincludes_file() {
        let ig = ignore("*.log\n!keep.log\n");
        assert!(ig.is_ignored("debug.log"));
        assert!(!ig.is_ignored("keep.log"));
    }

    #[test]
    fn comments_and_blanks_ignored() {
        let ig = ignore("# a comment\n\n  \nsecret.txt\n");
        assert!(ig.is_ignored("secret.txt"));
        assert!(!ig.is_ignored("public.txt"));
    }

    #[test]
    fn empty_ignore_matches_nothing() {
        let ig = DockerIgnore::empty();
        assert!(!ig.is_ignored("anything/at/all"));
    }
}
