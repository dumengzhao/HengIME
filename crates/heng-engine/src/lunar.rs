//! 纯 Rust 中国农历与二十四节气转换（1900–2100，依据 GB/T 33661-2017 / 香港天文台数据）。
//!
//! 完全替代雾凇 `lua/lunar.lua` + 705 KB `lua/lunar.db`，仅占 804 字节静态表、零外部依赖：
//! - 输入 `lunar`：输出今日农历（如 `丙午马年十一月二十`，注释含星期与当日节气）
//! - 输入 `NYYYYMMDD`（如 `N20260217`）：输出指定公历日期对应的农历信息（如 `丙午马年正月初一`）

/// 1900–2100 共 201 年农历压缩编码（按 GB/T 33661-2017 / 香港天文台修订版）：
/// - bits `0..4` ：闰月月份（0 = 无闰月，1..=12 = 闰第 m 月）
/// - bits `4..16`：`(info >> (16 - m)) & 1` 表示第 `m`（1..=12）个月为大月(30天)还是小月(29天)
/// - bit  `16`   ：闰月为大月(30天)还是小月(29天)
///
/// 基准日：公历 1900-01-31 = 农历 1900 年正月初一（庚子鼠年）。
#[rustfmt::skip]
const LUNAR_INFO: [u32; 201] = [
    0x04bd8, 0x04ae0, 0x0a570, 0x054d5, 0x0d260, 0x0d950, 0x16554, 0x056a0, 0x09ad0, 0x055d2, // 1900-1909
    0x04ae0, 0x0a5b6, 0x0a4d0, 0x0d250, 0x1d255, 0x0b540, 0x0d6a0, 0x0ada2, 0x095b0, 0x14977, // 1910-1919
    0x04970, 0x0a4b0, 0x0b4b5, 0x06a50, 0x06d40, 0x1ab54, 0x02b60, 0x09570, 0x052f2, 0x04970, // 1920-1929
    0x06566, 0x0d4a0, 0x0ea50, 0x16a95, 0x05ad0, 0x02b60, 0x186e3, 0x092e0, 0x1c8d7, 0x0c950, // 1930-1939
    0x0d4a0, 0x1d8a6, 0x0b550, 0x056a0, 0x1a5b4, 0x025d0, 0x092d0, 0x0d2b2, 0x0a950, 0x0b557, // 1940-1949
    0x06ca0, 0x0b550, 0x15355, 0x04da0, 0x0a5b0, 0x14573, 0x052b0, 0x0a9a8, 0x0e950, 0x06aa0, // 1950-1959
    0x0aea6, 0x0ab50, 0x04b60, 0x0aae4, 0x0a570, 0x05260, 0x0f263, 0x0d950, 0x05b57, 0x056a0, // 1960-1969
    0x096d0, 0x04dd5, 0x04ad0, 0x0a4d0, 0x0d4d4, 0x0d250, 0x0d558, 0x0b540, 0x0b6a0, 0x195a6, // 1970-1979
    0x095b0, 0x049b0, 0x0a974, 0x0a4b0, 0x0b27a, 0x06a50, 0x06d40, 0x0af46, 0x0ab60, 0x09570, // 1980-1989
    0x04af5, 0x04970, 0x064b0, 0x074a3, 0x0ea50, 0x06b58, 0x05ac0, 0x0ab60, 0x096d5, 0x092e0, // 1990-1999
    0x0c960, 0x0d954, 0x0d4a0, 0x0da50, 0x07552, 0x056a0, 0x0abb7, 0x025d0, 0x092d0, 0x0cab5, // 2000-2009
    0x0a950, 0x0b4a0, 0x0baa4, 0x0ad50, 0x055d9, 0x04ba0, 0x0a5b0, 0x15176, 0x052b0, 0x0a930, // 2010-2019
    0x07954, 0x06aa0, 0x0ad50, 0x05b52, 0x04b60, 0x0a6e6, 0x0a4e0, 0x0d260, 0x0ea65, 0x0d530, // 2020-2029
    0x05aa0, 0x076a3, 0x096d0, 0x04afb, 0x04ad0, 0x0a4d0, 0x1d0b6, 0x0d250, 0x0d520, 0x0dd45, // 2030-2039
    0x0b5a0, 0x056d0, 0x055b2, 0x049b0, 0x0a577, 0x0a4b0, 0x0aa50, 0x1b255, 0x06d20, 0x0ada0, // 2040-2049
    0x14b63, 0x09370, 0x049f8, 0x04970, 0x064b0, 0x168a6, 0x0ea50, 0x06b20, 0x1a6c4, 0x0aae0, // 2050-2059
    0x092e0, 0x0d2e3, 0x0c960, 0x0d557, 0x0d4a0, 0x0da50, 0x05d55, 0x056a0, 0x0a6d0, 0x055d4, // 2060-2069
    0x052d0, 0x0a9b8, 0x0a950, 0x0b4a0, 0x0b6a6, 0x0ad50, 0x055a0, 0x0aba4, 0x0a5b0, 0x052b0, // 2070-2079
    0x0b273, 0x06930, 0x07337, 0x06aa0, 0x0ad50, 0x14b55, 0x04b60, 0x0a570, 0x054e4, 0x0d160, // 2080-2089
    0x0e968, 0x0d520, 0x0daa0, 0x16aa6, 0x056d0, 0x04ae0, 0x0a9d4, 0x0a2d0, 0x0d150, 0x0f252, // 2090-2099
    0x0d520,                                                                                   // 2100
];

