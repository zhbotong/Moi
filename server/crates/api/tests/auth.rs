//! 登录与会话的集成测试：没登录挡得住、登录 / 退出 / 改口令的完整流程、限速、cookie 属性、审计里没有口令。

mod common;

use moi_accounts::secret::hash_secret_with;
use moi_api::{serve_on, ApiState, MockSignerFactory};
use moi_store::Store;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

const PW: &str = "test-password-123";

struct Env {
    base: String,
    /// 没带任何 cookie 的客户端
    http: reqwest::Client,
    /// 一开始就带着管理员会话的客户端
    authed: reqwest::Client,
}

/// `fast_hash`：把管理员口令换成小参数的哈希（省掉 64 MiB 的 argon2）；false = 保持内置的默认口令
async fn env(fast_hash: bool) -> Env {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap();
    if fast_hash {
        state.shared_store().lock().upsert_admin_password(&hash_secret_with(PW, 64, 1, 1).unwrap(), 1).unwrap();
    }
    let authed = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), http: reqwest::Client::new(), authed }
}

struct Resp {
    status: StatusCode,
    body: Value,
    text: String,
    set_cookie: Option<String>,
}

impl Resp {
    /// `Set-Cookie` 里的 `moi_session=<令牌>`
    fn session(&self) -> String {
        self.set_cookie.as_deref().unwrap().split(';').next().unwrap().to_string()
    }
}

