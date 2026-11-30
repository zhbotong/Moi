//! 策略模板接口集成测试：进程内起真实的 axum 服务，走真实的 HTTP + SQLite（内存库）。

mod common;

use moi_api::{serve_on, ApiState, CatalogCfg, MockSignerFactory};
use moi_runtime::Runtime;
use moi_store::{NewMarket, NewPair, NewSource, Store};
use moi_strategy::Calendar;
use parking_lot::Mutex;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;

struct Env {
    base: String,
    http: reqwest::Client,
    store: Arc<Mutex<Store>>,
}

async fn env_with(runtime: bool) -> Env {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut state = ApiState::new(Store::open_memory().unwrap(), Arc::new(MockSignerFactory::new()), &[port], &[]).unwrap().with_catalog(CatalogCfg::default());
    let store = state.shared_store();
    if runtime {
        state = state.with_runtime(Runtime::new(store.clone(), Calendar::nyse_default()));
    }
    let http = common::authed_client(&state);
    tokio::spawn(serve_on(listener, state, std::future::pending()));
    Env { base: format!("http://127.0.0.1:{port}"), http, store }
}

impl Env {
    async fn call(&self, m: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.http.request(m.clone(), format!("{}{path}", self.base));
        if m != Method::GET {
            r = r.header("content-type", "application/json");
        }
        if let Some(b) = body {
            r = r.body(b.to_string());
        }
        let resp = r.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn get(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::GET, p, None).await
    }
    async fn post(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::POST, p, Some(b)).await
    }
    async fn put(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, p, Some(b)).await
    }
    async fn patch(&self, p: &str, b: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, p, Some(b)).await
    }
    async fn delete(&self, p: &str) -> (StatusCode, Value) {
        self.call(Method::DELETE, p, None).await
    }

    /// 在库里造一个已确认的匹配对（外键需要它真实存在）。`dex` 为空 = HL 主 dex。返回匹配对 id。
    fn make_pair(&self, hl_coin: &str, dex: &str, lt_market: u32) -> i64 {
        let mut s = self.store.lock();
        let src = |ex: &str| NewSource { exchange: ex.into(), network: "custom".into(), rest_url: "http://127.0.0.1:1".into(), dex: if ex == "hyperliquid" { dex.into() } else { String::new() }, label: format!("{ex}-{dex}"), origin: "manual".into() };
        let hl = s.upsert_source(&src("hyperliquid"), 1).unwrap().0;
        let lt = s.upsert_source(&src("lighter"), 1).unwrap().0;
        let mk = |ext: &str| NewMarket {
            ext_id: ext.into(), symbol: ext.into(), base: "X".into(), status: "active".into(), size_decimals: 3, price_decimals: Some(2), min_base: Some(0.04), min_quote: Some(10.0), max_leverage: Some(20.0),
            mark_px: Some(100.0), index_px: None, funding_bp_h: None, open_interest: None, day_ntl_vlm: None, extra_json: "{}".into(),
        };
        let mut hm: Vec<NewMarket> = s.markets_of_sources(&[hl]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        let mut lm: Vec<NewMarket> = s.markets_of_sources(&[lt]).unwrap().iter().map(|m| mk(&m.ext_id)).collect();
        hm.push(mk(hl_coin));
        lm.push(mk(&lt_market.to_string()));
        s.replace_markets(hl, &hm, 2).unwrap();
        s.replace_markets(lt, &lm, 2).unwrap();
        let h = s.markets_of_sources(&[hl]).unwrap().into_iter().find(|m| m.ext_id == hl_coin).unwrap().id;
        let l = s.markets_of_sources(&[lt]).unwrap().into_iter().find(|m| m.ext_id == lt_market.to_string()).unwrap().id;
        s.create_pair(&NewPair { symbol: hl_coin.rsplit(':').next().unwrap().into(), hl_market_id: h, lt_market_id: l, state: "active".into(), note: String::new(), dev_bp: None, dev_basis: None, dev_at: None, dev_confirmed: false }, 3).unwrap()
    }
}

fn err_code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

