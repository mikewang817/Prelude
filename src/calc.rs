//! Arithmetic, date arithmetic, base literals, and instant utilities.
//!
//! Zero external crates, zero subprocesses: recursive-descent math parser,
//! direct `localtime_r` for timezone offset, and `/dev/urandom` for UUID v4.

/// Evaluate an arithmetic query. `None` if it isn't one.
pub fn calc(query: &str) -> Option<String> {
    let raw = query.trim();
    if raw.len() < 3 {
        return None;
    }

    // Hex / binary / octal integer literal: `0xff`, `0b101010`, `0o755`.
    if let Some(val) = parse_radix_literal(raw) {
        return Some(fmt_num(val as f64));
    }

    // Natural percentage phrase: `15% of 240`.
    let low = raw.to_ascii_lowercase();
    if let Some((pct_part, rest)) = low.split_once("% of ") {
        let pct: f64 = pct_part.trim().replace(',', "").parse().ok()?;
        let base: f64 = rest.trim().replace(',', "").parse().ok()?;
        return Some(fmt_num(base * (pct / 100.0)));
    }

    // Space-separated currency/number sums (Raycast v2.16): `$39.42 $2,035.24`, `12.5 8.5 4`.
    if let Some(sum_str) = sum_space_separated(raw) {
        return Some(sum_str);
    }

    let normalized = normalize_expr(raw)?;
    let has_op = normalized.contains(['+', '-', '*', '/', '%', '^'])
        || normalized.contains('(');
    if !has_op {
        return None;
    }

    let mut p = Parser { b: normalized.as_bytes(), i: 0 };
    let v = p.expr()?;
    p.ws();
    if p.i != p.b.len() || !v.is_finite() {
        return None;
    }
    Some(fmt_num(v))
}

/// Parse `0xff`, `0b1010`, `0o755` into an integer.
pub fn parse_radix_literal(raw: &str) -> Option<i64> {
    let s = raw.trim().replace('_', "");
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.as_str()),
    };
    let (radix, digits) = if let Some(d) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        (16, d)
    } else if let Some(d) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
        (2, d)
    } else if let Some(d) = body.strip_prefix("0o").or_else(|| body.strip_prefix("0O")) {
        (8, d)
    } else {
        return None;
    };
    if digits.is_empty() {
        return None;
    }
    let v = i64::from_str_radix(digits, radix).ok()?;
    Some(if neg { -v } else { v })
}

/// Normalize Unicode/fullwidth math punctuation, `**` → `^`, and remove
/// thousands commas inside numbers while rejecting non-math text quickly.
fn normalize_expr(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '×' | '＊' => out.push('*'),
            '÷' | '／' => out.push('/'),
            '＋' => out.push('+'),
            '－' | '−' => out.push('-'),
            '（' => out.push('('),
            '）' => out.push(')'),
            ',' => {
                // Only strip commas that sit between digits (e.g. `1,200 * 3`).
                let prev_digit = out.bytes().last().is_some_and(|b| b.is_ascii_digit());
                let next_digit = chars.peek().is_some_and(|ch| ch.is_ascii_digit());
                if !prev_digit || !next_digit {
                    return None;
                }
            }
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push('^');
            }
            c if c.is_ascii_alphanumeric() || " .+-*/%^()".contains(c) => {
                out.push(c.to_ascii_lowercase());
            }
            _ => return None,
        }
    }
    Some(out)
}

pub fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 {
        group(&format!("{}", v.round() as i64))
    } else {
        let s = format!("{v:.6}");
        let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        match s.split_once('.') {
            Some((a, b)) => format!("{}.{}", group(a), b),
            None => group(&s),
        }
    }
}

