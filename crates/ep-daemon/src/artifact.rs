//! Simple M0 artifact store for large results (memory dumps etc.).
//!
//! Large payloads are written to disk and returned as `{ summary, file, artifact_id }`
//! so they never inflate the default JSON output. M1 replaces this with the
//! daemon's persistent artifact library; the reference contract stays unchanged.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::{error::codes, ArtifactId, ArtifactRef, ErrorCategory, ErrorInfo};

/// Directory-backed store for large result artifacts.
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    dir: PathBuf,
}

impl ArtifactStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Default artifact directory under the OS temporary directory.
    pub fn default_dir() -> PathBuf {
        std::env::temp_dir().join("embedpilot").join("artifacts")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Persist `bytes` and return the evidence reference triple.
    pub fn store_bytes(
        &self,
        summary: impl Into<String>,
        extension: Option<&str>,
        bytes: &[u8],
    ) -> Result<ArtifactRef, ErrorInfo> {
        let artifact_id = ArtifactId::generate();
        let file_name = match extension {
            Some(ext) if !ext.trim().is_empty() => {
                format!("{}.{}", artifact_id.as_str(), ext.trim_start_matches('.'))
            }
            _ => artifact_id.as_str().to_owned(),
        };
        fs::create_dir_all(&self.dir).map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!("无法创建产物目录 {}: {err}", self.dir.display()),
            )
            .next_action("检查临时目录写权限，或在后续配置 daemon 产物目录")
        })?;
        let file = self.dir.join(file_name);
        fs::write(&file, bytes).map_err(|err| {
            ErrorInfo::new(
                codes::INTERNAL_ERROR,
                ErrorCategory::Probe,
                format!("无法写入产物文件 {}: {err}", file.display()),
            )
            .next_action("检查磁盘空间与目录写权限")
        })?;
        Ok(ArtifactRef {
            summary: summary.into(),
            file: file.to_string_lossy().into_owned(),
            artifact_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_bytes_and_returns_reference() {
        let dir =
            std::env::temp_dir().join(format!("embedpilot-test-artifacts-{}", std::process::id()));
        let store = ArtifactStore::new(dir.clone());
        let reference = store
            .store_bytes("4 bytes test", Some("bin"), &[1, 2, 3, 4])
            .unwrap();
        assert!(reference.artifact_id.as_str().starts_with("art-"));
        assert!(reference.file.ends_with(".bin"));
        assert_eq!(fs::read(&reference.file).unwrap(), vec![1, 2, 3, 4]);
        let _ = fs::remove_dir_all(&dir);
    }
}
