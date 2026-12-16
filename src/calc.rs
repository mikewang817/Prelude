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
        _ => {}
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
    }
}
