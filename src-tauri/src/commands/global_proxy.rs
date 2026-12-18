//! 代理服务器池相关命令
//!
//! 提供代理服务器池与出站代理相关的 Tauri 命令。

use super::run_db_task;
use crate::database::dao::proxy_servers::{DeleteProxyServerResult, ProxyServer};
use crate::database::Database;
use crate::proxy::http_client;
use crate::store::AppState;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 写库和应用代理要按同一顺序完成，避免运行态与数据库记录不一致。
static PROXY_UPDATE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyServerPayload {
    pub id: String,
    pub name: String,
    pub url: String,
    pub sort_index: Option<i64>,
}

#[tauri::command]
pub fn get_proxy_servers(state: tauri::State<'_, AppState>) -> Result<Vec<ProxyServer>, String> {
    state.db.list_proxy_servers().map_err(|e| e.to_string())
}

/// Inspect the selected outbound route without persisting or changing it.
#[tauri::command]
pub async fn diagnose_ip(url: String) -> Result<crate::services::ip_diagnostics::IpReport, String> {
    crate::services::ip_diagnostics::diagnose(&url).await
}

/// 获取全局代理 URL
///
/// 返回当前配置的代理 URL，null 表示直连。
#[tauri::command]
pub async fn get_global_proxy_url(
    state: tauri::State<'_, AppState>,
) -> Result<Option<String>, String> {
    let result = run_db_task(&state, |state| state.db.get_global_proxy_url()).await?;
    log::debug!(
        "[GlobalProxy] [GP-010] Read from database: {}",
        result
            .as_ref()
            .map(|u| http_client::mask_url(u))
            .unwrap_or_else(|| "None".to_string())
    );
    Ok(result)
}

#[tauri::command]
pub fn save_proxy_servers(
    state: tauri::State<'_, AppState>,
    proxy_servers: Vec<ProxyServerPayload>,
) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp_millis();
    for item in proxy_servers {
        let name = item.name.trim();
        let url = item.url.trim();
        if name.is_empty() {
            return Err("Proxy server name is required".to_string());
        }
        if url.is_empty() {
            return Err("Proxy server URL is required".to_string());
        }

        http_client::validate_proxy(Some(url))?;

        let existing = state
            .db
            .get_proxy_server_by_id(&item.id)
            .map_err(|e| e.to_string())?;
        let created_at = existing.as_ref().map(|v| v.created_at).unwrap_or(now);

        state
            .db
            .save_proxy_server(&ProxyServer {
                id: item.id,
                name: name.to_string(),
                url: url.to_string(),
                sort_index: item.sort_index,
                created_at,
                updated_at: now,
            })
            .map_err(map_proxy_server_db_error)?;
    }

    Ok(())
}

#[tauri::command]
pub async fn set_global_proxy_url(
    state: tauri::State<'_, AppState>,
    url: String,
) -> Result<(), String> {
    // 调试：显示接收到的 URL 信息（不包含敏感内容）
    let has_auth = url.contains('@') && (url.starts_with("http://") || url.starts_with("socks"));
    log::debug!(
        "[GlobalProxy] [GP-011] Received URL: length={}, has_auth={}",
        url.len(),
        has_auth
    );

    let url_opt = if url.trim().is_empty() {
        None
    } else {
        Some(url.as_str())
    };

    // 1. 先验证代理配置是否有效（不应用）
    http_client::validate_proxy(url_opt)?;

    let stored = url_opt.map(str::to_owned);
    run_db_task(&state, move |state| {
        let _update = PROXY_UPDATE
            .lock()
            .map_err(|_| "Failed to lock global proxy update".to_string())?;
        state
            .db
            .set_global_proxy_url(stored.as_deref())
            .map_err(|e| e.to_string())?;
        http_client::apply_proxy(stored.as_deref())
    })
    .await?;

    log::info!(
        "[GlobalProxy] [GP-009] Configuration updated: {}",
        url_opt
            .map(http_client::mask_url)
            .unwrap_or_else(|| "direct connection".to_string())
    );

    Ok(())
}

