//! 登录与会话。
//!
//! - 用户和口令哈希在库里（`users` 表，argon2id）；会话只在进程内存里，重启后要重新登录。
//! - 登录成功发一个随机的 256 位会话令牌，放在 `HttpOnly` + `SameSite=Strict` 的 cookie 里（JS 读不到，跨站请求带不上）。
//! - 会话空闲 12 小时或存在满 7 天就失效；同时最多 32 个会话，满了踢掉最久没用的。
//! - 登录尝试按**来源地址**限速（和保险库解锁各算各的）：同一个来源 1 分钟内最多试 5 次，别人试错不占你的名额；
//!   口令校验（argon2，一次 64 MiB）全进程同时最多跑 2 个（见 `crate::kdf`）；用户不存在时也做一次同样代价的校验，响应时间不泄露用户名。
//! - 除了 `health` / `auth/*` 之外的 `/api/*` 全部要登录（见 `lib.rs` 里 `route_layer` 的分组：新加的接口默认就在需要登录的那一组）。

use crate::error::{ApiError, ApiJson, ApiResult};
use crate::handlers::{audit, db, now, Remote};
use crate::{kdf, kdf_attempt, ApiState};
use axum::extract::{ConnectInfo, Extension, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use moi_accounts::secret::{hash_secret, verify_secret};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// 内置管理员的**默认口令的 argon2id 哈希**（源码里没有明文）。库里还没有任何用户时，启动会用它建出 `admin`。
/// 已经建出来之后改过口令的，不会被它覆盖回去。界面在检测到用户仍在用默认口令时会提醒修改。
pub const DEFAULT_ADMIN_HASH: &str = "argon2id$m=65536,t=3,p=1$0fbbac5247226d249312f5529822702b$4b2d4758f7829a5c01f962f334bf22dd6c91b795090db54155f8f4396c99339a";

pub(crate) const COOKIE: &str = "moi_session";
const IDLE: Duration = Duration::from_secs(12 * 3600);
const ABSOLUTE: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_SESSIONS: usize = 32;
const MIN_NEW_PASSWORD: usize = 10;
/// 口令长度上限：再长的没有意义，只会白白占 argon2 的算力
const MAX_PASSWORD: usize = 256;

struct Session {
    user_id: i64,
    username: String,
    created: Instant,
    last_seen: Instant,
}

impl Session {
    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.created) > ABSOLUTE || now.duration_since(self.last_seen) > IDLE
    }
}

/// 进程内的会话表。所有时间都由调用方传进来，方便测试
#[derive(Default)]
pub(crate) struct Sessions {
    map: HashMap<String, Session>,
}

impl Sessions {
    pub(crate) fn create(&mut self, user_id: i64, username: &str, now: Instant) -> String {
        self.map.retain(|_, s| !s.expired(now));
        while self.map.len() >= MAX_SESSIONS {
            let Some(oldest) = self.map.iter().min_by_key(|(_, s)| s.last_seen).map(|(k, _)| k.clone()) else { break };
            self.map.remove(&oldest);
        }
        let mut raw = [0u8; 32];
        getrandom::getrandom(&mut raw).expect("系统随机数不可用");
        let token = hex::encode(raw);
        self.map.insert(token.clone(), Session { user_id, username: username.to_string(), created: now, last_seen: now });
        token
    }

    /// 令牌有效就顺延空闲计时并返回 `(用户 id, 用户名)`；过期的当场删掉
    pub(crate) fn touch(&mut self, token: &str, now: Instant) -> Option<(i64, String)> {
        let s = self.map.get_mut(token)?;
        if s.expired(now) {
            self.map.remove(token);
            return None;
        }
        s.last_seen = now;
        Some((s.user_id, s.username.clone()))
    }

    /// 删掉一个会话，返回它的用户名
    pub(crate) fn remove(&mut self, token: &str) -> Option<String> {
        self.map.remove(token).map(|s| s.username)
    }