/// Thousands separators, matching the Python formatting.
fn group(n: &str) -> String {
    let (sign, digits) = match n.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", n),
    };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{sign}{out}")
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i] == b' ' {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.b.get(self.i).copied()
    }
    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        while let Some(op) = self.peek() {
            if op != b'+' && op != b'-' {
                break;
            }
            self.i += 1;
            let (r, is_pct) = self.term_with_pct()?;
            let rhs = if is_pct { v * r } else { r };
            v = if op == b'+' { v + rhs } else { v - rhs };
        }
        Some(v)
    }
    fn term(&mut self) -> Option<f64> {
        Some(self.term_with_pct()?.0)
    }
    fn term_with_pct(&mut self) -> Option<(f64, bool)> {
        let (mut v, mut is_pct) = self.power_with_pct()?;
        while let Some(op) = self.peek() {
            if !matches!(op, b'*' | b'/' | b'%') {
                break;
            }
            self.i += 1;
            is_pct = false;
            let (r, _) = self.power_with_pct()?;
            v = match op {
                b'*' => v * r,
                b'/' => {
                    if r == 0.0 {
                        return None;
                    }
                    v / r
                }
                _ => {
                    if r == 0.0 {
                        return None;
                    }
                    v % r
                }
            };
        }
        Some((v, is_pct))
    }
    fn power_with_pct(&mut self) -> Option<(f64, bool)> {
        let (base, is_pct) = self.unary_with_pct()?;
        if self.peek() == Some(b'^') {
            self.i += 1;
            let (exp, _) = self.power_with_pct()?;
            return Some((base.powf(exp), false));
        }
        Some((base, is_pct))
    }
    fn unary_with_pct(&mut self) -> Option<(f64, bool)> {
        match self.peek()? {
            b'-' => {
                self.i += 1;
                let (v, pct) = self.unary_with_pct()?;
                Some((-v, pct))
            }
            b'+' => {
                self.i += 1;
                self.unary_with_pct()
            }
            _ => self.atom_with_pct(),
        }
    }
    fn atom_with_pct(&mut self) -> Option<(f64, bool)> {
        let mut val = self.atom()?;
        // Trailing `%` means percentage (`15%` = 0.15) ONLY when it is not
        // followed by a number/paren/identifier (so `10 % 3` stays modulo!).
        let saved = self.i;
        if self.peek() == Some(b'%') {
            let after_pct = self.i + 1;
            let mut look = after_pct;
            while look < self.b.len() && self.b[look] == b' ' {
                look += 1;
            }
            let starts_operand = look < self.b.len()
                && (self.b[look].is_ascii_alphanumeric()
                    || self.b[look] == b'('
                    || self.b[look] == b'.');
            if !starts_operand {
                self.i = after_pct;
                val /= 100.0;
                return Some((val, true));
            }
        }
        self.i = saved;
        Some((val, false))
    }
    fn atom(&mut self) -> Option<f64> {
        let ch = self.peek()?;
        if ch == b'(' {
            self.i += 1;
            let v = self.expr()?;
            if self.peek()? != b')' {
                return None;
            }
            self.i += 1;
            return Some(v);
        }
        if ch.is_ascii_alphabetic() {
            let start = self.i;
            while self.i < self.b.len() && self.b[self.i].is_ascii_alphanumeric() {
                self.i += 1;
            }
            let ident = std::str::from_utf8(&self.b[start..self.i]).ok()?;
            if self.peek() == Some(b'(') {
                self.i += 1;
                let arg = self.expr()?;
                if self.peek()? != b')' {
                    return None;
                }
                self.i += 1;
                return match ident {
                    "sqrt" => (arg >= 0.0).then(|| arg.sqrt()),
                    "abs" => Some(arg.abs()),
                    "round" => Some(arg.round()),
                    "floor" => Some(arg.floor()),
                    "ceil" => Some(arg.ceil()),
                    "log" | "log10" => (arg > 0.0).then(|| arg.log10()),
                    "log2" => (arg > 0.0).then(|| arg.log2()),
                    "ln" => (arg > 0.0).then(|| arg.ln()),
                    "exp" => Some(arg.exp()),
                    "sin" => Some(arg.sin()),
                    "cos" => Some(arg.cos()),
                    "tan" => Some(arg.tan()),
                    _ => None,
                };
            }
            return match ident {
                "pi" => Some(std::f64::consts::PI),
                "e" => Some(std::f64::consts::E),
                _ => None,
            };
        }
        self.ws();
        let start = self.i;
        while self.i < self.b.len() {
            let c = self.b[self.i];
            let exp_sign = (c == b'+' || c == b'-')
                && self.i > start
                && (self.b[self.i - 1] | 32) == b'e';
            if c.is_ascii_digit() || c == b'.' || (c | 32) == b'e' || exp_sign {
                self.i += 1;
            } else {
                break;
            }
        }
        std::str::from_utf8(&self.b[start..self.i]).ok()?.parse().ok()
    }
}