impl Env {
    async fn send(&self, client: &reqwest::Client, m: Method, path: &str, cookie: Option<&str>, body: Option<Value>) -> Resp {
        let mut r = client.request(m.clone(), format!("{}{path}", self.base));
        if m != Method::GET {
            r = r.header("content-type", "application/json");
        }
        if let Some(c) = cookie {
            r = r.header("cookie", c);
        }
        if let Some(b) = body {
            r = r.body(b.to_string());
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let set_cookie = resp.headers().get("set-cookie").map(|v| v.to_str().unwrap().to_string());
        let text = resp.text().await.unwrap();
        Resp { status, body: serde_json::from_str(&text).unwrap_or(Value::Null), text, set_cookie }
    }
    async fn anon(&self, m: Method, path: &str, body: Option<Value>) -> Resp {
        self.send(&self.http, m, path, None, body).await
    }
    async fn with(&self, cookie: &str, m: Method, path: &str, body: Option<Value>) -> Resp {
        self.send(&self.http, m, path, Some(cookie), body).await
    }
    async fn login(&self, user: &str, pw: &str) -> Resp {
        self.anon(Method::POST, "/api/auth/login", Some(json!({"username": user, "password": pw}))).await
    }
}

fn code(r: &Resp) -> &str {
    r.body["error"]["code"].as_str().unwrap_or("")
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_session_everything_but_health_login_and_the_frontend_is_refused() {
    let e = env(true).await;
    // 公开的
    assert_eq!(e.anon(Method::GET, "/api/health", None).await.status, StatusCode::OK);
    assert_eq!(e.anon(Method::GET, "/", None).await.status, StatusCode::OK, "登录页本身要能加载");
    let me = e.anon(Method::GET, "/api/auth/me", None).await;
    assert_eq!((me.status, me.body["authenticated"].clone()), (StatusCode::OK, json!(false)));
    assert_eq!(e.anon(Method::GET, "/api/nope", None).await.status, StatusCode::NOT_FOUND);
    // 受保护的：读、写、保险库、实盘、风控、审计……一个都不放
    for (m, p) in [
        (Method::GET, "/api/accounts"),
        (Method::GET, "/api/vault"),
        (Method::POST, "/api/vault/unlock"),
        (Method::POST, "/api/vault/init"),
        (Method::GET, "/api/audit"),
        (Method::GET, "/api/bots"),
        (Method::GET, "/api/alerts"),
        (Method::POST, "/api/bots/1/live/arm"),
        (Method::POST, "/api/risk/kill"),
        (Method::POST, "/api/risk/clear-kill"),
        (Method::GET, "/api/strategies"),
        (Method::GET, "/api/markets"),
        (Method::POST, "/api/backtests"),
        (Method::PUT, "/api/recorder"),
        (Method::GET, "/api/runtime"),
        (Method::GET, "/api/exchanges"),
        (Method::POST, "/api/auth/password"),
    ] {
        let r = e.anon(m.clone(), p, Some(json!({}))).await;
        assert_eq!((r.status, code(&r)), (StatusCode::UNAUTHORIZED, "unauthenticated"), "{m} {p} 必须要登录：{}", r.text);
    }
    // 伪造 / 空 / 过期格式的令牌一样被拒
    for c in ["moi_session=", "moi_session=deadbeef", "moi_session=../../etc", "other=1"] {
        assert_eq!(e.with(c, Method::GET, "/api/accounts", None).await.status, StatusCode::UNAUTHORIZED, "{c}");
    }
    // 测试用的会话是有效的
    assert_eq!(e.send(&e.authed, Method::GET, "/api/accounts", None, None).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn login_logout_and_the_cookie_attributes() {
    let e = env(true).await;
    // 错口令 / 没有的用户：同一个错误，不发 cookie，也不说是哪个错了
    let bad = e.login("admin", "wrong-password-1").await;
    let nobody = e.login("nobody", PW).await;
    for r in [&bad, &nobody] {
        assert_eq!((r.status, code(r)), (StatusCode::UNAUTHORIZED, "invalid_credentials"), "{}", r.text);
        assert!(r.set_cookie.is_none());
    }
    assert_eq!(bad.body, nobody.body);
    // 缺字段 / 过长
    assert_eq!(code(&e.login("", PW).await), "missing_credentials");
    assert_eq!(code(&e.login("admin", "").await), "missing_credentials");
    assert_eq!(code(&e.login("admin", &"x".repeat(300)).await), "bad_credentials_format");

    // 登录成功（用户名不区分大小写，前后空格忽略）
    let ok = e.login("  ADMIN ", PW).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text);
    assert_eq!((ok.body["authenticated"].clone(), ok.body["username"].clone(), ok.body["default_password"].clone()), (json!(true), json!("admin"), json!(false)));
    let sc = ok.set_cookie.clone().unwrap();
    for part in ["moi_session=", "HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=604800"] {
        assert!(sc.contains(part), "Set-Cookie 缺 {part}：{sc}");
    }
    assert!(!sc.contains("Secure"), "回环 http 上带 Secure 浏览器不会存");
    let session = ok.session();
    assert_eq!(session.len(), "moi_session=".len() + 64);
    assert!(!ok.text.contains(PW));

    // 有会话就能用，me 也认
    assert_eq!(e.with(&session, Method::GET, "/api/accounts", None).await.status, StatusCode::OK);
    let me = e.with(&session, Method::GET, "/api/auth/me", None).await;
    assert_eq!((me.body["authenticated"].clone(), me.body["username"].clone()), (json!(true), json!("admin")));

    // 两次登录是两个独立会话
    let second = e.login("admin", PW).await.session();
    assert_ne!(second, session);

    // 退出：cookie 被清掉，令牌立刻作废；另一个会话不受影响
    let out = e.with(&session, Method::POST, "/api/auth/logout", Some(json!({}))).await;
    assert_eq!(out.status, StatusCode::OK);
    assert!(out.set_cookie.as_deref().unwrap().contains("Max-Age=0"));
    assert_eq!(e.with(&session, Method::GET, "/api/accounts", None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(e.with(&second, Method::GET, "/api/accounts", None).await.status, StatusCode::OK);
    // 没登录也能退出（幂等）
    assert_eq!(e.anon(Method::POST, "/api/auth/logout", Some(json!({}))).await.status, StatusCode::OK);

    // 登录接口也在请求防护之内：跨站 Origin、非 JSON 都被挡
    let r = e.http.post(format!("{}/api/auth/login", e.base)).header("content-type", "application/json").header("origin", "http://evil.example").body(json!({"username":"admin","password":PW}).to_string()).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = e.http.post(format!("{}/api/auth/login", e.base)).header("content-type", "text/plain").body("x").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 审计：登录 / 失败 / 退出都有，且任何地方都没有口令
    let audit = e.send(&e.authed, Method::GET, "/api/audit?limit=100", None, None).await;
    for a in ["auth.login", "auth.login_failed", "auth.logout"] {
        assert!(audit.text.contains(a), "审计里缺 {a}");
    }
    for secret in [PW, "wrong-password-1"] {
        assert!(!audit.text.contains(secret), "审计里不能有口令");
    }
}

/// 带不带 `X-Forwarded-Proto` 地 POST，返回 `Set-Cookie`
async fn set_cookie_for(e: &Env, path: &str, body: Value, proto: Option<&str>) -> String {
    let mut r = e.http.post(format!("{}{path}", e.base)).header("content-type", "application/json").body(body.to_string());
    if let Some(p) = proto {
        r = r.header("x-forwarded-proto", p);
    }
    let resp = r.send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    resp.headers().get("set-cookie").expect("有 Set-Cookie").to_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn behind_an_https_proxy_the_session_cookie_is_secure_and_plain_http_stays_usable() {
    let e = env(true).await;
    let creds = json!({"username": "admin", "password": PW});
    // 经 HTTPS 反代（Caddy 带 X-Forwarded-Proto: https）：加 Secure，其余属性不变
    let sc = set_cookie_for(&e, "/api/auth/login", creds.clone(), Some("https")).await;
    for part in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=604800", "Secure"] {
        assert!(sc.contains(part), "Set-Cookie 缺 {part}：{sc}");
    }
    // 退出清 cookie 时属性要一致，否则浏览器不会覆盖掉带 Secure 的那个
    let cleared = set_cookie_for(&e, "/api/auth/logout", json!({}), Some("https")).await;
    assert!(cleared.contains("Max-Age=0") && cleared.contains("Secure"), "{cleared}");
    // 直连（没有这个头 / 反代说是 http）：不加 Secure，本机 http 登录照常能用
    for proto in [None, Some("http")] {
        let sc = set_cookie_for(&e, "/api/auth/login", creds.clone(), proto).await;
        assert!(!sc.contains("Secure"), "{proto:?}: {sc}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_wrong_passwords_lock_out_even_the_right_one_for_a_while() {
    let e = env(true).await;
    for _ in 0..5 {
        assert_eq!(e.login("admin", "wrong-password-1").await.status, StatusCode::UNAUTHORIZED);
    }
    let r = e.login("admin", PW).await;
    assert_eq!((r.status, code(&r)), (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"), "{}", r.text);
    assert!(r.set_cookie.is_none());
    // 保险库解锁的限速是另一个计数，不受登录失败影响（反过来也一样）
    let (s, _) = {
        let r = e.send(&e.authed, Method::POST, "/api/vault/unlock", None, Some(json!({"passphrase": "x"}))).await;
        (r.status, r.text)
    };
    assert_ne!(s, StatusCode::TOO_MANY_REQUESTS);
}

/// 经反代访问时（对端是回环、真实地址在 `X-Forwarded-For` 最右边）：限速按真实来源分桶，审计记的也是真实来源
#[tokio::test(flavor = "multi_thread")]
async fn behind_a_proxy_one_source_hammering_the_login_does_not_lock_out_another_and_the_audit_names_both() {
    let e = env(true).await;
    let login_from = |xff: &'static str, pw: &'static str| {
        let e = &e;
        async move {
            let r = e.http.post(format!("{}/api/auth/login", e.base)).header("content-type", "application/json").header("x-forwarded-for", xff).body(json!({"username": "admin", "password": pw}).to_string()).send().await.unwrap();
            let status = r.status();
            (status, r.headers().get("set-cookie").map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string()))
        }
    };
    // 攻击者把自己的名额用光
    for _ in 0..5 {
        assert_eq!(login_from("203.0.113.9", "wrong-password-1").await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(login_from("203.0.113.9", PW).await.0, StatusCode::TOO_MANY_REQUESTS);
    // 它在头里伪造别的地址也没用：只认最右边（代理写的）那一项
    assert_eq!(login_from("198.51.100.7, 203.0.113.9", PW).await.0, StatusCode::TOO_MANY_REQUESTS);
    // 管理员从自己的地址照常登录
    let (status, session) = login_from("198.51.100.7", PW).await;
    assert_eq!(status, StatusCode::OK);
    // 并发的错口令也一个一个占名额：20 个同时发，最多 5 个真的去校验，其余直接 429
    let burst = futures_burst(&e, "192.0.2.77", 20).await;
    assert_eq!(burst.iter().filter(|s| **s == StatusCode::UNAUTHORIZED).count(), 5, "{burst:?}");
    assert_eq!(burst.iter().filter(|s| **s == StatusCode::TOO_MANY_REQUESTS).count(), 15, "{burst:?}");

    // 之后的操作在审计里是「用户名@真实地址」；登录失败那几条记的是攻击者的地址
    let session = session.unwrap();
    let r = e.http.post(format!("{}/api/vault/lock", e.base)).header("content-type", "application/json").header("cookie", &session).header("x-forwarded-for", "198.51.100.7").body("{}").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let audit = e.with(&session, Method::GET, "/api/audit?limit=100", None).await;
    let rows = audit.body["audit"].as_array().unwrap();
    let addr_of = |action: &str| rows.iter().find(|r| r["action"] == action).map(|r| r["remote_addr"].as_str().unwrap().to_string());
    assert_eq!(addr_of("vault.lock").as_deref(), Some("admin@198.51.100.7"));
    assert_eq!(addr_of("auth.login").as_deref(), Some("198.51.100.7"));
    assert!(rows.iter().any(|r| r["action"] == "auth.login_failed" && r["remote_addr"] == "203.0.113.9"));
}

/// 同一个来源同时发 `n` 个错口令登录，返回各自的状态码
async fn futures_burst(e: &Env, xff: &'static str, n: usize) -> Vec<StatusCode> {
    let mut tasks = Vec::new();
    for _ in 0..n {
        let (http, url) = (e.http.clone(), format!("{}/api/auth/login", e.base));
        tasks.push(tokio::spawn(async move {
            http.post(url).header("content-type", "application/json").header("x-forwarded-for", xff).body(json!({"username": "admin", "password": "wrong-password-1"}).to_string()).send().await.unwrap().status()
        }));
    }
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_the_password_validates_checks_the_current_one_and_logs_out_the_others() {
    let e = env(true).await;
    let a = e.login("admin", PW).await.session();
    let b = e.login("admin", PW).await.session();
    let change = |cookie: String, cur: &str, new: &str| {
        let body = json!({"current_password": cur, "new_password": new});
        let (e, cookie) = (&e, cookie);
        async move { e.with(&cookie, Method::POST, "/api/auth/password", Some(body)).await }
    };
    // 校验：太短 / 和当前一样 / 当前口令不对
    let r = change(a.clone(), PW, "short").await;
    assert_eq!((r.status, code(&r)), (StatusCode::UNPROCESSABLE_ENTITY, "weak_password"));
    let r = change(a.clone(), PW, PW).await;
    assert_eq!((r.status, code(&r)), (StatusCode::UNPROCESSABLE_ENTITY, "same_password"));
    let r = change(a.clone(), "not-the-password", "brand-new-password-1").await;
    assert_eq!((r.status, code(&r)), (StatusCode::UNPROCESSABLE_ENTITY, "wrong_password"), "不是 401：401 会让前端当成登录过期");
    // 这些都没改动任何东西
    assert_eq!(e.login("admin", PW).await.status, StatusCode::OK);

    // 成功：自己的会话还在，别的会话全部作废，旧口令不能再登录，新口令可以
    let r = change(a.clone(), PW, "brand-new-password-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(e.with(&a, Method::GET, "/api/accounts", None).await.status, StatusCode::OK);
    assert_eq!(e.with(&b, Method::GET, "/api/accounts", None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(e.login("admin", PW).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(e.login("admin", "brand-new-password-1").await.status, StatusCode::OK);

    let audit = e.with(&a, Method::GET, "/api/audit?limit=100", None).await;
    assert!(audit.text.contains("auth.password_changed") && audit.text.contains("auth.password_change_failed"));
    for secret in [PW, "brand-new-password-1", "not-the-password"] {
        assert!(!audit.text.contains(secret));
    }
}

/// 用内置默认口令的真实哈希（64 MiB argon2）：默认账号能建出来、被标成「还在用默认口令」、改过之后标记消失，重启也不会被换回去
#[tokio::test(flavor = "multi_thread")]
async fn the_builtin_admin_is_flagged_while_on_the_default_password_and_never_reset_by_a_restart() {
    let e = env(false).await;
    let me = e.send(&e.authed, Method::GET, "/api/auth/me", None, None).await;
    assert_eq!((me.body["username"].clone(), me.body["default_password"].clone()), (json!("admin"), json!(true)));
    // 错口令照样被拒（走的是真实哈希）
    let r = e.login("admin", "definitely-not-the-default").await;
    assert_eq!((r.status, code(&r)), (StatusCode::UNAUTHORIZED, "invalid_credentials"));

    // 同一个库再启动一次（ensure_admin 再跑一遍）：改过的口令不会被默认值覆盖
    let store = Store::open_memory().unwrap();
    assert!(store.ensure_admin(moi_api::DEFAULT_ADMIN_HASH, 1).unwrap());
    let new = hash_secret_with("changed-password-1", 64, 1, 1).unwrap();
    let id = store.get_user_by_name("admin").unwrap().unwrap().id;
    store.set_user_password_hash(id, &new, 2).unwrap();
    let state = ApiState::new(store, Arc::new(MockSignerFactory::new()), &[1], &[]).unwrap();
    assert_eq!(state.shared_store().lock().get_user(id).unwrap().unwrap().password_hash, new);
}