const STEMS: [&str; 10] = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛", "壬", "癸"];
const BRANCHES: [&str; 12] = ["子", "丑", "寅", "卯", "辰", "巳", "午", "未", "申", "酉", "戌", "亥"];
const ZODIACS: [&str; 12] = ["鼠", "牛", "虎", "兔", "龙", "蛇", "马", "羊", "猴", "鸡", "狗", "猪"];
const MONTH_NAMES: [&str; 12] = [
    "正月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "十一月",
    "腊月",
];
const DAY_NAMES: [&str; 30] = [
    "初一", "初二", "初三", "初四", "初五", "初六", "初七", "初八", "初九", "初十",
    "十一", "十二", "十三", "十四", "十五", "十六", "十七", "十八", "十九", "二十",
    "二十一", "二十二", "二十三", "二十四", "二十五", "二十六", "二十七", "二十八", "二十九", "三十",
];
const WEEKDAYS: [&str; 7] = [
    "星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六",
];

const SOLAR_TERMS: [&str; 24] = [
    "小寒", "大寒", "立春", "雨水", "惊蛰", "春分",
    "清明", "谷雨", "立夏", "小满", "芒种", "夏至",
    "小暑", "大暑", "立秋", "处暑", "白露", "秋分",
    "寒露", "霜降", "立冬", "小雪", "大雪", "冬至",
];

/// 二十四节气自 1900-01-06 02:05 (UTC+8) 起的累积分钟偏移（寿星天文历常用高精度近似，覆盖 1900–2100）。
const SOLAR_TERM_INFO: [i64; 24] = [
    0, 21208, 42467, 63836, 85337, 107014,
    128867, 150921, 173149, 195551, 218072, 240693,
    263343, 285989, 308563, 331033, 353350, 375494,
    397447, 419210, 440795, 462224, 483532, 504758,
];

/// 转换后的农历日期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LunarDate {
    pub lunar_year: i32,
    pub lunar_month: u32, // 1..=12
    pub lunar_day: u32,   // 1..=30
    pub is_leap: bool,
    pub weekday: u32, // 0=日..6=六
    pub solar_term: Option<&'static str>,
}

impl LunarDate {
    /// 干支纪年（如 `"丙午"`）。
    pub fn ganzhi_year(&self) -> String {
        let idx = (self.lunar_year - 4).rem_euclid(60) as usize;
        format!("{}{}", STEMS[idx % 10], BRANCHES[idx % 12])
    }

    /// 生肖（如 `"马"`）。
    pub fn zodiac(&self) -> &'static str {
        let idx = (self.lunar_year - 4).rem_euclid(12) as usize;
        ZODIACS[idx]
    }

    /// 俗称农历月（如 `"正月"`、`"闰六月"`、`"十一月"`、`"腊月"`）。
    pub fn month_str(&self) -> String {
        let base = MONTH_NAMES[(self.lunar_month.saturating_sub(1) as usize).min(11)];
        if self.is_leap {
            format!("闰{base}")
        } else {
            base.to_string()
        }
    }

    /// 农历日（如 `"初一"`、`"二十"`、`"三十"`）。
    pub fn day_str(&self) -> &'static str {
        DAY_NAMES[(self.lunar_day.saturating_sub(1) as usize).min(29)]
    }

    /// 标准格式（严格对齐 `rime_ice` `lunar.lua` 默认模板 `{干支年}{生肖}年{俗称农历月}{农历日}`）。
    pub fn format_default(&self) -> String {
        format!(
            "{}{}年{}{}",
            self.ganzhi_year(),
            self.zodiac(),
            self.month_str(),
            self.day_str()
        )
    }

    /// 注释（星期 + 可选节气，如 `"星期一"` 或 `"星期二 立春"`）。
    pub fn format_comment(&self) -> String {
        let w = WEEKDAYS[(self.weekday as usize) % 7];
        match self.solar_term {
            Some(term) => format!("{w} {term}"),
            None => w.to_string(),
        }
    }
}

#[inline]
fn leap_month(year: i32) -> u32 {
    LUNAR_INFO[(year - 1900) as usize] & 0xf
}

#[inline]
fn leap_days(year: i32) -> i32 {
    if leap_month(year) != 0 {
        if (LUNAR_INFO[(year - 1900) as usize] & 0x10000) != 0 {
            30
        } else {
            29
        }
    } else {
        0
    }
}

#[inline]
fn month_days(year: i32, month: u32) -> i32 {
    if (LUNAR_INFO[(year - 1900) as usize] & (0x10000 >> month)) != 0 {
        30
    } else {
        29
    }
}