// ─── dates ───────────────────────────────────────────────────────────────
// std has no calendar, and pulling in chrono for one format string would
// cost more startup than the whole feature is worth.

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: isize,
    tm_zone: *const i8,
}

unsafe extern "C" {
    unsafe fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
}

/// Seconds the local zone is ahead of UTC, discovered via `localtime_r` with
/// zero subprocesses (~0.5µs vs ~8ms for `date +%z`).
fn utc_offset() -> i64 {
    use std::sync::OnceLock;
    static OFF: OnceLock<i64> = OnceLock::new();
    *OFF.get_or_init(|| {
        let now = now_secs();
        let mut tm = std::mem::MaybeUninit::<Tm>::zeroed();
        let ptr = unsafe { localtime_r(&now, tm.as_mut_ptr()) };
        if ptr.is_null() {
            0
        } else {
            unsafe { tm.assume_init().tm_gmtoff as i64 }
        }
    })
}

/// Howard Hinnant's civil-from-days algorithm.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn fmt_epoch(epoch: i64, offset: i64) -> String {
    let t = epoch + offset;
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let (y, mo, d) = civil(days);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

pub fn fmt_local(epoch: i64) -> String {
    fmt_epoch(epoch, utc_offset())
}

fn midnight(epoch: i64) -> i64 {
    let t = epoch + utc_offset();
    t - t.rem_euclid(86_400) - utc_offset()
}

