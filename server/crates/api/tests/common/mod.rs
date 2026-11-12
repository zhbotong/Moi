//! 集成测试共用：带着有效登录会话的 HTTP 客户端。
//!
//! 所有受保护的接口都要登录；测试用 `ApiState::test_session`（`test-util` 特性）直接拿一个管理员会话令牌，
//! 作为默认 cookie 带上，不用每个用例都跑一遍 argon2 登录。登录流程本身在 `auth.rs` 里单独测。

use moi_api::ApiState;

/// 每个请求都自动带上管理员会话 cookie 的客户端
#[allow(dead_code)]
pub fn authed_client(state: &ApiState) -> reqwest::Client {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(reqwest::header::COOKIE, format!("moi_session={}", state.test_session()).parse().unwrap());
    reqwest::Client::builder().default_headers(h).build().unwrap()
}