fn lunar_year_days(year: i32) -> i32 {
    let mut sum = 348;
    let info = LUNAR_INFO[(year - 1900) as usize];
    let mut mask = 0x8000u32;
    while mask > 0x8 {
        if (info & mask) != 0 {
            sum += 1;
        }
        mask >>= 1;
    }
    sum + leap_days(year)
}

fn is_gregorian_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_gregorian_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_gregorian_leap(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant 公历日期转自 1970-01-01 起的整数天数（支持全范围公历）。
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// 公历日期转农历与节气（支持 1900-01-31 至 2100-12-31）。
pub fn gregorian_to_lunar(year: i32, month: u32, day: u32) -> Option<LunarDate> {
    if !(1900..=2100).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_d = days_in_gregorian_month(year, month);
    if day < 1 || day > max_d {
        return None;
    }

    // 基准日：1900-01-31 = 农历 1900 年正月初一
    let base_days = days_from_civil(1900, 1, 31);
    let target_days = days_from_civil(year, month, day);
    let mut offset = (target_days - base_days) as i32;
    if offset < 0 {
        return None;
    }

    // 星期：1970-01-01 是星期四 (4)
    let weekday = (target_days + 4).rem_euclid(7) as u32;

    let mut lunar_year = 1900i32;
    while lunar_year <= 2100 {
        let ydays = lunar_year_days(lunar_year);
        if offset < ydays {
            break;
        }
        offset -= ydays;
        lunar_year += 1;
    }
    if lunar_year > 2100 {
        return None;
    }

    let leap = leap_month(lunar_year);
    let mut is_leap = false;
    let mut lunar_month = 1u32;
    while lunar_month <= 12 {
        let mdays = if is_leap {
            leap_days(lunar_year)
        } else {
            month_days(lunar_year, lunar_month)
        };
        if offset < mdays {
            break;
        }
        offset -= mdays;
        if leap != 0 && lunar_month == leap && !is_leap {
            is_leap = true;
        } else {
            if is_leap {
                is_leap = false;
            }
            lunar_month += 1;
        }
    }

    let lunar_day = (offset + 1) as u32;
    let solar_term = solar_term_on(year, month, day);

    Some(LunarDate {
        lunar_year,
        lunar_month,
        lunar_day,
        is_leap,
        weekday,
        solar_term,
    })
}

/// 检查公历 `(year, month, day)` 是否恰好落在一个节气日（北京时间 UTC+8）。
fn solar_term_on(year: i32, month: u32, day: u32) -> Option<&'static str> {
    // 每年每月对应两个节气：month 1 -> 0,1；month 2 -> 2,3 ...
    let idx0 = ((month - 1) * 2) as usize;
    // 1900-01-06 02:05 UTC+8 相对 1970-01-01 00:00 UTC 的毫秒数 = -2208549300000ms
    // 按回归年 31556925974.7 ms 计算节气时刻，加上 UTC+8 偏移后取公历日
    const BASE_MS_UTC8: f64 = -2_208_549_300_000.0 + 8.0 * 3_600_000.0;
    const TROPICAL_YEAR_MS: f64 = 31_556_925_974.7;

    let target_day_num = days_from_civil(year, month, day);
    for idx in [idx0, idx0 + 1] {
        let ms = BASE_MS_UTC8
            + TROPICAL_YEAR_MS * ((year - 1900) as f64)
            + (SOLAR_TERM_INFO[idx] as f64) * 60_000.0;
        let term_day_num = (ms / 86_400_000.0).floor() as i64;
        if term_day_num == target_day_num {
            return Some(SOLAR_TERMS[idx]);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_gregorian_dates_match_hko_lunar_calendar() {
        // 2024 春节：2024-02-10 = 甲辰龙年正月初一 (星期六)
        let d1 = gregorian_to_lunar(2024, 2, 10).unwrap();
        assert_eq!(d1.format_default(), "甲辰龙年正月初一");
        assert_eq!(d1.format_comment(), "星期六");

        // 2026 春节：2026-02-17 = 丙午马年正月初一 (星期二)
        let d2 = gregorian_to_lunar(2026, 2, 17).unwrap();
        assert_eq!(d2.format_default(), "丙午马年正月初一");
        assert_eq!(d2.format_comment(), "星期二");

        // 2026-12-28 = 丙午马年十一月二十 (星期一)
        let d3 = gregorian_to_lunar(2026, 12, 28).unwrap();
        assert_eq!(d3.format_default(), "丙午马年十一月二十");
        assert_eq!(d3.format_comment(), "星期一");

        // 2025 闰六月：2025-07-25 = 乙巳蛇年闰六月初一
        let d4 = gregorian_to_lunar(2025, 7, 25).unwrap();
        assert_eq!(d4.format_default(), "乙巳蛇年闰六月初一");
        assert!(d4.is_leap);

        // 2026 清明：2026-04-05 应命中清明节气
        let d5 = gregorian_to_lunar(2026, 4, 5).unwrap();
        assert_eq!(d5.solar_term, Some("清明"));

        // 1900 基准日：1900-01-31 = 庚子鼠年正月初一
        let d0 = gregorian_to_lunar(1900, 1, 31).unwrap();
        assert_eq!(d0.format_default(), "庚子鼠年正月初一");
    }
}
