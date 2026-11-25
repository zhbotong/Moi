//! WebSocket 建连：和 REST（reqwest）一样遵守系统的 HTTP 代理环境变量。
//!
//! 在公司网络 / 本机代理（Clash 之类）后面，REST 能通是因为 reqwest 会读 `HTTPS_PROXY`；
//! 但 `tokio-tungstenite::connect_async` 是直连，行情 WebSocket 就会一直握手失败。这里补上 HTTP `CONNECT` 隧道：
//! - `wss://` 读 `HTTPS_PROXY` / `https_proxy`，`ws://` 读 `HTTP_PROXY` / `http_proxy`；只支持 `http://` 代理（SOCKS 不支持，退回直连）；
//! - `NO_PROXY` / `no_proxy`：逗号分隔的主机名或后缀（`.example.com`），`*` 表示全部直连；本机地址永远直连；
//! - 没有设置代理环境变量时和以前完全一样（直连）。

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use std::time::Duration;
use tokio::time::{timeout_at, Instant};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// 连接 WebSocket。TLS 握手、升级请求都和 `connect_async` 一样，只是底层 TCP 可能先经过代理隧道。
pub async fn ws_connect(url: &str) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    ws_connect_before(url, Instant::now() + Duration::from_secs(10)).await
}

async fn ws_connect_before(url: &str, deadline: Instant) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    let (tls, host, port) = split_url(url)?;
    let proxy = proxy_for(tls, &host, &|k| std::env::var(k).ok());
    let tcp = match proxy {
        Some(p) => timeout_at(deadline, tunnel(&p, &host, port)).await.context("代理隧道建连超时")?
            .with_context(|| format!("经代理 {p} 连接 {host}:{port} 失败"))?,
        None => {
            let addresses = timeout_at(deadline, tokio::net::lookup_host((host.as_str(), port))).await
                .context("WebSocket DNS 查询超时")?.context("WebSocket DNS 查询失败")?.collect::<Vec<_>>();
            timeout_at(deadline, TcpStream::connect(addresses.as_slice())).await
                .context("WebSocket TCP 建连超时")?.with_context(|| format!("WebSocket TCP 连接 {host}:{port} 失败"))?
        },
    };
    let _ = tcp.set_nodelay(true);
    let (ws, _) = timeout_at(deadline, tokio_tungstenite::client_async_tls_with_config(url, tcp, None, None)).await
        .context("WebSocket TLS/升级握手超时")?.context("WebSocket TLS/升级握手失败")?;
    Ok(ws)
}

/// `(是否 TLS, 主机, 端口)`
fn split_url(url: &str) -> Result<(bool, String, u16)> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        bail!("不是 ws:// 或 wss:// 地址：{url}");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h.trim_matches(['[', ']']).to_string(), p.parse::<u16>().with_context(|| format!("端口不合法：{p}"))?),
        _ => (authority.trim_matches(['[', ']']).to_string(), if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        bail!("地址里没有主机名：{url}");
    }
    Ok((tls, host, port))
}

/// 这个主机该走哪个代理（`host:port`）。`env` 注入环境变量读取，方便测试。
fn proxy_for(tls: bool, host: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let get = |names: &[&str]| names.iter().find_map(|n| env(n)).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    if is_local(host) || bypassed(host, &get(&["NO_PROXY", "no_proxy"]).unwrap_or_default()) {
        return None;
    }
    let raw = if tls { get(&["HTTPS_PROXY", "https_proxy"]) } else { get(&["HTTP_PROXY", "http_proxy"]) }?;
    // 只认 http:// 代理（或没写协议的 host:port）；socks:// 之类不支持，直连
    let rest = match raw.split_once("://") {
        Some(("http", r)) => r,
        Some(_) => return None,
        None => raw.as_str(),
    };
    let hostport = rest.trim_end_matches('/').rsplit('@').next().unwrap_or(rest);
    (!hostport.is_empty()).then(|| hostport.to_string())
}

fn is_local(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost") || host == "::1" || host.starts_with("127.")
}

fn bypassed(host: &str, no_proxy: &str) -> bool {
    no_proxy.split(',').map(str::trim).filter(|e| !e.is_empty()).any(|e| {
        if e == "*" {
            return true;
        }
        let e = e.trim_start_matches("*.");
        let e = e.trim_start_matches('.');
        host == e || host.ends_with(&format!(".{e}"))
    })
}

