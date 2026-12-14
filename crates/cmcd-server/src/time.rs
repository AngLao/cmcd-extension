//! 云盘时间戳（`2026-12-05T23:26:16.824+08:00`）→ HTTP 需要的两种格式。
#![allow(unsafe_code)] // 读本地时区要走 GetLocalTime
//! 只依赖标准库：用 Howard Hinnant 的 civil-days 算法在公历与纪元秒之间换算。

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + i64::from(month <= 2)) as i32;
    (year, month, day)
}

fn weekday(days: i64) -> &'static str {
    WEEKDAYS[(days + 4).rem_euclid(7) as usize]
}

fn parse_two(bytes: &[u8], at: usize) -> Option<u32> {
    let text = std::str::from_utf8(bytes.get(at..at + 2)?).ok()?;
    text.parse().ok()
}

/// 解析云盘的 ISO 时间；时区偏移会折算成 UTC。
pub fn parse_iso(input: &str) -> Option<UtcDateTime> {
    let bytes = input.trim().as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year: i32 = std::str::from_utf8(bytes.get(0..4)?).ok()?.parse().ok()?;
    let month = parse_two(bytes, 5)?;
    let day = parse_two(bytes, 8)?;
    let hour = parse_two(bytes, 11)?;
    let minute = parse_two(bytes, 14)?;
    let second = parse_two(bytes, 17)?;

    // 偏移：Z / +08:00 / -05:30 / 缺省按 UTC
    let mut offset_seconds: i64 = 0;
    if let Some(&sign) = bytes.get(19) {
        if sign == b'+' || sign == b'-' {
            let oh = i64::from(parse_two(bytes, 20)?);
            let om = i64::from(parse_two(bytes, 23).unwrap_or(0));
            let magnitude = oh * 3600 + om * 60;
            offset_seconds = if sign == b'-' { -magnitude } else { magnitude };
        }
    }

    let days = days_from_civil(year, month, day);
    let epoch = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    let utc = epoch - offset_seconds;
    let utc_days = utc.div_euclid(86_400);
    let rem = utc.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(utc_days);

    Some(UtcDateTime {
        year,
        month,
        day,
        hour: (rem / 3600) as u32,
        minute: (rem % 3600 / 60) as u32,
        second: (rem % 60) as u32,
    })
}

/// `Last-Modified` / `getlastmodified` 需要 RFC 1123 格式；解析失败时返回空串。
pub fn rfc1123(input: &str) -> String {
    if input.trim().eq_ignore_ascii_case("now") {
        return rfc1123_of_epoch(now_epoch());
    }
    let Some(dt) = parse_iso(input) else {
        return String::new();
    };
    let days = days_from_civil(dt.year, dt.month, dt.day);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        weekday(days),
        dt.day,
        MONTHS[(dt.month as usize).clamp(1, 12) - 1],
        dt.year,
        dt.hour,
        dt.minute,
        dt.second
    )
}

fn rfc1123_of_epoch(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        weekday(days),
        day,
        MONTHS[(month as usize).clamp(1, 12) - 1],
        year,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `creationdate` 需要 `2026-12-05T15:26:16Z` 形式。
pub fn iso_utc(input: &str) -> String {
    let Some(dt) = parse_iso(input) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

/// 本地时间。日志和日志文件名都用它，才能和用户在资源管理器里看到的时间对上。
#[derive(Debug, Clone, Copy)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

impl std::fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }
}

impl LocalDateTime {
    /// `20261213` —— 日志文件名用。
    pub fn date_compact(self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }
}

#[cfg(windows)]
pub fn now_local() -> LocalDateTime {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut st = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: GetLocalTime 只写这一个结构体，不持有任何引用。
    unsafe { GetLocalTime(&mut st) };
    LocalDateTime {
        year: i32::from(st.wYear),
        month: u32::from(st.wMonth),
        day: u32::from(st.wDay),
        hour: u32::from(st.wHour),
        minute: u32::from(st.wMinute),
        second: u32::from(st.wSecond),
        millis: u32::from(st.wMilliseconds),
    }
}

#[cfg(not(windows))]
pub fn now_local() -> LocalDateTime {
    // 没有本地时区信息时退回 UTC，至少时间顺序是对的。
    let epoch = now_epoch();
    let days = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    LocalDateTime {
        year,
        month,
        day,
        hour: (rem / 3600) as u32,
        minute: (rem % 3600 / 60) as u32,
        second: (rem % 60) as u32,
        millis: 0,
    }
}

pub fn now_iso_utc() -> String {
    let epoch = now_epoch();
    let days = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}
