//! moi-execution：订单状态机、价格取整、E1 顺序执行、对冲守护。
//! 纯逻辑：只接收 `OrderEvent` / 定时器，输出 `Command`；真实网关与模拟交易所都在它之外。

pub mod exec;
pub mod guard;
pub mod order;
pub mod price;
pub mod quoter;
pub mod single;

pub use exec::{Exec, ExecMode, ExecOut, ExecParams, IntentKind, IntentSpec, IntentState, Quotes};
pub use guard::{Guard, GuardAction, GuardParams, GuardView, Plan};
pub use order::{OrderRec, OrderState};
pub use price::PriceRule;
pub use quoter::{QuoteManager, QuoteParams, TargetQuote};
pub use single::{SingleExecOut, SingleLegExec, SingleOrderSpec};
