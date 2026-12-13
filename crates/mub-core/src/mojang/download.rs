use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use tokio::sync::Semaphore;

use crate::error::{MubError, Result};
use crate::fs_util;

use super::VersionManager;

impl VersionManager {
    pub(crate) async fn run_download_batch<F>(
        &self,
        tasks: Vec<(String, PathBuf, Option<String>)>,
        max_concurrent: usize,
        on_progress: &F,
    ) -> Result<()>
    where
        F: Fn(String) + Send + Sync,
    {
        let total = tasks.len();
        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sem = Arc::new(Semaphore::new(max_concurrent.max(1)));
        let results: Vec<Result<()>> = stream::iter(tasks)
            .map(|(url, dest, sha1)| {
                let sem = Arc::clone(&sem);
                let done = Arc::clone(&done);
                async move {
                    let _permit = sem
                        .acquire()
                        .await
                        .map_err(|e| MubError::Download(format!("Semaphore error: {e}")))?;
                    let res = self.download_if_missing(&url, &dest, sha1.as_deref()).await;
                    let count = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if count.is_multiple_of(100) || count == total {
                        on_progress(format!("Files {count}/{total}"));
                    }
                    res
                }
            })
            .buffer_unordered(max_concurrent.max(1))
            .collect()
            .await;

        for res in results {
            res?;
        }
        Ok(())
    }

    pub(crate) async fn download_if_missing(
        &self,
        url: &str,
        dest: &Path,
        expected_sha1: Option<&str>,
    ) -> Result<()> {
        if dest.exists() {
            if let Some(expected) = expected_sha1 {
                let check_path = dest.to_path_buf();
                let exp = expected.to_string();
                let ok = tokio::task::spawn_blocking(move || {
                    fs_util::sha1_file(&check_path).map(|actual| actual.eq_ignore_ascii_case(&exp))
                })
                .await
                .map_err(|e| MubError::Download(format!("SHA-1 task failed: {e}")))??;
                if ok {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "GET {url} failed with status {}",
                resp.status()
            )));
        }
        let bytes = resp.bytes().await?.to_vec();
        if let Some(expected) = expected_sha1 {
            let actual = fs_util::sha1_hex(&bytes);
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(MubError::Download(format!(
                    "SHA-1 mismatch for {url}: expected {expected}, got {actual}"
                )));
            }
        }

        let dest_owned = dest.to_path_buf();
        tokio::task::spawn_blocking(move || fs_util::atomic_write_bytes(&dest_owned, &bytes))
            .await
            .map_err(|e| MubError::Download(format!("Write task failed: {e}")))??;
        Ok(())
    }
}