    /// 改口令后：这个用户除了 `keep` 之外的会话全部作废
    pub(crate) fn remove_user_except(&mut self, user_id: i64, keep: &str) {
        self.map.retain(|t, s| s.user_id != user_id || t == keep);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

/// 中间件放进请求扩展里的当前登录用户
#[derive(Clone)]
pub(crate) struct AuthUser {
    pub user_id: i64,
    pub username: String,
    pub token: String,
}

fn token_from(h: &HeaderMap) -> Option<String> {
    h.get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
        .filter(|v| !v.is_empty())
}

/// 请求是不是经 HTTPS 反向代理过来的（反代会带 `X-Forwarded-Proto: https`）。
/// 后端只监听回环地址，能设这个头的只有本机进程；它只决定 cookie 要不要带 `Secure`，伪造它得不到任何额外权限。
fn via_https(h: &HeaderMap) -> bool {
    h.get("x-forwarded-proto").and_then(|v| v.to_str().ok()).and_then(|v| v.split(',').next()).is_some_and(|v| v.trim().eq_ignore_ascii_case("https"))
}

/// `secure`：经 HTTPS 反代访问时加 `Secure`，浏览器就不会在明文 http 上带这个 cookie。
/// 直连本机（http://127.0.0.1）时不加：Secure cookie 在明文 http 上不一定被浏览器保存（localhost 是否例外因浏览器而异），会让本机登录失效。
fn cookie(token: &str, max_age_secs: u64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    // token 是 hex，不会有需要转义的字符
    HeaderValue::from_str(&format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_secs}{secure}")).expect("cookie 头合法")
}

fn unauthenticated() -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "unauthenticated", "请先登录")
}

tokio::task_local! {
    /// 正在处理的请求属于哪个登录用户。`require_auth` 设置；审计（`handlers::audit`）和参数历史的操作人从这里取，
    /// 所以几十个处理函数不用各自把用户名一路传下去。只在 `require_auth` 保护的请求里有值。
    static CURRENT_USER: String;
}

/// 当前请求的登录用户名；不在受保护的请求里（登录、退出、后台任务）就是 `None`
pub(crate) fn current_user() -> Option<String> {
    CURRENT_USER.try_with(|u| u.clone()).ok()
}

/// 需要登录的接口的统一入口
pub(crate) async fn require_auth(State(st): State<ApiState>, mut req: Request, next: Next) -> Result<Response, ApiError> {
    let token = token_from(req.headers()).ok_or_else(unauthenticated)?;
    let (user_id, username) = st.sessions.lock().touch(&token, Instant::now()).ok_or_else(unauthenticated)?;
    req.extensions_mut().insert(AuthUser { user_id, username: username.clone(), token });
    Ok(CURRENT_USER.scope(username, next.run(req)).await)
}

/// 审计里的用户名：来自请求，截短并去掉控制字符
fn audit_name(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(64).collect()
}

#[derive(Deserialize)]
pub struct LoginReq {
    username: String,
    password: String,
}

pub async fn login(State(st): State<ApiState>, ConnectInfo(remote): Remote, headers: HeaderMap, ApiJson(req): ApiJson<LoginReq>) -> ApiResult<Response> {
    let username = req.username.trim().to_string();
    if username.is_empty() || req.password.is_empty() {
        return Err(ApiError::bad_request("missing_credentials", "请输入用户名和口令"));
    }
    if username.chars().count() > 64 || req.password.chars().count() > MAX_PASSWORD {
        return Err(ApiError::bad_request("bad_credentials_format", "用户名或口令太长"));
    }
    // 先给这个来源占一个尝试名额，再做任何别的事：并发的请求也一个一个占，超了的直接 429
    let who = remote.ip();
    st.login_limiter.lock().begin(who, Instant::now()).map_err(ApiError::too_many_attempts)?;
    let name = username.clone();
    let user = db(&st, move |s| s.get_user_by_name(&name)).await?;
    // 用户不存在也做一次同样代价的校验：响应时间不泄露哪些用户名存在
    let hash = user.as_ref().map_or_else(|| DEFAULT_ADMIN_HASH.to_string(), |u| u.password_hash.clone());
    let pw = Zeroizing::new(req.password);
    let ok = kdf_attempt(&st, &st.login_limiter, who, move || verify_secret(&hash, &pw)).await?;
    let Some(user) = user.filter(|_| ok) else {
        audit(&st, remote, "auth.login_failed", &audit_name(&username), "").await;
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "invalid_credentials", "用户名或口令不对"));
    };
    st.login_limiter.lock().succeeded(who);
    let token = st.sessions.lock().create(user.id, &user.username, Instant::now());
    audit(&st, remote, "auth.login", &user.username, "").await;
    let body = Json(json!({ "authenticated": true, "username": user.username, "default_password": user.password_hash == DEFAULT_ADMIN_HASH }));
    Ok((StatusCode::OK, [(header::SET_COOKIE, cookie(&token, ABSOLUTE.as_secs(), via_https(&headers)))], body).into_response())
}

