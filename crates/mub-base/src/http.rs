use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::Client;
use tokio::io::AsyncWriteExt;

use crate::error::Result;

pub fn user_agent() -> &'static str {
    static AGENT: OnceLock<String> = OnceLock::new();
    AGENT.get_or_init(|| format!("ModsUndBots/{}", crate::app_version()))
}

/// Shared HTTP client for JSON API calls with sensible connect + request timeouts.
pub fn api_client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(user_agent())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()?)
}

/// Shared HTTP client for streaming file/asset downloads without a short overall timeout.
pub fn download_client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(user_agent())
        .connect_timeout(Duration::from_secs(30))
        .build()?)
}

/// Download a response body into memory while reporting incremental byte progress.
pub async fn download_bytes_with_progress<F>(
    req: reqwest::RequestBuilder,
    mut on_progress: F,
) -> Result<Vec<u8>>
where
    F: FnMut(u64, Option<u64>),
{
    let resp = req.send().await?.error_for_status()?;
    let total = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut out = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut downloaded: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        out.extend_from_slice(&bytes);
        downloaded += bytes.len() as u64;
        on_progress(downloaded, total);
    }

    Ok(out)
}

/// Stream a response body directly to `dest` (via an async file handle) with byte progress.
pub async fn download_to_file_with_progress<F>(
    req: reqwest::RequestBuilder,
    dest: &Path,
    mut on_progress: F,
) -> Result<u64>
where
    F: FnMut(u64, Option<u64>),
{
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let resp = req.send().await?.error_for_status()?;
    let total = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(dest).await?;
    let mut downloaded: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        on_progress(downloaded, total);
    }
    file.flush().await?;
    Ok(downloaded)
}