#[tokio::test]
async fn strategy_crud_schema_copy_and_delete() {
    let e = env_with(false).await;
    // 参数表：界面据此生成参数编辑器
    let (s, schema) = e.get("/api/strategies/schema").await;
    assert_eq!(s, StatusCode::OK);
    let f = |p: &str| schema["fields"].as_array().unwrap().iter().find(|x| x["path"] == p).cloned().unwrap_or_else(|| panic!("参数表缺 {p}"));
    assert_eq!((f("strategy.u_usd")["hot"].clone(), f("strategy.u_usd")["int"].clone(), f("strategy.u_usd")["label"].clone()), (json!(true), json!(false), json!("单层规模")));
    assert_eq!((f("strategy.layers")["int"].clone(), f("strategy.hl_a_s")["hot"].clone(), f("trade.layers")["hidden"].clone()), (json!(true), json!(false), json!(true)));
    assert_eq!(f("strategy.lighter_tier")["choices"], json!(["standard", "plus", "premium"]));
    assert!(schema["groups"].as_array().unwrap().iter().all(|g| g["id"] != "risk"), "风控限额不在模板的参数分组里");

    // 创建：起步默认值（盘口最少 3 档）、版本 1
    let (s, a) = e.post("/api/strategies", json!({"name": "基础", "note": "起步"})).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!((a["version"].clone(), a["archived"].clone(), a["params"]["strategy"]["min_book_levels"].clone(), a["params"]["strategy"]["u_usd"].clone()), (json!(1), json!(false), json!(3), json!(500.0)));
    let id = a["id"].as_i64().unwrap();
    // 名称唯一、不能为空
    assert_eq!(err_code(&e.post("/api/strategies", json!({"name": "基础"})).await.1), "label_taken");
    assert_eq!(err_code(&e.post("/api/strategies", json!({"name": "  "})).await.1), "invalid_label");
    // 改一个参数再复制：副本拿到的是改过的参数，独立的版本号和历史
    let (s, _) = e.post(&format!("/api/strategies/{id}/params/apply"), json!({"patch": {"strategy": {"u_usd": 300.0}}, "expect_version": 1, "note": "调小"})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, b) = e.post("/api/strategies", json!({"name": "激进", "copy_from": id})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!((b["version"].clone(), b["params"]["strategy"]["u_usd"].clone()), (json!(1), json!(300.0)));
    let (_, h) = e.get(&format!("/api/strategies/{}/history", b["id"])).await;
    assert!(h[0]["note"].as_str().unwrap().contains("复制自「基础」v2"), "{h}");
    assert_eq!(err_code(&e.post("/api/strategies", json!({"name": "x", "copy_from": 9999})).await.1), "not_found");
    // 列表、改名 / 备注 / 归档
    let (_, list) = e.get("/api/strategies").await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    let (s, p) = e.patch(&format!("/api/strategies/{id}"), json!({"name": "基础 v2", "note": "备注", "archived": true})).await;
    assert_eq!((s, p["name"].clone(), p["archived"].clone(), p["version"].clone()), (StatusCode::OK, json!("基础 v2"), json!(true), json!(2)), "改名 / 归档不产生新版本");
    assert_eq!(e.get("/api/strategies").await.1.as_array().unwrap().len(), 1, "归档的默认不列出");
    assert_eq!(e.get("/api/strategies?archived=true").await.1.as_array().unwrap().len(), 2);
    // 删除
    assert_eq!(e.delete(&format!("/api/strategies/{id}")).await.0, StatusCode::OK);
    assert_eq!(e.get(&format!("/api/strategies/{id}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.delete(&format!("/api/strategies/{id}")).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn exchange_fees_are_hidden_from_strategy_schema_but_backward_compatible() {
    let e = env_with(false).await;
    // 手续费已迁入账户管理：策略参数分组不再暴露 fees，但旧字段仍保留（hidden=true）以兼容旧模板与历史回滚。
    let (_, schema) = e.get("/api/strategies/schema").await;
    assert!(!schema["groups"].as_array().unwrap().iter().any(|g| g["id"] == "fees"), "{schema}");
    let fees: Vec<_> = schema["fields"].as_array().unwrap().iter().filter(|x| x["group"] == "fees").collect();
    assert_eq!(fees.len(), 6);
    assert!(fees.iter().all(|x| x["path"].as_str().is_some_and(|p| p.ends_with("_taker_bp"))
        && x["hot"] == json!(false) && x["hidden"] == json!(true) && x["unit"] == "bp" && x["int"] == json!(false)));
    let main_taker = fees.iter().find(|x| x["path"] == "strategy.fees.hl_main_taker_bp").unwrap();
    assert_eq!((main_taker["default"].clone(), main_taker["label"].clone()), (json!(4.5), json!("Hyperliquid 主 dex · taker")));

    // 新模板带着默认费率表
    let (_, a) = e.post("/api/strategies", json!({"name": "费率"})).await;
    let id = a["id"].as_i64().unwrap();
    assert_eq!(a["params"]["strategy"]["fees"]["hl_growth_taker_bp"], json!(0.9));
    let url = |p: &str| format!("/api/strategies/{id}/params/{p}");

    // 预览：改成自己账户的费率，列为需重启
    let patch = json!({"strategy": {"fees": {"hl_main_taker_bp": 3.5, "hl_growth_taker_bp": 0.7}}});
    let (s, pv) = e.post(&url("preview"), json!({"patch": patch})).await;
    assert_eq!(s, StatusCode::OK, "{pv}");
    assert_eq!(pv["changes"].as_array().unwrap().len(), 2);
    assert_eq!(pv["needs_restart"], json!(["strategy.fees.hl_growth_taker_bp", "strategy.fees.hl_main_taker_bp"]));

    // 旧费率参数与越界费率都会被拒绝
    let (s, bad) = e.post(&url("preview"), json!({"patch": {"strategy": {"fees": {"lt_plus_maker_bp": 9.0}}}})).await;
    assert_eq!((s, err_code(&bad)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_params"));
    assert!(bad["error"]["message"].as_str().unwrap().contains("未知参数"), "{bad}");
    let (s, bad) = e.post(&url("preview"), json!({"patch": {"strategy": {"fees": {"hl_main_taker_bp": 450.0}}}})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(bad["error"]["message"].as_str().unwrap().contains("超出允许范围"), "{bad}");

    // 应用 → 落库、进历史；读回来的是新费率，没改的保持默认
    let (s, ap) = e.post(&url("apply"), json!({"patch": patch, "expect_version": 1, "note": "按账户实际费率"})).await;
    assert_eq!(s, StatusCode::OK, "{ap}");
    let f = &ap["strategy"]["params"]["strategy"]["fees"];
    assert_eq!((f["hl_main_taker_bp"].clone(), f["hl_growth_taker_bp"].clone()), (json!(3.5), json!(0.7)));
    assert_eq!(e.get(&format!("/api/strategies/{id}")).await.1["params"]["strategy"]["fees"]["hl_main_taker_bp"], json!(3.5));
    // 回滚把费率恢复成默认
    let (s, rb) = e.post(&url("rollback"), json!({"expect_version": 2})).await;
    assert_eq!(s, StatusCode::OK, "{rb}");
    assert_eq!(rb["strategy"]["params"]["strategy"]["fees"]["hl_main_taker_bp"], json!(4.5));

    // 旧版本同时改过挂单参数和吃单费率。回滚时只能恢复仍在使用的费率。
    let mut params = rb["strategy"]["params"].clone();
    params["strategy"]["fees"]["hl_main_taker_bp"] = json!(3.5);
    let old_changes = json!([
        {"path": "trade.e3_max_away_bp", "old": 8.0, "new": 10.0},
        {"path": "strategy.fees.hl_main_taker_bp", "old": 4.5, "new": 3.5}
    ]);
    e.store.lock().apply_strategy_params(id, 3, &params.to_string(), &old_changes.to_string(), "test", "", 10).unwrap();
    let (s, history) = e.get(&format!("/api/strategies/{id}/history")).await;
    assert_eq!(s, StatusCode::OK, "{history}");
    assert_eq!(history[0]["changes"], json!([old_changes[1].clone()]));
    let (s, rb) = e.post(&url("rollback"), json!({"expect_version": 4})).await;
    assert_eq!(s, StatusCode::OK, "{rb}");
    assert_eq!(rb["strategy"]["params"]["strategy"]["fees"]["hl_main_taker_bp"], json!(4.5));
}

#[tokio::test]
async fn params_preview_apply_conflict_and_rollback() {
    let e = env_with(false).await;
    let id = e.post("/api/strategies", json!({"name": "p"})).await.1["id"].as_i64().unwrap();
    let url = |p: &str| format!("/api/strategies/{id}/params/{p}");

    // 预览：列出变更和需重启项，不写任何东西
    let (s, pv) = e.post(&url("preview"), json!({"patch": {"strategy": {"u_usd": 300.0, "hl_a_s": 30.0}, "trade": {"p0_bp": 10.0}}})).await;
    assert_eq!(s, StatusCode::OK, "{pv}");
    assert_eq!(pv["changes"].as_array().unwrap().len(), 3);
    assert_eq!(pv["needs_restart"], json!(["strategy.hl_a_s"]));
    assert_eq!(e.get(&format!("/api/strategies/{id}")).await.1["version"], json!(1));

    // 校验错误：全部列在 details.errors 里
    let (s, bad) = e.post(&url("preview"), json!({"patch": {"strategy": {"u_usd": 99999.0, "nope": 1}}})).await;
    assert_eq!((s, err_code(&bad)), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_params"));
    assert!(bad["error"]["details"]["errors"][0].as_str().unwrap().contains("未知参数"), "{bad}");
    // 全局硬风控限额不能在模板里改
    let (s, risk) = e.post(&url("preview"), json!({"patch": {"trade": {"risk": {"max_total_notional_usd": 1000.0}}}})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(risk["error"]["message"].as_str().unwrap().contains("全局风控"), "{risk}");

    // 应用：整数参数收浮点（4000.0）、层数两边自动同步
    let (s, ap) = e.post(&url("apply"), json!({"patch": {"strategy": {"u_usd": 300.0, "stale_a_ms": 4000.0, "layers": 3}}, "expect_version": 1, "note": "试试"})).await;
    assert_eq!(s, StatusCode::OK, "{ap}");
    let p = &ap["strategy"]["params"];
    assert_eq!((ap["strategy"]["version"].clone(), p["strategy"]["u_usd"].clone(), p["strategy"]["stale_a_ms"].clone(), p["strategy"]["layers"].clone(), p["trade"]["layers"].clone()), (json!(2), json!(300.0), json!(4000), json!(3), json!(3)));
    assert_eq!(ap["changes"].as_array().unwrap().len(), 4, "u_usd + stale_a_ms + 两处 layers");

    // 版本过期：409，带上当前版本
    let (s, c) = e.post(&url("apply"), json!({"patch": {"strategy": {"u_usd": 200.0}}, "expect_version": 1})).await;
    assert_eq!((s, err_code(&c), c["error"]["details"]["current_version"].clone()), (StatusCode::CONFLICT, "version_conflict", json!(2)));
    // 没有任何变更：422
    let (s, n) = e.post(&url("apply"), json!({"patch": {"strategy": {"u_usd": 300.0}}, "expect_version": 2})).await;
    assert_eq!((s, err_code(&n)), (StatusCode::UNPROCESSABLE_ENTITY, "no_changes"));
    // 再来一次变更（版本 3），然后回滚它：u_usd 回到 300，新版本 4，历史留痕
    e.post(&url("apply"), json!({"patch": {"trade": {"p0_bp": 12.0}}, "expect_version": 2})).await;
    let (s, rb) = e.post(&url("rollback"), json!({"expect_version": 3})).await;
    assert_eq!(s, StatusCode::OK, "{rb}");
    assert_eq!((rb["strategy"]["version"].clone(), rb["strategy"]["params"]["trade"]["p0_bp"].clone(), rb["strategy"]["params"]["strategy"]["u_usd"].clone()), (json!(4), json!(8.0), json!(300.0)));
    // 回滚也要带对版本；v1（创建时）没有可回滚的变更
    assert_eq!(err_code(&e.post(&url("rollback"), json!({"expect_version": 1})).await.1), "version_conflict");
    let id2 = e.post("/api/strategies", json!({"name": "fresh"})).await.1["id"].as_i64().unwrap();
    assert_eq!(err_code(&e.post(&format!("/api/strategies/{id2}/params/rollback"), json!({"expect_version": 1})).await.1), "no_rollback");

    // 历史：新的在前，带操作者、备注、变更明细
    let (_, h) = e.get(&format!("/api/strategies/{id}/history")).await;
    assert_eq!(h.as_array().unwrap().iter().map(|x| x["version"].as_i64().unwrap()).collect::<Vec<_>>(), vec![4, 3, 2, 1]);
    assert_eq!((h[0]["note"].clone(), h[2]["note"].clone(), h[2]["actor"].clone()), (json!("回滚 v3"), json!("试试"), json!("admin@127.0.0.1")));
    assert_eq!(h[0]["changes"][0]["path"], json!("trade.p0_bp"));
    // 审计里有记录（不含密钥，只有动作）
    let (_, audit) = e.get("/api/audit?limit=50").await;
    assert!(audit.to_string().contains("strategy.params"), "{audit}");
}

#[tokio::test]
async fn watch_validation_pair_protection_and_signals_without_runtime() {
    let e = env_with(false).await;
    let hip3 = e.make_pair("io:NVDA", "io", 15);
    let main_dex = e.make_pair("BTC", "", 1);
    let id = e.post("/api/strategies", json!({"name": "w"})).await.1["id"].as_i64().unwrap();
    let w = format!("/api/strategies/{id}/watch");

    // 校验：不存在的对、重复、非法时段、太多
    assert_eq!(err_code(&e.put(&w, json!({"items": [{"pair_id": 9999}]})).await.1), "unknown_pair");
    assert_eq!(err_code(&e.put(&w, json!({"items": [{"pair_id": hip3}, {"pair_id": hip3}]})).await.1), "duplicate_pair");
    assert_eq!(err_code(&e.put(&w, json!({"items": [{"pair_id": hip3, "session_kind": "crypto"}]})).await.1), "invalid_session_kind");
    // 默认时段类型按数据源推：HIP-3 dex → nyse，主 dex → 24x7；也可以显式指定
    let (s, out) = e.put(&w, json!({"items": [{"pair_id": hip3}, {"pair_id": main_dex}]})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    let kinds: Vec<(String, String, String)> = out["watch"].as_array().unwrap().iter().map(|x| (x["symbol"].as_str().unwrap().into(), x["session_kind"].as_str().unwrap().into(), x["default_session_kind"].as_str().unwrap().into())).collect();
    assert_eq!(kinds, vec![("NVDA".into(), "nyse".into(), "nyse".into()), ("BTC".into(), "24x7".into(), "24x7".into())]);
    let (_, out) = e.put(&w, json!({"items": [{"pair_id": hip3, "session_kind": "24x7"}]})).await;
    assert_eq!((out["watch"][0]["session_kind"].clone(), out["watch"][0]["default_session_kind"].clone()), (json!("24x7"), json!("nyse")), "显式指定的值保留，同时告诉界面默认值是什么");

    // 被观察的匹配对不能解除，提示是谁在观察
    let (s, d) = e.delete(&format!("/api/market-pairs/{hip3}")).await;
    assert_eq!((s, err_code(&d)), (StatusCode::CONFLICT, "in_use"));
    assert!(d["error"]["message"].as_str().unwrap().contains("「w」"), "{d}");
    // 取消观察后才能解除
    e.put(&w, json!({"items": []})).await;
    assert_eq!(e.delete(&format!("/api/market-pairs/{hip3}")).await.0, StatusCode::OK);

    // 没有运行时：信号 503（模板的增删改不受影响），运行时状态为未启用
    let (s, sig) = e.get(&format!("/api/strategies/{id}/signals")).await;
    assert_eq!((s, err_code(&sig)), (StatusCode::SERVICE_UNAVAILABLE, "runtime_disabled"));
    assert_eq!(e.get("/api/runtime").await.1["enabled"], json!(false));

    // 价差历史：范围校验、不存在的对
    assert_eq!(e.get(&format!("/api/strategies/{id}/pairs/{main_dex}/bars")).await.1["bars"], json!([]));
    assert_eq!(e.get(&format!("/api/strategies/{id}/pairs/9999/bars")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(err_code(&e.get(&format!("/api/strategies/{id}/pairs/{main_dex}/bars?from=100&to=50")).await.1), "invalid_range");
    assert_eq!(err_code(&e.get(&format!("/api/strategies/{id}/pairs/{main_dex}/bars?from=0&to=99999999999")).await.1), "invalid_range");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signals_with_runtime_start_and_stop_with_the_watch_list() {
    let e = env_with(true).await;
    let pair = e.make_pair("BTC", "", 1);
    let id = e.post("/api/strategies", json!({"name": "live"})).await.1["id"].as_i64().unwrap();

    // 没有观察对：空闲
    let (s, sig) = e.get(&format!("/api/strategies/{id}/signals")).await;
    assert_eq!((s, sig["state"].clone(), sig["pairs"].clone()), (StatusCode::OK, json!("idle"), json!([])));
    assert_eq!(e.get("/api/runtime").await.1["enabled"], json!(true));

    // 设置观察对：监控启动（交易所连不上也没关系——这里只验证结构；盘口数据的端到端在 moi-runtime 的测试里）
    let (s, out) = e.put(&format!("/api/strategies/{id}/watch"), json!({"items": [{"pair_id": pair}]})).await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert!(out["monitor"].is_object(), "设置观察对后模板应带上监控状态：{out}");
    let mut snap = Value::Null;
    for _ in 0..40 {
        let (_, v) = e.get(&format!("/api/strategies/{id}/signals")).await;
        if v["pairs"].as_array().is_some_and(|p| !p.is_empty()) {
            snap = v;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(snap["state"], json!("running"), "{snap}");
    let p = &snap["pairs"][0];
    assert_eq!((p["market_pair_id"].clone(), p["symbol"].clone(), p["session"].clone(), p["meta"]["session_kind"].clone(), p["meta"]["hl_main_dex"].clone()), (json!(pair), json!("BTC"), json!("24X7"), json!("24x7"), json!(true)));
    assert_eq!(p["warmed"], json!(false));

    // 热更新参数推到监控：快照里的版本跟上
    let (s, _) = e.post(&format!("/api/strategies/{id}/params/apply"), json!({"patch": {"strategy": {"u_usd": 800.0, "hl_a_s": 30.0}}, "expect_version": 1})).await;
    assert_eq!(s, StatusCode::OK);
    let mut v2 = Value::Null;
    for _ in 0..40 {
        let (_, v) = e.get(&format!("/api/strategies/{id}/signals")).await;
        if v["version"] == json!(2) {
            v2 = v;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(v2["pending_restart"], json!(["strategy.hl_a_s"]), "{v2}");

    // 清空观察对：监控停止
    e.put(&format!("/api/strategies/{id}/watch"), json!({"items": []})).await;
    assert_eq!(e.get(&format!("/api/strategies/{id}/signals")).await.1["state"], json!("idle"));
    // 删除模板
    assert_eq!(e.delete(&format!("/api/strategies/{id}")).await.0, StatusCode::OK);
}

#[tokio::test]
async fn strategy_kinds_and_directional_template_lifecycle() {
    let e = env_with(false).await;
    let (s, kinds) = e.get("/api/strategy-kinds").await;
    assert_eq!(s, StatusCode::OK, "{kinds}");
    let arr = kinds.as_array().unwrap();
    assert!(arr.iter().any(|k| k["kind"] == "spread_arb" && k["implemented"] == true));
    assert!(arr.iter().any(|k| k["kind"] == "directional" && k["implemented"] == true && k["target_kind"] == "single_market"));
    assert!(arr.iter().any(|k| k["kind"] == "market_making" && k["required_capabilities"]["requires_post_only"] == true));

    // 未开放实现的策略类型禁止创建
    let (s, bad) = e.post("/api/strategies", json!({"name": "做市试水", "kind": "market_making"})).await;
    assert_eq!((s, err_code(&bad)), (StatusCode::UNPROCESSABLE_ENTITY, "strategy_kind_unimplemented"));

    // 创建单所方向性策略模板，支持预览、应用、回滚
    let (s, created) = e.post("/api/strategies", json!({"name": "BTC 均值回归", "kind": "directional", "note": "单腿试点"})).await;
    assert_eq!(s, StatusCode::OK, "{created}");
    assert_eq!(created["kind"], json!("directional"));
    let id = created["id"].as_i64().unwrap();

    let (s, pv) = e.post(&format!("/api/strategies/{id}/params/preview"), json!({"patch": {"signal": {"entry_z": 2.5}, "exit": {"stop_loss_bp": 30.0}}})).await;
    assert_eq!(s, StatusCode::OK, "{pv}");
    assert_eq!(pv["changes"].as_array().unwrap().len(), 2);

    let (s, ap) = e.post(&format!("/api/strategies/{id}/params/apply"), json!({"patch": {"signal": {"entry_z": 2.5}}, "expect_version": 1, "note": "调高阈值"})).await;
    assert_eq!(s, StatusCode::OK, "{ap}");
    assert_eq!(ap["strategy"]["version"], json!(2));
    assert_eq!(ap["strategy"]["params"]["signal"]["entry_z"], json!(2.5));

    let (s, rb) = e.post(&format!("/api/strategies/{id}/params/rollback"), json!({"expect_version": 2})).await;
    assert_eq!(s, StatusCode::OK, "{rb}");
    assert_eq!(rb["strategy"]["version"], json!(3));
    assert_eq!(rb["strategy"]["params"]["signal"]["entry_z"], json!(2.0));
}