/// 向代理发 `CONNECT`，成功后返回已经打通的 TCP 流
async fn tunnel(proxy: &str, host: &str, port: u16) -> Result<TcpStream> {
    let mut s = TcpStream::connect(proxy).await.with_context(|| format!("连接代理 {proxy} 失败"))?;
    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n").as_bytes()).await?;
    // 只读到响应头结束；之后的字节属于隧道（TLS 握手），一个都不能多读
    let mut head = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).await? == 0 {
            bail!("代理在回应前就关闭了连接");
        }
        head.push(b[0]);
        if head.len() > 8192 {
            bail!("代理的响应头过长");
        }
    }
    let line = String::from_utf8_lossy(&head);
    let status = line.lines().next().unwrap_or("");
    if !status.split_whitespace().nth(1).is_some_and(|c| c.starts_with('2')) {
        bail!("代理拒绝了 CONNECT：{status}");
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env<'a>(m: &'a HashMap<&'static str, &'static str>) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| m.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn urls_split_into_tls_host_port() {
        assert_eq!(split_url("wss://api.hyperliquid.xyz/ws").unwrap(), (true, "api.hyperliquid.xyz".into(), 443));
        assert_eq!(split_url("ws://127.0.0.1:9000/stream").unwrap(), (false, "127.0.0.1".into(), 9000));
        assert_eq!(split_url("wss://u:p@host.example:8443/x?y=1").unwrap(), (true, "host.example".into(), 8443));
        assert_eq!(split_url("wss://[::1]:9/ws").unwrap(), (true, "::1".into(), 9));
        assert!(split_url("https://x/ws").is_err());
        assert!(split_url("wss:///ws").is_err());
    }

    #[tokio::test]
    async fn stalled_upgrade_reports_the_stage_within_the_shared_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let err = ws_connect_before(&url, Instant::now() + Duration::from_millis(100)).await.unwrap_err();
        peer.abort();
        assert!(err.to_string().contains("TLS/升级握手超时"), "{err:#}");
    }

    #[test]
    fn proxy_selection_follows_the_usual_environment_conventions() {
        let m = HashMap::from([("HTTPS_PROXY", "http://127.0.0.1:7897/"), ("HTTP_PROXY", "http://10.0.0.1:3128"), ("NO_PROXY", "localhost,.internal.corp,exact.example")]);
        let e = env(&m);
        assert_eq!(proxy_for(true, "api.hyperliquid.xyz", &e).as_deref(), Some("127.0.0.1:7897"));
        assert_eq!(proxy_for(false, "api.hyperliquid.xyz", &e).as_deref(), Some("10.0.0.1:3128"), "ws:// 读 HTTP_PROXY");
        // NO_PROXY：后缀、精确匹配；本机地址永远直连
        assert_eq!(proxy_for(true, "x.internal.corp", &e), None);
        assert_eq!(proxy_for(true, "internal.corp", &e), None);
        assert_eq!(proxy_for(true, "exact.example", &e), None);
        assert_eq!(proxy_for(true, "notexact.example", &e).as_deref(), Some("127.0.0.1:7897"), "后缀必须在点边界上匹配");
        assert_eq!(proxy_for(true, "127.0.0.1", &e), None);
        assert_eq!(proxy_for(true, "localhost", &e), None);
        // 没有代理变量 = 直连；SOCKS 代理不支持 = 直连；小写变量也认；NO_PROXY=* 全部直连
        assert_eq!(proxy_for(true, "a.b", &env(&HashMap::new())), None);
        assert_eq!(proxy_for(true, "a.b", &env(&HashMap::from([("HTTPS_PROXY", "socks5://127.0.0.1:1080")]))), None);
        assert_eq!(proxy_for(true, "a.b", &env(&HashMap::from([("https_proxy", "127.0.0.1:8080")]))).as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(proxy_for(true, "a.b", &env(&HashMap::from([("HTTPS_PROXY", "http://p:1"), ("no_proxy", "*")]))), None);
        // 带账号的代理地址：只取 host:port（暂不发代理认证）
        assert_eq!(proxy_for(true, "a.b", &env(&HashMap::from([("HTTPS_PROXY", "http://user:pw@proxy.corp:3128")]))).as_deref(), Some("proxy.corp:3128"));
    }

    async fn fake_proxy(reply: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let h = tokio::spawn(async move {
            let (mut c, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let mut got = Vec::new();
            while !got.ends_with(b"\r\n\r\n") {
                let n = c.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            c.write_all(reply.as_bytes()).await.unwrap();
            c.write_all(b"TUNNEL-BYTES").await.unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        (addr, h)
    }

    #[tokio::test]
    async fn connect_tunnel_succeeds_without_swallowing_tunnel_bytes_and_reports_refusals() {
        let (addr, h) = fake_proxy("HTTP/1.1 200 Connection established\r\nVia: fake\r\n\r\n").await;
        let mut s = tunnel(&addr, "api.hyperliquid.xyz", 443).await.unwrap();
        let mut buf = [0u8; 12];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"TUNNEL-BYTES", "响应头之后的字节属于隧道，不能被代理握手多读");
        let req = h.await.unwrap();
        assert!(req.starts_with("CONNECT api.hyperliquid.xyz:443 HTTP/1.1\r\n"), "{req}");

        let (addr, _h) = fake_proxy("HTTP/1.1 403 Forbidden\r\n\r\n").await;
        let e = tunnel(&addr, "x.example", 443).await.unwrap_err().to_string();
        assert!(e.contains("403"), "{e}");
    }
}
