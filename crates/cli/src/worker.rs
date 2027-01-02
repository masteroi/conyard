//! `conyard worker NAME`: the switch, end date and budget of one approved worker.

use conyard_engine::{
    limits::{Limits, stamp},
    queue::Queue,
    settings,
};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const DAY: i64 = 86_400;

/// Shows one approved worker, and changes what the user sets on it.
pub fn run(
    name: &str,
    off: Option<&str>,
    on: bool,
    until: Option<&str>,
    requests: Option<u64>,
    tokens: Option<u64>,
    clear: bool,
) -> Result<bool, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let conyard_home = settings::conyard_home(Path::new(&home));
    let settings = settings::Settings::load(&conyard_home)?;
    if !settings.workers.iter().any(|w| w.name == name) {
        return Err(format!("{name} is not an approved worker of the settings"));
    }
    let mut queue = Queue::open(&conyard_home)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    if clear {
        queue.clear_off(name)?;
        queue.clear_ends_at(name)?;
        queue.clear_rest(name)?;
        queue.clear_budget_requests(name)?;
        queue.clear_budget_tokens(name)?;
    } else {
        // Check every value before writing anything, so a refusal changes nothing.
        let ends_at = until.map(parse_until).transpose()?;
        for budget in [requests, tokens].into_iter().flatten() {
            if budget < 1 {
                return Err("a budget must be at least one".into());
            }
        }
        if let Some(why) = off {
            queue.set_off(name, why)?;
        }
        if on {
            queue.clear_off(name)?;
            queue.clear_rest(name)?;
        }
        if let Some(at) = ends_at {
            queue.set_ends_at(name, at)?;
        }
        if let Some(n) = requests {
            queue.set_budget_requests(name, n)?;
        }
        if let Some(n) = tokens {
            queue.set_budget_tokens(name, n)?;
        }
    }
    let woken = if on || clear { queue.wake(name)? } else { 0 };
    for line in lines(name, &queue.limits(name)?, now) {
        println!("{line}");
    }
    if woken == 1 {
        println!("1 waiting task can start now.");
    } else if woken > 1 {
        println!("{woken} waiting tasks can start now.");
    }
    Ok(true)
}

/// The lines to print for one worker. Pure: no clock or database.
fn lines(name: &str, limits: &Limits, now: i64) -> Vec<String> {
    let switch = match &limits.off_why {
        None => "on".to_string(),
        Some(why) if why.is_empty() => "off".to_string(),
        Some(why) => format!("off ({why})"),
    };
    let end = limits.ends_at.map_or_else(|| "none".into(), end_date);
    let mut out = vec![
        format!("{name}: {switch}"),
        format!("  end date: {end}"),
        format!("  requests: {}", budget(limits.budget_requests)),
        format!("  tokens: {}", budget(limits.budget_tokens)),
    ];
    if let Some(until) = limits.rests_until
        && now < until
    {
        out.push(format!("  rests until: {}", stamp(until)));
    }
    out
}

fn budget(value: Option<u64>) -> String {
    value.map_or_else(|| "none".into(), |n| n.to_string())
}

/// The last second (UTC) of `YYYY-MM-DD`, refusing a wrong or past date.
fn parse_until(text: &str) -> Result<i64, String> {
    let (y, m, d) = parse_date(text)?;
    let day = days(y, m, d);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64;
    if day < now.div_euclid(DAY) {
        return Err(format!("{text} is in the past"));
    }
    Ok((day + 1) * DAY - 1)
}

/// A strict `YYYY-MM-DD` with a real day of the month.
fn parse_date(text: &str) -> Result<(i64, u32, u32), String> {
    let b = text.as_bytes();
    let digits = [0, 1, 2, 3, 5, 6, 8, 9];
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !digits.iter().all(|&i| b[i].is_ascii_digit())
    {
        return Err(format!("{text} is not a date of the form YYYY-MM-DD"));
    }
    let num = |a, e| {
        std::str::from_utf8(&b[a..e])
            .unwrap()
            .parse::<i64>()
            .unwrap()
    };
    let (y, m, d) = (num(0, 4), num(5, 7), num(8, 10));
    let max = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        _ => return Err(format!("{text} is not a valid date")),
    };
    if !(1..=max).contains(&d) {
        return Err(format!("{text} is not a valid date"));
    }
    Ok((y, m as u32, d as u32))
}

/// Days since 1970-01-01 (Howard Hinnant's civil-from-days inverse, UTC).
fn days(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(m) + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The UTC date of a Unix timestamp, as `YYYY-MM-DD`.
fn end_date(at: i64) -> String {
    let z = at.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", y + i64::from(m <= 2), m, d)
}
