//! pintt-catch：替 pintt-imager 代抓圖片的小型中繼。
//!
//! 正式機連某些圖床有網路問題時，pintt-imager 把那些圖床的圖片網址送來這裡，
//! 由這台機器去抓，再把結果原樣回傳。
//!
//! 介面：`GET /fetch?url=<https 網址>`
//! - 圖床的回應（狀態碼、Content-Type、Location、內容）原樣回傳，並加上 `x-catch-upstream: 1`
//! - 不跟隨轉址：3xx 連同 Location 回傳，由 pintt-imager 依自己的白名單決定要不要跟
//! - 本服務自己產生的錯誤沒有 `x-catch-upstream`，改帶 `x-catch-error: <原因>`：
//!   502 = 連不到圖床（可重試）、413 = 超過大小上限、400/403 = 設定或網址問題
//!
//! `GET /healthz`：健康檢查
//!
//! 安全：
//! - 只接受 ALLOW_IPS 裡的來源 IP（健康檢查另外允許本機）
//! - 只抓 https、預設埠、不含帳密的網址；ALLOW_HOSTS 有設定時只抓那些網域（含子網域）
//! - 自訂 DNS 解析，只連公網位址（不能被拿來打內網）；不使用環境變數裡的代理
//! - 大小上限、逾時、同時處理數上限

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{info, warn};
use url::Url;

struct App {
    allow_ips: Vec<IpAddr>,
    /// 空的 = 任何公網網域都可以
    allow_hosts: Vec<String>,
    max_bytes: usize,
    slots: Semaphore,
    http: reqwest::Client,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn list(s: &str) -> Vec<String> {
    s.split([',', ' ', '\n']).map(|x| x.trim().trim_matches('.').to_ascii_lowercase()).filter(|x| !x.is_empty()).collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let listen: SocketAddr = env_or("LISTEN", "127.0.0.1:8790").parse().context("LISTEN 必須是 IP:埠")?;
    let allow_ips = list(&env_or("ALLOW_IPS", ""))
        .iter()
        .map(|s| s.parse::<IpAddr>().with_context(|| format!("ALLOW_IPS 裡的 {s} 不是 IP")))
        .collect::<Result<Vec<_>>>()?;
    if allow_ips.is_empty() {
        bail!("必須設定 ALLOW_IPS（允許呼叫本服務的來源 IP，以逗號分隔）");
    }
    let allow_hosts = list(&env_or("ALLOW_HOSTS", ""));
    let max_mb: usize = env_or("MAX_MB", "50").parse().context("MAX_MB 必須是整數")?;
    let concurrency: usize = env_or("CONCURRENCY", "4").parse().context("CONCURRENCY 必須是整數")?;
    let ua = env_or("USER_AGENT", "pintt-mirror/0.1 (+https://pintt.cc)");

    let http = reqwest::Client::builder()
        .user_agent(ua)
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(PublicOnlyResolver))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .build()?;
    let app = Arc::new(App {
        allow_ips,
        allow_hosts,
        max_bytes: max_mb.clamp(1, 200) * 1024 * 1024,
        slots: Semaphore::new(concurrency.clamp(1, 32)),
        http,
    });

    let router = Router::new()
        .route("/fetch", get(fetch))
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("無法監聽 {listen}"))?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        %listen,
        allow_ips = ?app.allow_ips,
        allow_hosts = ?app.allow_hosts,
        max_mb,
        "pintt-catch 啟動"
    );
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            info!("結束");
        })
        .await?;
    Ok(())
}

fn canon(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// 來源 IP 檢查：只有 ALLOW_IPS 能用；健康檢查另外允許本機
async fn guard(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    let ip = canon(peer.ip());
    let ok = app.allow_ips.contains(&ip) || (ip.is_loopback() && req.uri().path() == "/healthz");
    if !ok {
        warn!(%ip, path = req.uri().path(), "拒絕：來源 IP 不在允許清單");
        return catch_error(StatusCode::FORBIDDEN, "來源 IP 不在允許清單");
    }
    next.run(req).await
}

fn catch_error(status: StatusCode, why: &str) -> Response {
    // header 只能放 ASCII：中文原因放內容，header 放簡短代碼
    let code = match status {
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::BAD_REQUEST => "bad-request",
        StatusCode::PAYLOAD_TOO_LARGE => "too-large",
        StatusCode::BAD_GATEWAY => "upstream",
        _ => "error",
    };
    let mut r = (status, why.to_string()).into_response();
    r.headers_mut().insert("x-catch-error", HeaderValue::from_static(code));
    r
}

#[derive(Deserialize)]
struct FetchQ {
    url: String,
}

/// 檢查要抓的網址：https、預設埠、無帳密、網域在 ALLOW_HOSTS（有設定時）
fn check_url(raw: &str, allow_hosts: &[String]) -> Result<Url, &'static str> {
    let u = Url::parse(raw).map_err(|_| "網址無法解析")?;
    if u.scheme() != "https" {
        return Err("只接受 https");
    }
    if u.port().is_some() {
        return Err("不接受非預設連接埠");
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("網址不能含帳密");
    }
    let Some(url::Host::Domain(host)) = u.host() else { return Err("必須是網域名稱，不能是 IP") };
    let host = host.to_ascii_lowercase();
    if !allow_hosts.is_empty() && !allow_hosts.iter().any(|d| host == *d || host.ends_with(&format!(".{d}"))) {
        return Err("網域不在 ALLOW_HOSTS");
    }
    Ok(u)
}

