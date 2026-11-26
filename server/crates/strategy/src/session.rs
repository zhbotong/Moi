//! 美股交易时段状态机（America/New_York）。日历只是先验：节假日表须每年核对一次。

use chrono::{Datelike, NaiveDate, NaiveTime, TimeZone, Timelike, Weekday};
use chrono_tz::America::New_York;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SessionState {
    Rth,
    Pre,
    Post,
    Ovn,
    Weekend,
    Holiday,
    /// 全天候（`SessionKind::Continuous`）：没有时段划分、没有 LULD、没有休市。
    #[serde(rename = "24X7")]
    Continuous,
}

/// 一个品种按哪种交易时段规则运行。每个匹配对各自一个，所以同一个引擎里可以混着跑。
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionKind {
    /// 美股时段（RTH / PRE / POST / OVN / 周末 / 休市 + LULD 带）：HIP-3 美股永续用这个
    #[default]
    #[serde(rename = "nyse")]
    Nyse,
    /// 24 小时：币种永续用这个。策略参数是按美股调出来的，用在币种上**未经验证**。
    #[serde(rename = "24x7")]
    Continuous,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Nyse => "nyse",
            SessionKind::Continuous => "24x7",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "nyse" => Some(SessionKind::Nyse),
            "24x7" => Some(SessionKind::Continuous),
            _ => None,
        }
    }
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Rth => "RTH",
            SessionState::Pre => "PRE",
            SessionState::Post => "POST",
            SessionState::Ovn => "OVN",
            SessionState::Weekend => "WEEKEND",
            SessionState::Holiday => "HOLIDAY",
            SessionState::Continuous => "24X7",
        }
    }
    /// 是否按“正常交易时段”的规则运行：RTH，以及全天候（它就是永远在正常时段）。
    /// 估计器的 RTH 分支、LULD 关闭、时间止损都挂在这个判断上。
    pub fn is_rth(self) -> bool {
        matches!(self, SessionState::Rth | SessionState::Continuous)
    }
    /// 开仓阈值倍数（附录 D.2）
    pub fn threshold_mult(self) -> f64 {
        self.threshold_mult_with(1.5)
    }
    /// 按配置的盘外倍数计算开仓阈值倍数
    pub fn threshold_mult_with(self, off_mult: f64) -> f64 {
        if self.is_rth() { 1.0 } else { off_mult }
    }
    /// 仓位上限倍数
    pub fn size_mult(self) -> f64 {
        self.size_mult_with(0.5, false)
    }
    /// 按配置的盘外仓位倍数与周末开关计算仓位倍数
    pub fn size_mult_with(self, off_mult: f64, allow_weekend: bool) -> f64 {
        match self {
            SessionState::Rth | SessionState::Continuous => 1.0,
            SessionState::Pre | SessionState::Post | SessionState::Ovn => off_mult,
            SessionState::Weekend | SessionState::Holiday => if allow_weekend { off_mult } else { 0.0 },
        }
    }
}

/// 休市日历剩 90 天以内就提醒
pub const COVERAGE_WARN_DAYS: i64 = 90;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    /// 自定义日历，不设年份限制
    Unlimited,
    Ok,
    /// 快到期了（`COVERAGE_WARN_DAYS` 天以内）：到期后美股时段的对不再开仓
    Expiring,
    /// 已经过期：美股时段的对正被当作休市、不开仓
    Expired,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CalendarCoverage {
    pub through_year: Option<i32>,
    /// 距覆盖范围最后一天（该年 12 月 31 日，美东）还有几天；负数 = 已过期
    pub days_left: Option<i64>,
    pub state: CoverageState,
}