#[tauri::command]
pub fn delete_proxy_server(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<DeleteProxyServerResult, String> {
    state.db.delete_proxy_server(&id).map_err(|e| e.to_string())
}

/// 按数据库里的全局代理重建运行态
///
/// WebDAV / S3 下载、SQL 导入、备份恢复会整表替换 settings，运行态的代理要跟着新库走：
/// 新库没配代理就切回直连。新库里的代理无效时同样切回直连（重启后启动流程也是直连），
/// 错误交给调用方作为导入后的警告。
pub(crate) fn reload_global_proxy_from_db(db: &Database) -> Result<(), String> {
    let _update = PROXY_UPDATE
        .lock()
        .map_err(|_| "Failed to lock global proxy update".to_string())?;
    let stored = db.get_global_proxy_url().map_err(|e| e.to_string())?;
    if let Err(error) = http_client::apply_proxy(stored.as_deref()) {
        let _ = http_client::apply_proxy(None);
        return Err(error);
    }
    Ok(())
}

/// 代理测试结果
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyTestResult {
    pub success: bool,
    pub latency_ms: u64,
    pub error: Option<String>,
}

#[tauri::command]
pub async fn test_proxy_url(url: String) -> Result<ProxyTestResult, String> {
    if url.trim().is_empty() {
        return Err("Proxy URL is empty".to_string());
    }

    let start = Instant::now();
    let proxy = reqwest::Proxy::all(&url).map_err(|e| format!("Invalid proxy URL: {e}"))?;

    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("Failed to build client: {e}"))?;

    let test_urls = [
        "https://httpbin.org/get",
        "https://www.google.com",
        "https://api.anthropic.com",
    ];

    let mut last_error = None;

    for test_url in test_urls {
        match client.head(test_url).send().await {
            Ok(resp) => {
                let latency = start.elapsed().as_millis() as u64;
                log::debug!(
                    "[ProxyPool] Test successful: {} -> {} via {} ({}ms)",
                    http_client::mask_url(&url),
                    test_url,
                    resp.status(),
                    latency
                );
                return Ok(ProxyTestResult {
                    success: true,
                    latency_ms: latency,
                    error: None,
                });
            }
            Err(e) => {
                log::debug!("[ProxyPool] Test to {test_url} failed: {e}");
                last_error = Some(e);
            }
        }
    }

    let latency = start.elapsed().as_millis() as u64;
    let error_msg = last_error
        .map(|e| e.to_string())
        .unwrap_or_else(|| "All test targets failed".to_string());

    Ok(ProxyTestResult {
        success: false,
        latency_ms: latency,
        error: Some(error_msg),
    })
}

/// 出站代理状态信息
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamProxyStatus {
    /// 是否启用代理
    pub enabled: bool,
    /// 代理 URL
    pub proxy_url: Option<String>,
}

/// 检测到的代理信息
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedProxy {
    pub url: String,
    pub proxy_type: String,
    pub port: u16,
}

const PROXY_PORTS: &[(u16, &str, bool)] = &[
    (7890, "http", true),
    (7891, "socks5", false),
    (1080, "socks5", false),
    (8080, "http", false),
    (8888, "http", false),
    (3128, "http", false),
    (10808, "socks5", false),
    (10809, "http", false),
];

#[tauri::command]
pub async fn scan_local_proxies() -> Vec<DetectedProxy> {
    tokio::task::spawn_blocking(|| {
        let mut found = Vec::new();

        for &(port, primary_type, is_mixed) in PROXY_PORTS {
            let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            if TcpStream::connect_timeout(&addr.into(), Duration::from_millis(100)).is_ok() {
                found.push(DetectedProxy {
                    url: format!("{primary_type}://127.0.0.1:{port}"),
                    proxy_type: primary_type.to_string(),
                    port,
                });

                if is_mixed {
                    let alt_type = if primary_type == "http" {
                        "socks5"
                    } else {
                        "http"
                    };
                    found.push(DetectedProxy {
                        url: format!("{alt_type}://127.0.0.1:{port}"),
                        proxy_type: alt_type.to_string(),
                        port,
                    });
                }
            }
        }

        found
    })
    .await
    .unwrap_or_default()
}

fn map_proxy_server_db_error(error: crate::error::AppError) -> String {
    let text = error.to_string();
    if text.contains("UNIQUE constraint failed: proxy_servers.name") {
        return "Proxy server name must be unique".to_string();
    }
    if text.contains("UNIQUE constraint failed: proxy_servers.url") {
        return "Proxy server URL must be unique".to_string();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::reload_global_proxy_from_db;
    use crate::database::Database;
    use crate::proxy::http_client::{apply_proxy, get_current_proxy_url, lock_proxy_env};

    #[test]
    #[serial_test::serial]
    fn reload_follows_the_database_proxy_including_clearing_it() {
        let _lock = lock_proxy_env();
        let previous = get_current_proxy_url();
        let db = Database::memory().expect("memory db");

        apply_proxy(None).expect("start direct");
        db.set_global_proxy_url(Some("http://127.0.0.1:7890"))
            .expect("store proxy");
        reload_global_proxy_from_db(&db).expect("reload proxy");
        assert_eq!(
            get_current_proxy_url().as_deref(),
            Some("http://127.0.0.1:7890")
        );

        db.set_global_proxy_url(None).expect("clear proxy");
        reload_global_proxy_from_db(&db).expect("reload direct");
        assert_eq!(get_current_proxy_url(), None);

        apply_proxy(Some("http://127.0.0.1:7890")).expect("apply old proxy");
        db.set_global_proxy_url(Some("://bad-proxy"))
            .expect("store invalid proxy");
        assert!(reload_global_proxy_from_db(&db).is_err());
        assert_eq!(get_current_proxy_url(), None);

        apply_proxy(previous.as_deref()).expect("restore proxy");
    }
}