async fn fetch(State(app): State<Arc<App>>, Query(q): Query<FetchQ>, req_headers: axum::http::HeaderMap) -> Response {
    let url = match check_url(&q.url, &app.allow_hosts) {
        Ok(u) => u,
        Err(why) => {
            warn!(url = %q.url.chars().take(200).collect::<String>(), why, "拒絕");
            return catch_error(StatusCode::BAD_REQUEST, why);
        }
    };
    let _slot = app.slots.acquire().await.expect("semaphore");
    let started = Instant::now();
    let accept = req_headers
        .get(header::ACCEPT)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("image/webp,image/png,image/jpeg,image/gif;q=0.9,*/*;q=0.1"));

    let mut resp = match app.http.get(url.clone()).header(header::ACCEPT, accept).send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(%url, error = %e, "連不到圖床");
            return catch_error(StatusCode::BAD_GATEWAY, &format!("連不到圖床：{e}"));
        }
    };
    let status = resp.status();
    let declared = resp.content_length();
    if declared.is_some_and(|n| n > app.max_bytes as u64) {
        info!(%url, status = status.as_u16(), declared, "超過大小上限");
        return catch_error(StatusCode::PAYLOAD_TOO_LARGE, "超過大小上限");
    }
    let mut out = Response::builder().status(status.as_u16()).header("x-catch-upstream", "1");
    for h in [header::CONTENT_TYPE, header::LOCATION] {
        if let Some(v) = resp.headers().get(&h) {
            out = out.header(h, v.as_bytes());
        }
    }
    let mut body = Vec::with_capacity(declared.unwrap_or(256 * 1024).min(app.max_bytes as u64) as usize);
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                if body.len() + c.len() > app.max_bytes {
                    info!(%url, "超過大小上限");
                    return catch_error(StatusCode::PAYLOAD_TOO_LARGE, "超過大小上限");
                }
                body.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(e) => {
                warn!(%url, error = %e, "下載中斷");
                return catch_error(StatusCode::BAD_GATEWAY, &format!("下載中斷：{e}"));
            }
        }
    }
    info!(%url, status = status.as_u16(), bytes = body.len(), ms = started.elapsed().as_millis() as u64, "代抓");
    out.body(Body::from(body)).unwrap_or_else(|_| catch_error(StatusCode::BAD_GATEWAY, "圖床回應的標頭不合法"))
}

// ---------- 只連公網位址（與 pintt-imager 相同的規則） ----------

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && s[0] != 0x2002
                && v6 != Ipv6Addr::UNSPECIFIED
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || o[0] >= 240)
}

struct PublicOnlyResolver;

impl Resolve for PublicOnlyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.filter(|a| is_public_ip(a.ip())).collect();
            if addrs.is_empty() {
                return Err(format!("{host} 沒有可用的公網位址").into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rules() {
        let imgur = vec!["imgur.com".to_string()];
        assert!(check_url("https://i.imgur.com/abc.jpeg", &imgur).is_ok());
        assert!(check_url("https://imgur.com/abc", &imgur).is_ok());
        assert!(check_url("https://evilimgur.com/abc", &imgur).is_err());
        assert!(check_url("https://imgur.com.evil.com/abc", &imgur).is_err());
        assert!(check_url("http://i.imgur.com/abc.jpeg", &imgur).is_err());
        assert!(check_url("https://i.imgur.com:8443/a", &imgur).is_err());
        assert!(check_url("https://u:p@i.imgur.com/a", &imgur).is_err());
        assert!(check_url("https://127.0.0.1/a", &[]).is_err());
        assert!(check_url("https://[::1]/a", &[]).is_err());
        assert!(check_url("https://example.com/a", &[]).is_ok());
    }

    #[test]
    fn blocks_internal_addresses() {
        for s in ["127.0.0.1", "10.1.2.3", "192.168.1.10", "100.64.0.1", "169.254.169.254", "::1", "fd7a:115c:a1e0::3", "::ffff:127.0.0.1"] {
            assert!(!is_public_ip(s.parse().unwrap()), "{s} 應被擋下");
        }
        for s in ["151.101.0.193", "2606:4700::6810:84e5"] {
            assert!(is_public_ip(s.parse().unwrap()), "{s} 應允許");
        }
    }

    #[test]
    fn mapped_peer() {
        assert_eq!(canon("::ffff:192.0.2.7".parse().unwrap()), "192.0.2.7".parse::<IpAddr>().unwrap());
    }
}
