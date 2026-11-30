//! moi-sim：回放、模拟交易所与纸面/回测运行器。

pub mod backtest;
pub mod core_runner;
pub mod exchange;
pub mod paper;
pub mod replay;

pub use backtest::{run_backtest, run_backtest_with, Report};
pub use core_runner::{run_core_replay, CoreRunner, SingleMarketMeta, SingleVenueBooks};
pub use exchange::{BookAccess, Faults, MarginModel, SimConfig, SimExchange, SimOut};
pub use paper::{LiveSink, Runner};
pub use replay::{frames_disk_bytes, load_frames, run_replay, ReplayOut, Replayer};