impl CalendarCoverage {
    /// 需要提醒的一句话；日历没问题时 `None`
    pub fn warning(&self) -> Option<String> {
        let y = self.through_year?;
        match self.state {
            CoverageState::Expiring => Some(format!("美股休市日历只覆盖到 {y} 年底，还剩 {} 天：到期后所有美股时段（nyse）的匹配对都当作休市、不再开仓。请核对下一年的休市日，写进配置的 extra_holidays / extra_early_close，并把 holidays_through_year 改成新的年份", self.days_left.unwrap_or(0))),
            CoverageState::Expired => Some(format!("美股休市日历只覆盖到 {y} 年底，已经过期：所有美股时段（nyse）的匹配对正被当作休市、不会开仓。请核对休市日并在配置里追加（extra_holidays / extra_early_close），把 holidays_through_year 改成新的年份")),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub state: SessionState,
    /// 开盘后 / 收盘前的只平不开窗口
    pub close_only_window: bool,
    /// 正常交易时段内，距开盘的分钟数（其他时段为 None）
    pub mins_since_open: Option<i64>,
}

impl SessionInfo {
    /// 全天候品种恒定的时段信息：正常时段、没有只平不开窗口
    pub const fn continuous() -> Self {
        Self { state: SessionState::Continuous, close_only_window: false, mins_since_open: None }
    }
    /// 新开仓是否允许（不含其他风控）
    pub fn opens_allowed(&self) -> bool {
        self.opens_allowed_with(false)
    }
    /// 新开仓是否允许（可显式放行周末/节假日，同时保留 NYSE LULD 保护与盘外估计器）
    pub fn opens_allowed_with(&self, allow_weekend: bool) -> bool {
        !self.close_only_window && (allow_weekend || !matches!(self.state, SessionState::Weekend | SessionState::Holiday))
    }
}

/// 美东日期序号（自 1970-01-01 起的天数）：风控的“单日”以美东日历日为准
pub fn et_day_key(ts_ms: i64) -> i64 {
    let dt = New_York.timestamp_millis_opt(ts_ms).single().expect("valid ts");
    dt.date_naive().signed_duration_since(NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()).num_days()
}

#[derive(Clone, Debug)]
pub struct Calendar {
    holidays: HashSet<NaiveDate>,
    early_close: HashSet<NaiveDate>,
    /// 休市表覆盖的年份（含两端）。落在范围外的交易日**当作休市**（fail closed）：
    /// 宁可不开仓，也不要在一个没核对过的日历上开仓。`None` = 不设限（测试、自定义日历）。
    covered: Option<(i32, i32)>,
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
}

impl Calendar {
    /// NYSE 2026–2027 的默认休市日与提前收盘日（须每年核对；可在配置里覆盖）。
    pub fn nyse_default() -> Self {
        let holidays = [
            d(2026, 1, 1), d(2026, 1, 19), d(2026, 2, 16), d(2026, 4, 3), d(2026, 5, 25), d(2026, 6, 19),
            d(2026, 7, 3), d(2026, 9, 7), d(2026, 11, 26), d(2026, 12, 25),
            d(2027, 1, 1), d(2027, 1, 18), d(2027, 2, 15), d(2027, 3, 26), d(2027, 5, 31), d(2027, 6, 18),
            d(2027, 7, 5), d(2027, 9, 6), d(2027, 11, 25), d(2027, 12, 24),
        ];
        let early = [d(2026, 11, 27), d(2026, 12, 24), d(2027, 11, 26)];
        Self { holidays: holidays.into_iter().collect(), early_close: early.into_iter().collect(), covered: Some((2026, 2027)) }
    }
    /// 在默认日历上追加休市日 / 提前收盘日，并声明现在覆盖到 `through_year`（配置里的 `extra_holidays` 走这里）。
    pub fn extended(mut self, through_year: i32, holidays: impl IntoIterator<Item = NaiveDate>, early_close: impl IntoIterator<Item = NaiveDate>) -> Self {
        self.holidays.extend(holidays);
        self.early_close.extend(early_close);
        if let Some((lo, hi)) = self.covered {
            self.covered = Some((lo, hi.max(through_year)));
        }
        self
    }
    /// 休市表覆盖到哪一年（含）；`None` = 不设限（自定义日历）
    pub fn covered_through(&self) -> Option<i32> {
        self.covered.map(|(_, hi)| hi)
    }

    /// 休市表还能用多久。覆盖范围之外的交易日会被当作休市、美股时段的对一律不开仓（fail closed），
    /// 所以到期前要提前提醒——`now_ms` 由调用方传入，方便测试
    pub fn coverage(&self, now_ms: i64) -> CalendarCoverage {
        let Some(hi) = self.covered_through() else {
            return CalendarCoverage { through_year: None, days_left: None, state: CoverageState::Unlimited };
        };
        let today = New_York.timestamp_millis_opt(now_ms).single().expect("valid ts").date_naive();
        let last_day = NaiveDate::from_ymd_opt(hi, 12, 31).expect("valid date");
        let days_left = last_day.signed_duration_since(today).num_days();
        let state = if days_left < 0 {
            CoverageState::Expired
        } else if days_left <= COVERAGE_WARN_DAYS {
            CoverageState::Expiring
        } else {
            CoverageState::Ok
        };
        CalendarCoverage { through_year: Some(hi), days_left: Some(days_left), state }
    }

    /// 休市表是否覆盖这一年
    pub fn covers_year(&self, year: i32) -> bool {
        self.covered.map_or(true, |(lo, hi)| (lo..=hi).contains(&year))
    }
    pub fn new(holidays: impl IntoIterator<Item = NaiveDate>, early_close: impl IntoIterator<Item = NaiveDate>) -> Self {
        Self { holidays: holidays.into_iter().collect(), early_close: early_close.into_iter().collect(), covered: None }
    }

    pub fn classify(&self, ts_ms: i64, window_min: u32) -> SessionInfo {
        let dt = New_York.timestamp_millis_opt(ts_ms).single().expect("valid ts");
        let date = dt.date_naive();
        let t = dt.time();
        let w = |state| SessionInfo { state, close_only_window: false, mins_since_open: None };
        if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
            return w(SessionState::Weekend);
        }
        if self.holidays.contains(&date) || !self.covers_year(date.year()) {
            return w(SessionState::Holiday);
        }
        let hm = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let close = if self.early_close.contains(&date) { hm(13, 0) } else { hm(16, 0) };
        let open = hm(9, 30);
        if t >= open && t < close {
            let secs = |x: NaiveTime| x.num_seconds_from_midnight() as i64;
            let win = window_min as i64 * 60;
            let close_only = secs(t) - secs(open) < win || secs(close) - secs(t) <= win;
            return SessionInfo { state: SessionState::Rth, close_only_window: close_only, mins_since_open: Some((secs(t) - secs(open)) / 60) };
        }
        if t >= hm(4, 0) && t < open {
            return w(SessionState::Pre);
        }
        if t >= close && t < hm(20, 0) {
            return w(SessionState::Post);
        }
        w(SessionState::Ovn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ms(y: i32, m: u32, day: u32, h: u32, mi: u32, tz_off_h: i64) -> i64 {
        // 以 UTC 构造：本地时间 = UTC + tz_off_h
        chrono::NaiveDate::from_ymd_opt(y, m, day).unwrap().and_hms_opt(h, mi, 0).unwrap().and_utc().timestamp_millis()
            - tz_off_h * 3_600_000
    }
    #[test]
    fn snapshot_moment_is_rth() {
        let cal = Calendar::nyse_default();
        // 文档快照：2026-11-06 16:03 UTC = 11:03 美东（EST，UTC-5）
        let s = cal.classify(ms(2026, 11, 6, 16, 3, 0), 2);
        assert_eq!(s.state, SessionState::Rth);
        assert!(!s.close_only_window);
    }
    #[test]
    fn open_close_windows_and_phases() {
        let cal = Calendar::nyse_default();
        // 2026-11-06 周五，美东 = UTC-5
        let et = |h, m| ms(2026, 11, 6, h, m, -5);
        assert_eq!(cal.classify(et(3, 59), 2).state, SessionState::Ovn);
        assert_eq!(cal.classify(et(4, 0), 2).state, SessionState::Pre);
        assert_eq!(cal.classify(et(9, 31), 2), SessionInfo { state: SessionState::Rth, close_only_window: true, mins_since_open: Some(1) });
        assert_eq!(cal.classify(et(9, 40), 2), SessionInfo { state: SessionState::Rth, close_only_window: false, mins_since_open: Some(10) });
        assert_eq!(cal.classify(et(15, 58), 2), SessionInfo { state: SessionState::Rth, close_only_window: true, mins_since_open: Some(388) });
        assert_eq!(cal.classify(et(16, 0), 2).state, SessionState::Post);
        assert_eq!(cal.classify(et(20, 0), 2).state, SessionState::Ovn);
    }
    #[test]
    fn weekend_holiday_early_close() {
        let cal = Calendar::nyse_default();
        assert_eq!(cal.classify(ms(2026, 11, 7, 15, 0, 0), 2).state, SessionState::Weekend);
        assert_eq!(cal.classify(ms(2026, 11, 26, 15, 0, 0), 2).state, SessionState::Holiday);
        // 感恩节次日 2026-11-27 提前 13:00 收盘（美东 = UTC-5）
        assert_eq!(cal.classify(ms(2026, 11, 27, 12, 0, -5), 2).state, SessionState::Rth);
        assert_eq!(cal.classify(ms(2026, 11, 27, 13, 30, -5), 2).state, SessionState::Post);
    }
    #[test]
    fn dst_handled() {
        let cal = Calendar::nyse_default();
        // 2026-07-01（EDT，UTC-4）13:30 UTC = 09:30 ET 开盘
        assert_eq!(cal.classify(ms(2026, 7, 1, 13, 30, 0), 0).state, SessionState::Rth);
        assert_eq!(cal.classify(ms(2026, 7, 1, 13, 29, 0), 0).state, SessionState::Pre);
    }

    #[test]
    fn continuous_state_behaves_like_regular_hours() {
        let c = SessionInfo::continuous();
        assert!(c.state.is_rth() && c.opens_allowed() && !c.close_only_window && c.mins_since_open.is_none());
        assert_eq!(c.state.threshold_mult(), 1.0);
        assert_eq!(c.state.size_mult(), 1.0);
        // 美股的非正常时段不是 RTH
        assert!(!SessionState::Weekend.is_rth() && !SessionState::Pre.is_rth());
        // 配置 / API 里用的字符串
        assert_eq!(SessionKind::parse("nyse"), Some(SessionKind::Nyse));
        assert_eq!(SessionKind::parse("24x7"), Some(SessionKind::Continuous));
        assert_eq!(SessionKind::parse("crypto"), None);
        assert_eq!(serde_json::to_string(&SessionKind::Continuous).unwrap(), "\"24x7\"");
        assert_eq!(serde_json::from_str::<SessionKind>("\"nyse\"").unwrap(), SessionKind::Nyse);
        assert_eq!(SessionKind::default(), SessionKind::Nyse);
    }

    #[test]
    fn the_calendar_warns_90_days_before_it_runs_out_and_again_once_it_has() {
        let cal = Calendar::nyse_default();
        let c = |y, m, d| cal.coverage(ms(y, m, d, 15, 0, 0));
        assert_eq!(c(2026, 11, 10).state, CoverageState::Ok);
        assert!(c(2026, 11, 10).warning().is_none());
        // 2027-12-31 之前 90 天 = 2027-10-02
        assert_eq!(c(2027, 10, 1).state, CoverageState::Ok);
        let near = c(2027, 10, 2);
        assert_eq!((near.state, near.days_left, near.through_year), (CoverageState::Expiring, Some(90), Some(2027)));
        assert!(near.warning().unwrap().contains("2027") && near.warning().unwrap().contains("90 天"));
        assert_eq!(c(2027, 12, 31).state, CoverageState::Expiring);
        let gone = c(2028, 1, 3);
        assert_eq!((gone.state, gone.days_left), (CoverageState::Expired, Some(-3)));
        assert!(gone.warning().unwrap().contains("已经过期"));
        // 运维追加到 2028 年之后恢复正常；自定义日历不设限
        let ext = Calendar::nyse_default().extended(2028, [], []);
        assert_eq!(ext.coverage(ms(2028, 1, 3, 15, 0, 0)).state, CoverageState::Ok);
        assert_eq!(Calendar::new([], []).coverage(ms(2040, 1, 1, 15, 0, 0)).state, CoverageState::Unlimited);
    }

    #[test]
    fn calendar_fails_closed_outside_the_covered_years() {
        // 2028-03-01（周三）15:00 UTC = 10:00 美东：本来是正常交易时段
        let wed_2028 = ms(2028, 3, 1, 15, 0, 0);
        let cal = Calendar::nyse_default();
        assert!(!cal.covers_year(2028));
        assert_eq!(cal.classify(wed_2028, 2).state, SessionState::Holiday, "休市表没覆盖的年份必须当作休市，不能静默照常开仓");
        assert!(!cal.classify(wed_2028, 2).opens_allowed());
        // 周末始终是周末（不依赖休市表）
        assert_eq!(cal.classify(ms(2028, 3, 4, 15, 0, 0), 2).state, SessionState::Weekend);
        // 运维核对完 2028 年的休市日并在配置里追加后，恢复正常
        let d = |m, day| NaiveDate::from_ymd_opt(2028, m, day).unwrap();
        let cal = Calendar::nyse_default().extended(2028, [d(1, 17)], []);
        assert!(cal.covers_year(2028));
        assert_eq!(cal.classify(wed_2028, 2).state, SessionState::Rth);
        assert_eq!(cal.classify(ms(2028, 1, 17, 15, 0, 0), 2).state, SessionState::Holiday);
        // 自定义日历（测试用）不设年份限制
        assert_eq!(Calendar::new([], []).classify(ms(2031, 6, 4, 15, 0, 0), 2).state, SessionState::Rth);
    }
}
