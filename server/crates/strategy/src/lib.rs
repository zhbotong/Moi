//! moi-strategy：μ/σ 估计、成本模型、时段状态机，以及把它们串起来的 `Engine`。
//! 引擎是纯逻辑：不做 I/O、不读系统时间（时间只来自事件与 `on_tick(now_ms)`），所以实盘、回放、纸面共用。

pub mod cost;
pub mod engine;
pub mod estimator;
pub mod ewma;
pub mod micro;
pub mod params;
pub mod session;
pub mod view;

pub use engine::{DirEval, Engine, EngineOut, PairMeta};
pub use micro::MicroView;
pub use params::{FeeTable, LighterTier, Params, WeekendOpens};
pub use session::{et_day_key, Calendar, CalendarCoverage, CoverageState, SessionInfo, SessionKind, SessionState};
pub use view::{Bar, PairView};