/// `now`, `today`, `utc`, `timestamp`, `now + 3 days` / `now + 3d`, or a bare unix timestamp.
pub fn timecalc(query: &str) -> Option<(String, String)> {
    let q = query.trim();

    if (q.len() == 10 || q.len() == 13) && q.bytes().all(|c| c.is_ascii_digit()) {
        let raw: i64 = q.parse().ok()?;
        let secs = if q.len() == 13 { raw / 1000 } else { raw };
        return Some((fmt_local(secs), format!("timestamp {raw} · local time")));
    }

    let low = q.to_ascii_lowercase();
    match low.as_str() {
        "now" => {
            let secs = now_secs();
            return Some((fmt_local(secs), format!("local time · unix {secs}")));
        }
        "today" => {
            let secs = now_secs();
            let date = fmt_local(secs);
            let day = date.split_whitespace().next().unwrap_or(&date).to_string();
            return Some((day, "today · local date".into()));
        }
        "utc" => {
            let secs = now_secs();
            return Some((format!("{} UTC", fmt_epoch(secs, 0)), format!("UTC · unix {secs}")));
        }
        "timestamp" | "epoch" | "unix" => {
            let secs = now_secs();
            return Some((secs.to_string(), format!("unix timestamp · {}", fmt_local(secs))));
        }
        "tomorrow" | "tom" => {
            let secs = midnight(now_secs()) + 86_400;
            let date = fmt_local(secs);
            let day = date.split_whitespace().next().unwrap_or(&date).to_string();
            return Some((day, "tomorrow · local date".into()));
        }
        "yesterday" => {
            let secs = midnight(now_secs()) - 86_400;
            let date = fmt_local(secs);
            let day = date.split_whitespace().next().unwrap_or(&date).to_string();
            return Some((day, "yesterday · local date".into()));
        }
        _ => {}
    }

    // Natural relative offset: `in 45m`, `in 3 days`, `in 2h`
    if let Some(rest) = low.strip_prefix("in ") {
        if let Some(hit) = parse_offset_from(now_secs(), 1, rest.trim(), "in") {
            return Some(hit);
        }
    }

    // Weekday or relative day with optional time: `wed 5pm`, `tom 7am`, `next monday`, `fri 14:30`
    if let Some(hit) = parse_natural_day_time(&low) {
        return Some(hit);
    }

    let mut parts = low.split_whitespace();
    let base_word = parts.next()?;
    if base_word != "now" && base_word != "today" {
        return None;
    }
    let op = parts.next()?;
    let sign: i64 = match op {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let rest = parts.next()?;
    let (n, unit_raw): (i64, &str) = match parts.next() {
        Some(u) => {
            if parts.next().is_some() {
                return None;
            }
            (rest.parse().ok()?, u)
        }
        None => {
            // Shorthand glued form: `now + 3d`, `now - 2h`, `today + 1w`.
            let split = rest.find(|c: char| !c.is_ascii_digit())?;
            let (digits, u) = rest.split_at(split);
            (digits.parse().ok()?, u)
        }
    };
    let unit = unit_raw.trim_end_matches('s');
    let (mult, label): (i64, &str) = match unit {
        "second" | "sec" | "s" | "" if unit_raw == "s" => (1, "second"),
        "second" | "sec" => (1, "second"),
        "minute" | "min" | "m" => (60, "minute"),
        "hour" | "hr" | "h" => (3600, "hour"),
        "day" | "d" => (86_400, "day"),
        "week" | "wk" | "w" => (604_800, "week"),
        "month" | "mo" => (2_592_000, "month"),
        "year" | "yr" | "y" => (31_536_000, "year"),
        _ => return None,
    };
    let base = if base_word == "today" { midnight(now_secs()) } else { now_secs() };
    let plural = if n == 1 { "" } else { "s" };
    Some((
        fmt_local(base + sign * n * mult),
        format!("{base_word} {op} {n} {label}{plural}"),
    ))
}

/// Generate a fresh RFC 4122 random UUID v4 directly from `/dev/urandom`.
pub fn uuid_v4() -> Option<String> {
    use std::io::Read;
    let mut b = [0u8; 16];
    let mut f = std::fs::File::open("/dev/urandom").ok()?;
    f.read_exact(&mut b).ok()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

/// Space-separated currency/number sums like `$39.42 $2,035.24` or `12.5 8.5 4`.
fn sum_space_separated(raw: &str) -> Option<String> {
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    let mut currency: Option<char> = None;
    let mut total = 0.0f64;
    for tok in &tokens {
        let mut chars = tok.chars();
        let first = chars.next()?;
        let (sym, num_str) = if matches!(first, '$' | '€' | '£' | '¥') {
            (Some(first), chars.as_str())
        } else {
            (None, *tok)
        };
        if let Some(s) = sym {
            if let Some(prev) = currency {
                if prev != s {
                    return None;
                }
            } else {
                currency = Some(s);
            }
        }
        if num_str.is_empty() || !num_str.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-')) {
            return None;
        }
        let val: f64 = num_str.replace(',', "").parse().ok()?;
        if !val.is_finite() {
            return None;
        }
        total += val;
    }
    let formatted = if let Some(sym) = currency {
        format!("{sym}{}", fmt_num((total * 100.0).round() / 100.0))
    } else {
        fmt_num(total)
    };
    Some(formatted)
}

fn parse_offset_from(base: i64, sign: i64, expr: &str, prefix: &str) -> Option<(String, String)> {
    let mut parts = expr.split_whitespace();
    let first = parts.next()?;
    let (n, unit_raw): (i64, &str) = match parts.next() {
        Some(u) => {
            if parts.next().is_some() {
                return None;
            }
            (first.parse().ok()?, u)
        }
        None => {
            let split = first.find(|c: char| !c.is_ascii_digit())?;
            let (digits, u) = first.split_at(split);
            (digits.parse().ok()?, u)
        }
    };
    let unit = unit_raw.trim_end_matches('s');
    let (mult, label): (i64, &str) = match unit {
        "second" | "sec" | "s" | "" if unit_raw == "s" => (1, "second"),
        "second" | "sec" => (1, "second"),
        "minute" | "min" | "m" => (60, "minute"),
        "hour" | "hr" | "h" => (3600, "hour"),
        "day" | "d" => (86_400, "day"),
        "week" | "wk" | "w" => (604_800, "week"),
        "month" | "mo" => (2_592_000, "month"),
        "year" | "yr" | "y" => (31_536_000, "year"),
        _ => return None,
    };
    let plural = if n == 1 { "" } else { "s" };
    Some((
        fmt_local(base + sign * n * mult),
        format!("{prefix} {n} {label}{plural}"),
    ))
}

/// Parse natural shorthands like `tom 7am`, `wed 5pm`, `next monday`, `fri 14:30`.
fn parse_natural_day_time(low: &str) -> Option<(String, String)> {
    let words: Vec<&str> = low.split_whitespace().collect();
    if words.is_empty() || words.len() > 3 {
        return None;
    }
    let now = now_secs();
    let base_mid = midnight(now);
    // 1970-01-01 was Thursday (wday = 4, Sun = 0 .. Sat = 6)
    let local_days = (now + utc_offset()).div_euclid(86_400);
    let today_wday = (local_days + 4).rem_euclid(7);

    let (day_offset, time_tok, desc_day): (i64, Option<&str>, &str) = match words.as_slice() {
        ["tom" | "tomorrow", t] => (1, Some(*t), "tomorrow"),
        ["today", t] => (0, Some(*t), "today"),
        ["yesterday", t] => (-1, Some(*t), "yesterday"),
        ["next", "week"] => (7, None, "next week"),
        ["next", wd] => {
            let target = parse_weekday(wd)?;
            let delta = (target - today_wday + 7) % 7;
            let days = if delta == 0 { 7 } else { delta };
            (days, None, *wd)
        }
        ["next", wd, t] => {
            let target = parse_weekday(wd)?;
            let delta = (target - today_wday + 7) % 7;
            let days = if delta == 0 { 7 } else { delta };
            (days, Some(*t), *wd)
        }
        [wd, t] => {
            let target = parse_weekday(wd)?;
            let delta = (target - today_wday + 7) % 7;
            let days = if delta == 0 { 7 } else { delta };
            (days, Some(*t), *wd)
        }
        _ => return None,
    };

    if let Some(tok) = time_tok {
        let (hh, mm) = parse_clock_time(tok)?;
        let target_epoch = base_mid + day_offset * 86_400 + (hh as i64) * 3600 + (mm as i64) * 60;
        let full = fmt_local(target_epoch);
        let hhmm = full.get(..16).unwrap_or(&full).to_string();
        Some((hhmm, format!("{desc_day} at {hh:02}:{mm:02} · local time")))
    } else {
        let target_epoch = base_mid + day_offset * 86_400;
        let full = fmt_local(target_epoch);
        let day = full.split_whitespace().next().unwrap_or(&full).to_string();
        Some((day, format!("next {desc_day} · local date")))
    }
}

fn parse_weekday(w: &str) -> Option<i64> {
    match w {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tues" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    }
}

fn parse_clock_time(tok: &str) -> Option<(u32, u32)> {
    let (body, ampm) = if let Some(b) = tok.strip_suffix("am") {
        (b, Some(false))
    } else if let Some(b) = tok.strip_suffix("pm") {
        (b, Some(true))
    } else {
        (tok, None)
    };
    let (mut h, m): (u32, u32) = match body.split_once(':') {
        Some((hs, ms)) => (hs.parse().ok()?, ms.parse().ok()?),
        None => {
            // Bare hour requires am/pm (`7am`, `5pm`) so random numbers don't match.
            ampm?;
            (body.parse().ok()?, 0)
        }
    };
    if m > 59 {
        return None;
    }
    match ampm {
        Some(false) => {
            if h == 0 || h > 12 {
                return None;
            }
            if h == 12 {
                h = 0;
            }
        }
        Some(true) => {
            if h == 0 || h > 12 {
                return None;
            }
            if h < 12 {
                h += 12;
            }
        }
        None => {
            if h > 23 {
                return None;
            }
        }
    }
    Some((h, m))
}

// ─── color converter (Raycast v0.62) ─────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct ColorInfo {
    pub hex: String,
    pub rgb: String,
    pub hsl: String,
    pub oklch: String,
    /// Primary display format: if the user typed HEX, show RGB/HSL/OKLCH;
    /// if they typed RGB/HSL, lead with HEX!
    pub primary: String,
    pub detail: String,
}

/// Instant color parser & converter across HEX, RGB, HSL, and OKLCH.
pub fn color_convert(query: &str) -> Option<ColorInfo> {
    let q = query.trim();
    let (r, g, b, typed_hex) = parse_color_rgb(q)?;
    let hex = format!("#{r:02X}{g:02X}{b:02X}");
    let rgb = format!("rgb({r}, {g}, {b})");
    let (h, s, l) = rgb_to_hsl(r, g, b);
    let hsl = format!("hsl({h:.0}, {s:.0}%, {l:.0}%)");
    let (ok_l, ok_c, ok_h) = rgb_to_oklch(r, g, b);
    let oklch = format!("oklch({:.1}% {:.3} {:.1})", ok_l * 100.0, ok_c, ok_h);

    let (primary, detail) = if typed_hex {
        (rgb.clone(), format!("{hex}  ·  {hsl}  ·  {oklch}"))
    } else {
        (hex.clone(), format!("{rgb}  ·  {hsl}  ·  {oklch}"))
    };
    Some(ColorInfo {
        hex,
        rgb,
        hsl,
        oklch,
        primary,
        detail,
    })
}

fn parse_color_rgb(q: &str) -> Option<(u8, u8, u8, bool)> {
    // 1. `#RGB` or `#RRGGBB`
    if let Some(hex) = q.strip_prefix('#') {
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some((r, g, b, true));
        }
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some((r, g, b, true));
        }
        return None;
    }

    let low = q.to_ascii_lowercase();
    // 2. `rgb(r, g, b)`
    if let Some(inner) = low.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() == 3 {
            let r: u8 = parts[0].parse().ok()?;
            let g: u8 = parts[1].parse().ok()?;
            let b: u8 = parts[2].parse().ok()?;
            return Some((r, g, b, false));
        }
    }

    // 3. `hsl(h, s%, l%)`
    if let Some(inner) = low.strip_prefix("hsl(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() == 3 {
            let h: f64 = parts[0].trim_end_matches("deg").parse().ok()?;
            let s: f64 = parts[1].trim_end_matches('%').parse().ok()?;
            let l: f64 = parts[2].trim_end_matches('%').parse().ok()?;
            if (0.0..=360.0).contains(&h) && (0.0..=100.0).contains(&s) && (0.0..=100.0).contains(&l) {
                let (r, g, b) = hsl_to_rgb(h, s / 100.0, l / 100.0);
                return Some((r, g, b, false));
            }
        }
    }
    None
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = (max + min) / 2.0;
    if d == 0.0 {
        return (0.0, 0.0, l * 100.0);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let mut h = if (max - rf).abs() < 1e-12 {
        ((gf - bf) / d) % 6.0
    } else if (max - gf).abs() < 1e-12 {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    h *= 60.0;
    if h < 0.0 {
        h += 360.0;
    }
    (h, s * 100.0, l * 100.0)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (rf, gf, bf) = match h as i32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((rf + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((gf + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((bf + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Convert sRGB to OKLCH (Björn Ottosson's OKLab specification).
fn rgb_to_oklch(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let to_lin = |c: u8| {
        let s = c as f64 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    let (lr, lg, lb) = (to_lin(r), to_lin(g), to_lin(b));
    let l = (0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb).cbrt();
    let m = (0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb).cbrt();
    let s = (0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb).cbrt();
    let ok_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let ok_a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let ok_b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    let c = (ok_a * ok_a + ok_b * ok_b).sqrt();
    let mut h = ok_b.atan2(ok_a).to_degrees();
    if h < 0.0 {
        h += 360.0;
    }
    if c < 1e-4 {
        h = 0.0;
    }
    (ok_l.clamp(0.0, 1.0), c, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_handles_powers_percentages_functions_and_bases() {
        assert_eq!(calc("2^10").as_deref(), Some("1,024"));
        assert_eq!(calc("2**8").as_deref(), Some("256"));
        assert_eq!(calc("15% of 240").as_deref(), Some("36"));
        assert_eq!(calc("200 + 15%").as_deref(), Some("230"));
        assert_eq!(calc("200 - 10%").as_deref(), Some("180"));
        assert_eq!(calc("10 % 3").as_deref(), Some("1"));
        assert_eq!(calc("sqrt(144)").as_deref(), Some("12"));
        assert_eq!(calc("1,200 × 3").as_deref(), Some("3,600"));
        assert_eq!(calc("0xff").as_deref(), Some("255"));
        assert_eq!(calc("0b101010").as_deref(), Some("42"));
        assert_eq!(calc("0o755").as_deref(), Some("493"));
        // Bare `pi` must stay an agent search, not a calc hit.
        assert_eq!(calc("pi"), None);
        assert!(calc("2 * pi").is_some());
    }

    #[test]
    fn timecalc_supports_instant_keywords_and_shorthands() {
        assert!(timecalc("now").is_some());
        assert!(timecalc("today").is_some());
        assert!(timecalc("utc").is_some());
        assert!(timecalc("timestamp").is_some());
        assert!(timecalc("now + 3d").is_some());
        assert!(timecalc("now - 2h").is_some());
        assert!(timecalc("today + 1w").is_some());
        let id = uuid_v4().expect("uuid");
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(timecalc("tomorrow").is_some());
        assert!(timecalc("tom 7am").is_some());
        assert!(timecalc("wed 5pm").is_some());
        assert!(timecalc("in 45m").is_some());
        assert!(timecalc("next monday").is_some());
    }

    #[test]
    fn raycast_v2_color_converter_and_space_sums_work() {
        assert_eq!(calc("$39.42 $2,035.24").as_deref(), Some("$2,074.66"));
        assert_eq!(calc("12.5 8.5 4").as_deref(), Some("25"));

        let c = color_convert("#38bdf8").expect("hex color");
        assert_eq!(c.hex, "#38BDF8");
        assert_eq!(c.rgb, "rgb(56, 189, 248)");
        assert!(c.hsl.starts_with("hsl(198,") || c.hsl.starts_with("hsl(199,"));
        assert!(c.oklch.starts_with("oklch("));

        let c2 = color_convert("rgb(255, 107, 107)").expect("rgb color");
        assert_eq!(c2.hex, "#FF6B6B");
        assert_eq!(c2.primary, "#FF6B6B");

        let c3 = color_convert("hsl(0, 100%, 50%)").expect("hsl color");
        assert_eq!(c3.hex, "#FF0000");
    }
}
