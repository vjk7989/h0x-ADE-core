//! Dates and clock times from Unix seconds, and the offset of the local time zone.

/// A moment broken into calendar and clock fields, proleptic Gregorian.
#[derive(Clone, Copy, Debug, Default)]
pub struct DateTime {
    pub year: i64,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// Days since Sunday.
    pub weekday: u8,
}

impl DateTime {
    /// The year with four digits, with a sign outside 0 to 9999.
    pub fn year_text(&self) -> String {
        if (0..=9999).contains(&self.year) {
            format!("{:04}", self.year)
        } else {
            format!("{:+05}", self.year)
        }
    }

    pub fn iso8601(&self) -> String {
        format!(
            "{}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year_text(),
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second
        )
    }
}

/// `None` outside the years -262143 to 262142.
pub fn utc(unix: i64) -> Option<DateTime> {
    let days = unix.div_euclid(86_400);
    let seconds = unix.rem_euclid(86_400);
    // Count from 1 March of year 0, so that a leap day ends its year
    let since_march = days + 719_468;
    let era = since_march.div_euclid(146_097);
    let day_of_era = since_march.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_after_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months_after_march + 2) / 5 + 1;
    let month = (months_after_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (-262_143..=262_142).contains(&year).then(|| DateTime {
        year,
        month: month as u8,
        day: day as u8,
        hour: (seconds / 3600) as u8,
        minute: (seconds / 60 % 60) as u8,
        second: (seconds % 60) as u8,
        weekday: (days + 4).rem_euclid(7) as u8,
    })
}

/// Like [`utc`], with the time now for a moment out of range.
pub fn utc_or_now(unix: i64) -> DateTime {
    utc(unix).or_else(|| utc(now())).unwrap_or_default()
}

/// Seconds since 1970 by the system clock.
pub fn now() -> i64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |since| since.as_secs() as i64)
}

/// Seconds the local time zone is ahead of UTC at `unix`, or 0 if the system cannot tell.
#[cfg(unix)]
pub fn local_offset(unix: i64) -> i64 {
    use nix::libc;

    let Some(time) = libc::time_t::try_from(unix).ok() else {
        return 0;
    };
    // SAFETY: `tm` holds only integers and a pointer, for which zero bytes are valid
    #[allow(unsafe_code)]
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the whole call
    #[allow(unsafe_code)]
    let result = unsafe { libc::localtime_r(&time, &mut local) };
    if result.is_null() {
        return 0;
    }
    local.tm_gmtoff as i64
}

/// Seconds the local time zone is ahead of UTC at `unix`, or 0 if the system cannot tell.
#[cfg(windows)]
pub fn local_offset(unix: i64) -> i64 {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
    };

    fn seconds(time: &SYSTEMTIME) -> Option<i64> {
        let mut ticks = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: both pointers are valid for the whole call
        #[allow(unsafe_code)]
        let done = unsafe { SystemTimeToFileTime(time, &mut ticks) };
        let ticks = u64::from(ticks.dwHighDateTime) << 32 | u64::from(ticks.dwLowDateTime);
        (done != 0).then_some((ticks / 10_000_000) as i64)
    }

    let Some(fields) = utc(unix) else {
        return 0;
    };
    let Ok(year) = u16::try_from(fields.year) else {
        return 0;
    };
    let universal = SYSTEMTIME {
        wYear: year,
        wMonth: fields.month.into(),
        wDayOfWeek: fields.weekday.into(),
        wDay: fields.day.into(),
        wHour: fields.hour.into(),
        wMinute: fields.minute.into(),
        wSecond: fields.second.into(),
        wMilliseconds: 0,
    };
    let mut local = universal;
    // SAFETY: the pointers are valid for the call; a null zone means the current one
    #[allow(unsafe_code)]
    let done =
        unsafe { SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &universal, &mut local) };
    match (seconds(&local), seconds(&universal)) {
        (Some(local), Some(universal)) if done != 0 => local - universal,
        _ => 0,
    }
}