/// 当前有没有登录。没登录也返回 200（`authenticated: false`），前端据此决定显示登录页，不会在控制台里刷 401
pub async fn me(State(st): State<ApiState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let Some(token) = token_from(&headers) else { return Ok(Json(json!({ "authenticated": false }))) };
    let Some((user_id, username)) = st.sessions.lock().touch(&token, Instant::now()) else { return Ok(Json(json!({ "authenticated": false }))) };
    let user = db(&st, move |s| s.get_user(user_id)).await?;
    Ok(Json(json!({ "authenticated": true, "username": username, "default_password": user.is_some_and(|u| u.password_hash == DEFAULT_ADMIN_HASH) })))
}

/// 退出：幂等，没登录也返回成功并清掉 cookie
pub async fn logout(State(st): State<ApiState>, ConnectInfo(remote): Remote, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(name) = token_from(&headers).and_then(|t| st.sessions.lock().remove(&t)) {
        audit(&st, remote, "auth.logout", &name, "").await;
    }
    Ok((StatusCode::OK, [(header::SET_COOKIE, cookie("", 0, via_https(&headers)))], Json(json!({ "authenticated": false }))).into_response())
}

#[derive(Deserialize)]
pub struct PasswordReq {
    current_password: String,
    new_password: String,
}

pub async fn change_password(State(st): State<ApiState>, ConnectInfo(remote): Remote, Extension(me): Extension<AuthUser>, ApiJson(req): ApiJson<PasswordReq>) -> ApiResult<Json<Value>> {
    let new_len = req.new_password.chars().count();
    if new_len < MIN_NEW_PASSWORD {
        return Err(ApiError::unprocessable("weak_password", format!("新口令至少 {MIN_NEW_PASSWORD} 个字符")));
    }
    if new_len > MAX_PASSWORD || req.current_password.chars().count() > MAX_PASSWORD {
        return Err(ApiError::unprocessable("weak_password", "口令太长"));
    }
    if req.new_password == req.current_password {
        return Err(ApiError::unprocessable("same_password", "新口令不能和当前口令一样"));
    }
    // 登录会话被偷了也不能无限次试当前口令：和登录共用同一个尝试计数
    let who = remote.ip();
    st.login_limiter.lock().begin(who, Instant::now()).map_err(ApiError::too_many_attempts)?;
    let uid = me.user_id;
    let user = db(&st, move |s| s.get_user(uid)).await?.ok_or_else(unauthenticated)?;
    let (hash, cur) = (user.password_hash.clone(), Zeroizing::new(req.current_password));
    let ok = kdf_attempt(&st, &st.login_limiter, who, move || verify_secret(&hash, &cur)).await?;
    if !ok {
        audit(&st, remote, "auth.password_change_failed", &me.username, "").await;
        return Err(ApiError::unprocessable("wrong_password", "当前口令不对"));
    }
    let new = Zeroizing::new(req.new_password);
    let new_hash = kdf(&st, move || hash_secret(&new)).await?.map_err(|e| ApiError::unprocessable("weak_password", e.to_string()))?;
    db(&st, move |s| s.set_user_password_hash(uid, &new_hash, now())).await?;
    st.login_limiter.lock().succeeded(who);
    st.sessions.lock().remove_user_except(me.user_id, &me.token);
    audit(&st, remote, "auth.password_changed", &me.username, "其它会话已全部退出").await;
    Ok(Json(json!({ "ok": true, "default_password": false })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_hash_is_well_formed_and_never_contains_a_plaintext() {
        let parts: Vec<&str> = DEFAULT_ADMIN_HASH.split('$').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!((parts[0], parts[1]), ("argon2id", "m=65536,t=3,p=1"));
        assert!(parts[2].len() == 32 && parts[3].len() == 64 && parts[2..].iter().all(|p| p.bytes().all(|b| b.is_ascii_hexdigit())));
    }

    #[test]
    fn sessions_expire_slide_and_are_capped() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        let a = s.create(1, "admin", t0);
        assert_eq!(a.len(), 64);
        assert_eq!(s.touch(&a, t0 + Duration::from_secs(3600)), Some((1, "admin".into())));
        // 空闲计时被顺延：距离上次使用 11 小时仍然有效，累计已超过 12 小时
        assert!(s.touch(&a, t0 + Duration::from_secs(3600 + 11 * 3600)).is_some());
        // 空闲超过 12 小时就失效，并且被删掉
        assert!(s.touch(&a, t0 + Duration::from_secs(3600 + 11 * 3600 + 12 * 3600 + 1)).is_none());
        assert_eq!(s.len(), 0);
        // 一直在用也撑不过 7 天
        let b = s.create(1, "admin", t0);
        let mut t = t0;
        while t < t0 + ABSOLUTE {
            t += Duration::from_secs(3600);
            assert!(s.touch(&b, t).is_some());
        }
        assert!(s.touch(&b, t0 + ABSOLUTE + Duration::from_secs(1)).is_none());
        // 未知 / 空令牌
        assert!(s.touch("", t0).is_none() && s.touch("nope", t0).is_none());
        // 上限：满了踢掉最久没用的
        let mut s = Sessions::default();
        let tokens: Vec<String> = (0..MAX_SESSIONS as u64).map(|i| s.create(1, "admin", t0 + Duration::from_secs(i))).collect();
        let extra = s.create(1, "admin", t0 + Duration::from_secs(100));
        assert_eq!(s.len(), MAX_SESSIONS);
        assert!(s.touch(&tokens[0], t0 + Duration::from_secs(101)).is_none(), "最老的被踢");
        assert!(s.touch(&extra, t0 + Duration::from_secs(101)).is_some() && s.touch(&tokens[1], t0 + Duration::from_secs(101)).is_some());
    }

    #[test]
    fn password_change_keeps_only_the_current_session_of_that_user() {
        let t0 = Instant::now();
        let mut s = Sessions::default();
        let (a, b, other) = (s.create(1, "admin", t0), s.create(1, "admin", t0), s.create(2, "ops", t0));
        s.remove_user_except(1, &a);
        assert!(s.touch(&a, t0).is_some() && s.touch(&b, t0).is_none() && s.touch(&other, t0).is_some());
        assert_eq!(s.remove(&a).as_deref(), Some("admin"));
        assert!(s.remove(&a).is_none());
    }

    #[test]
    fn the_session_cookie_is_found_among_other_cookies_and_ignored_when_empty() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("a=1; moi_session=abc123; b=2"));
        assert_eq!(token_from(&h).as_deref(), Some("abc123"));
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("xmoi_session=nope"));
        h.append(header::COOKIE, HeaderValue::from_static("moi_session="));
        assert_eq!(token_from(&h), None);
        assert!(cookie("t", 5, false).to_str().unwrap().contains("HttpOnly; SameSite=Strict"));
    }

    #[test]
    fn secure_is_added_only_when_the_proxy_says_the_request_was_https() {
        let with = |v: &'static str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-proto", HeaderValue::from_static(v));
            h
        };
        assert!(via_https(&with("https")) && via_https(&with("HTTPS")) && via_https(&with("https, http")));
        assert!(!via_https(&with("http")) && !via_https(&with("")) && !via_https(&HeaderMap::new()));
        assert!(cookie("t", 5, true).to_str().unwrap().ends_with("; Secure"));
        assert!(!cookie("t", 5, false).to_str().unwrap().contains("Secure"));
    }
}
