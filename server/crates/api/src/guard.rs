//! 请求防护。后端只监听回环地址，登录鉴权在 `auth.rs`；这一层挡住"浏览器里别的网页"对本机接口的攻击：
//!
//! - `Host` 必须在白名单内（挡 DNS 重绑定：evil.com 解析到 127.0.0.1 时，Host 是 evil.com）。
//! - 带 `Origin` 的请求，Origin 必须在白名单内（挡跨站请求）。`Sec-Fetch-Site: cross-site` 直接拒绝。
//! - 非 GET / HEAD 必须是 `Content-Type: application/json`（挡跨站的 `<form>` 提交与 `text/plain` 简单请求）。
//! - 不开 CORS：浏览器不会放行跨域读取。
//!
//! 这**不是鉴权**，只是防浏览器的跨站攻击；本机其它进程要调接口得先登录拿到会话（`auth.rs`）。

use crate::error::ApiError;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Guard {
    /// 允许的 `Host` 头取值（小写，带端口）
    hosts: Arc<Vec<String>>,
}

impl Guard {
    /// `ports`：允许的端口（后端自己的端口 + Vite 开发 / 预览端口）；`extra_hosts`：额外的完整 Host（如反向代理用）
    pub fn new(ports: &[u16], extra_hosts: &[String]) -> Self {
        let mut hosts = Vec::new();
        for name in ["127.0.0.1", "localhost", "[::1]"] {
            for p in ports {
                hosts.push(format!("{name}:{p}"));
            }
        }
        hosts.extend(extra_hosts.iter().map(|h| h.to_lowercase()));
        Self { hosts: Arc::new(hosts) }
    }

    fn host_ok(&self, host: &str) -> bool {
        let h = host.to_lowercase();
        self.hosts.iter().any(|a| *a == h)
    }

    fn origin_ok(&self, origin: &str) -> bool {
        let o = origin.to_lowercase();
        match o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")) {
            Some(host) => self.host_ok(host),
            None => false,
        }
    }
}

pub async fn guard(State(g): State<Guard>, req: Request, next: Next) -> Result<Response, ApiError> {
    let h = req.headers();
    let forbid = |code: &'static str, msg: &str| Err(ApiError::new(StatusCode::FORBIDDEN, code, msg.to_string()));

    match h.get(header::HOST).and_then(|v| v.to_str().ok()) {
        Some(host) if g.host_ok(host) => {}
        _ => return forbid("bad_host", "Host 不在允许列表内"),
    }
    if let Some(origin) = h.get(header::ORIGIN) {
        match origin.to_str() {
            Ok(o) if g.origin_ok(o) => {}
            _ => return forbid("bad_origin", "Origin 不在允许列表内"),
        }
    }
    if h.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("cross-site") {
        return forbid("cross_site", "不接受跨站请求");
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
        if !ct.starts_with("application/json") {
            return Err(ApiError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_content_type", "请求必须是 application/json"));
        }
    }
    Ok(next.run(req).await)
}

/// 经反向代理访问时，TCP 对端永远是代理自己（127.0.0.1）：按它限速等于所有人共用一个桶，按它记审计等于什么都没记。
/// 代理会把真实客户端地址放在 `X-Forwarded-For` 里；这里把它换进 `ConnectInfo`，处理函数照常用 `ConnectInfo` 取地址即可。
///
/// 只在对端是回环地址时才信这个头，并且只取**最右边**那一项（紧挨着我们的那一跳代理写的；更左边的是客户端自己能编的）。
/// 后端只监听回环地址，所以能直连并伪造这个头的只有本机进程——它们本来就在信任边界之内；伪造得到的也只是
/// 一个不同的限速桶和审计里的一个假地址，拿不到任何权限。
pub async fn client_addr(mut req: Request, next: Next) -> Response {
    if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>().cloned() {
        if let Some(ip) = forwarded_client(peer.ip(), req.headers()) {
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip, 0)));
        }
    }
    next.run(req).await
}

fn forwarded_client(peer: IpAddr, h: &HeaderMap) -> Option<IpAddr> {
    if !peer.is_loopback() {
        return None;
    }
    let last = h.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).map(str::trim).rfind(|s| !s.is_empty())?;
    // 有的代理写 `地址:端口` 或 `[v6]:端口`
    last.parse::<IpAddr>().ok().or_else(|| last.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

/// 监听地址必须是回环地址：没有 HTTPS 的服务不能暴露到网络上。
pub fn require_loopback(addr: &std::net::SocketAddr) -> anyhow::Result<()> {
    if !addr.ip().is_loopback() {
        anyhow::bail!("监听地址 {addr} 不是回环地址。服务本身没有 HTTPS，登录口令和会话 cookie 会在网络上明文传输，只允许监听 127.0.0.1 / ::1");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn xff(values: &[&'static str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("x-forwarded-for", HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn the_forwarded_address_is_only_trusted_from_a_loopback_peer_and_only_its_rightmost_entry() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert_eq!(forwarded_client(lo, &xff(&["203.0.113.5"])), ip("203.0.113.5"));
        // 客户端自己塞的在左边，代理追加的在右边：只认最右边的
        assert_eq!(forwarded_client(lo, &xff(&["1.2.3.4, 203.0.113.5"])), ip("203.0.113.5"));
        assert_eq!(forwarded_client(lo, &xff(&["1.2.3.4", "9.9.9.9 , 203.0.113.6 "])), ip("203.0.113.6"));
        // IPv6、带端口的写法
        assert_eq!(forwarded_client("::1".parse().unwrap(), &xff(&["2001:db8::1"])), ip("2001:db8::1"));
        assert_eq!(forwarded_client(lo, &xff(&["203.0.113.5:4711"])), ip("203.0.113.5"));
        assert_eq!(forwarded_client(lo, &xff(&["[2001:db8::2]:443"])), ip("2001:db8::2"));
        // 没有这个头 / 写的不是地址：保持对端地址
        assert_eq!(forwarded_client(lo, &HeaderMap::new()), None);
        assert_eq!(forwarded_client(lo, &xff(&["unknown"])), None);
        assert_eq!(forwarded_client(lo, &xff(&["203.0.113.5, evil"])), None, "最右边不是地址就不猜左边的");
        // 对端不是回环（理论上不会发生：只监听回环）：这个头谁都能写，一律不信
        assert_eq!(forwarded_client("10.0.0.8".parse().unwrap(), &xff(&["203.0.113.5"])), None);
    }
}
