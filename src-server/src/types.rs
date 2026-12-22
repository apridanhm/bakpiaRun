use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::config::Config;
use crate::logger::Logger;
use crate::metrics::Metrics;
use crate::pool_manager::PoolManager;
use crate::queue::JobQueue;
use crate::rate_limiter::RateLimiter;

#[derive(Debug, Serialize)]
pub struct PhpRequest {
    pub method: String,
    pub uri: String,
    pub file_path: String,
    pub query_string: String,
    pub query_params: HashMap<String, String>,
    pub post_params: HashMap<String, String>,
    pub cookies: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: String,
    pub content_type: String,
    pub content_length: String,
    pub remote_addr: String,
    pub files: HashMap<String, Vec<FileInfo>>,
}

#[derive(Debug, Serialize)]
pub struct FileInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub content_type: String,
    pub size: usize,
    pub tmp_path: String,
}

#[derive(Debug, Deserialize)]
pub struct PhpResponse {
    pub status: u16,
    pub body: String,
    pub memory: u64,
    pub peak: u64,
    #[serde(default, deserialize_with = "deserialize_headers_map_or_seq")]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub cookies: Vec<String>,
}

fn deserialize_headers_map_or_seq<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum MapOrSeq {
        Map(HashMap<String, String>),
        Seq(#[allow(dead_code)] Vec<serde_json::Value>),
    }

    match MapOrSeq::deserialize(deserializer)? {
        MapOrSeq::Map(m) => Ok(m),
        MapOrSeq::Seq(_) => Ok(HashMap::new()),
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<Arc<Config>>>,
    pub pool_manager: Arc<RwLock<PoolManager>>,
    pub metrics: Arc<Metrics>,
    pub logger: Arc<Logger>,
    pub rate_limiter: Arc<RateLimiter>,
    pub queue: Option<Arc<JobQueue>>,
}
