//! Timers and reminders for the Siri pill ("timer 10 min", "remind me at 5pm to call mom").
//!
//! One thread that sleeps until the next one is due (it wakes at most every 30 s while something waits, and not
//! at all when nothing does). What is waiting is kept in `reminders.txt` so it survives a restart. When one goes
//! off the app is told with `WM_APP_REMIND` and shows it in the Siri card.

use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::util::SendHwnd;
use crate::window::WM_APP_REMIND;

struct Q {
    /// When (unix seconds) and what, soonest first.
    items: Vec<(u64, String)>,
    fired: Vec<String>,
}

static STATE: Mutex<Q> = Mutex::new(Q { items: Vec::new(), fired: Vec::new() });
static WAKE: Condvar = Condvar::new();
static OWNER: OnceLock<SendHwnd> = OnceLock::new();
/// The timers that are running: (when it started, when it ends), unix seconds.
static TIMERS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

fn lock() -> MutexGuard<'static, Q> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn path() -> std::path::PathBuf {
    crate::util::app_dir().join("reminders.txt")
}

fn save(items: &[(u64, String)]) {
    if items.is_empty() {
        let _ = std::fs::remove_file(path());
        return;
    }
    let text: String = items.iter().map(|(t, s)| format!("{t}\t{s}\n")).collect();
    let _ = std::fs::write(path(), text);
}

/// Start the thread and take back what was waiting when the app was closed.
pub fn init(owner: SendHwnd) {
    if OWNER.set(owner).is_err() {
        return;
    }
    if let Ok(text) = std::fs::read_to_string(path()) {
        let mut g = lock();
        for l in text.lines() {
            if let Some((t, s)) = l.split_once('\t') {
                if let Ok(t) = t.parse::<u64>() {
                    g.items.push((t, s.to_string()));
                }
            }
        }
        g.items.sort_by_key(|i| i.0);
        g.items.truncate(200);
    }
    let _ = std::thread::Builder::new().name("remind".into()).spawn(run);
}

/// Set one: it goes off in `secs` seconds and says `text`.
pub fn add(secs: u64, text: &str) {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let mut g = lock();
    if g.items.len() >= 200 {
        g.items.remove(0);
    }
    g.items.push((now() + secs, clean));
    g.items.sort_by_key(|i| i.0);
    save(&g.items);
    drop(g);
    WAKE.notify_all();
}

/// A timer: like `add`, and the notch shows it as a bubble with the time left until it ends.
pub fn add_timer(secs: u64, text: &str) {
    let t = now();
    if let Ok(mut v) = TIMERS.lock() {
        v.retain(|x| x.1 > t);
        v.push((t, t + secs));
    }
    add(secs, text);
    // the notch looks again, so the bubble shows at once
    if let Some(o) = OWNER.get() {
        unsafe {
            let _ = PostMessageW(Some(o.hwnd()), WM_APP_REMIND, WPARAM(0), LPARAM(0));
        }
    }
}

/// The running timer that ends first: how much of it is left (1 - 0) and the seconds left.
pub fn active_timer() -> Option<(f32, u64)> {
    let t = now();
    let v = TIMERS.lock().ok()?;
    v.iter()
        .filter(|x| x.1 > t)
        .min_by_key(|x| x.1)
        .map(|&(s, e)| (((e - t) as f32 / (e - s).max(1) as f32).clamp(0.0, 1.0), e - t))
}

/// Anything that went off since the last call.
pub fn take_fired() -> Vec<String> {
    std::mem::take(&mut lock().fired)
}

/// "reminders" lists what waits, "cancel reminders" ends them all.
pub fn command(q: &str) -> Option<String> {
    let low = q.trim().trim_end_matches(['?', '.', '!']).to_lowercase();
    let cancel = ["cancel", "clear", "delete", "stop", "remove"].iter().any(|v| low.starts_with(v));
    let noun =
        low.ends_with("reminders") || low.ends_with("timers") || low.ends_with("timer") || low.ends_with("alarms");
    if cancel && noun {
        let mut g = lock();
        let n = g.items.len();
        g.items.clear();
        if let Ok(mut v) = TIMERS.lock() {
            v.clear();
        }
        save(&g.items);
        return Some(if n == 0 { "Nothing was waiting.".into() } else { format!("Cancelled {n}.") });
    }
    let list = matches!(
        low.as_str(),
        "reminders"
            | "my reminders"
            | "timers"
            | "my timers"
            | "show reminders"
            | "list reminders"
            | "show timers"
            | "what reminders do i have"
            | "show my reminders"
            | "list timers"
    );
    if !list {
        return None;
    }
    let g = lock();
    if g.items.is_empty() {
        return Some("You have nothing waiting.".into());
    }
    let t = now();
    let lines: Vec<String> = g
        .items
        .iter()
        .take(12)
        .map(|(at, s)| {
            format!(
                "\u{2022} {} \u{b7} in {}",
                s.trim_start_matches("Reminder: "),
                logic::fmt_dur(at.saturating_sub(t))
            )
        })
        .collect();
    Some(lines.join("\n"))
}

fn run() {
    let mut g = lock();
    loop {
        let t = now();
        let mut went = false;
        while g.items.first().is_some_and(|i| i.0 <= t) {
            let (_, s) = g.items.remove(0);
            g.fired.push(s);
            went = true;
        }
        if went {
            save(&g.items);
            if let Some(o) = OWNER.get() {
                unsafe {
                    let _ = PostMessageW(Some(o.hwnd()), WM_APP_REMIND, WPARAM(0), LPARAM(0));
                }
            }
        }
        let wait = g.items.first().map(|i| Duration::from_secs(i.0.saturating_sub(t).clamp(1, 30)));
        g = match wait {
            Some(w) => WAKE.wait_timeout(g, w).unwrap_or_else(|e| e.into_inner()).0,
            None => WAKE.wait(g).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

pub use logic::{parse, Now};

pub mod logic {
    // -- pure logic: "timer 10 min", "remind me at 5pm to call mom" (no Windows calls, unit-tested) -----------------

    /// The local time of day when the words were typed (`wd`: 0 = Sunday).
    pub struct Now {
        pub wd: u32,
        pub h: u32,
        pub mi: u32,
        pub s: u32,
    }

    /// What was understood: in how many seconds it goes off, what the answer says, and what the alarm says.
    pub struct Quick {
        pub secs: u64,
        pub reply: String,
        pub fire: String,
    }

    const DAYS: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];

    fn cap(s: &str) -> String {
        let mut c = s.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    }

    /// "1 hour 30 minutes"
    pub fn fmt_dur(secs: u64) -> String {
        let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
        let mut v: Vec<String> = Vec::new();
        let mut part = |n: u64, w: &str| {
            if n > 0 {
                v.push(format!("{n} {w}{}", if n == 1 { "" } else { "s" }));
            }
        };
        part(h, "hour");
        part(m, "minute");
        part(s, "second");
        if v.is_empty() {
            "0 seconds".into()
        } else {
            v.join(" ")
        }
    }

    fn unit_secs(u: &str) -> Option<f64> {
        Some(match u {
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            _ => return None,
        })
    }

    /// "10min" -> (10, "min"); "min" -> (None, "min")
    fn split_num(t: &str) -> (Option<f64>, &str) {
        let n = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
        (t[..n].parse::<f64>().ok(), &t[n..])
    }

    /// "1h30m" or "10min" as seconds.
    fn compound(t: &str) -> Option<f64> {
        let (mut rest, mut total) = (t, 0.0);
        while !rest.is_empty() {
            let (num, tail) = split_num(rest);
            let k = tail.find(|c: char| c.is_ascii_digit()).unwrap_or(tail.len());
            total += num? * unit_secs(&tail[..k])?;
            rest = &tail[k..];
        }
        Some(total)
    }

    /// A length of time starting at word `i`: "10 min", "1h30m", "an hour", "half an hour", "1 hour and 30 minutes".
    fn dur(w: &[String], i: usize) -> Option<(u64, usize)> {
        let mut at = i;
        let mut total = 0.0;
        let mut got = false;
        while at < w.len() {
            let t = w[at].as_str();
            if got && t == "and" {
                at += 1;
                continue;
            }
            let (num, rest) = split_num(t);
            let (n, unit, used) = if t == "half" {
                let k = if matches!(w.get(at + 1).map(|s| s.as_str()), Some("an" | "a")) { 2 } else { 1 };
                match w.get(at + k).map(|s| s.as_str()) {
                    Some("hour" | "hr") => (0.5, "h", k + 1),
                    _ => break,
                }
            } else if t == "a" || t == "an" {
                match w.get(at + 1).and_then(|u| unit_secs(u)) {
                    Some(_) => (1.0, w[at + 1].as_str(), 2),
                    None => break,
                }
            } else if let Some(n) = num {
                if rest.is_empty() {
                    match w.get(at + 1) {
                        Some(u) if unit_secs(u).is_some() => (n, u.as_str(), 2),
                        _ => break,
                    }
                } else if let Some(c) = compound(t) {
                    (c, "s", 1)
                } else {
                    break;
                }
            } else {
                break;
            };
            total += n * unit_secs(unit).unwrap_or(0.0);
            got = true;
            at += used;
        }
        if got && total >= 1.0 {
            Some((total.round() as u64, at))
        } else {
            None
        }
    }

    /// A time of day starting at word `i`: "5pm", "5:30 pm", "17:30", "noon", "5". (hour, minute, am/pm said, 24 h
    /// style, words used)
    fn clock(w: &[String], i: usize) -> Option<(u32, u32, bool, bool, usize)> {
        let t = w.get(i)?.as_str();
        match t {
            "noon" => return Some((12, 0, true, true, 1)),
            "midnight" => return Some((0, 0, true, true, 1)),
            _ => {}
        }
        let digits = t.find(|c: char| !(c.is_ascii_digit() || c == ':')).unwrap_or(t.len());
        let (num, suffix) = t.split_at(digits);
        let (hs, ms) = match num.split_once(':') {
            Some((a, b)) => (a, b),
            None => (num, "0"),
        };
        let (mut h, m): (u32, u32) = (hs.parse().ok()?, ms.parse().ok()?);
        if h > 24 || m > 59 || hs.is_empty() {
            return None;
        }
        let (mut word, mut used) = (suffix, 1);
        if word.is_empty() {
            if let Some(n) = w.get(i + 1) {
                if matches!(n.as_str(), "am" | "pm" | "a.m." | "p.m.") {
                    word = n.as_str();
                    used = 2;
                }
            }
        }
        let pm = matches!(word, "pm" | "p.m.");
        let am = matches!(word, "am" | "a.m.");
        if !word.is_empty() && !pm && !am {
            return None;
        }
        if (pm || am) && !(1..=12).contains(&h) {
            return None;
        }
        if pm && h < 12 {
            h += 12;
        }
        if am && h == 12 {
            h = 0;
        }
        let style24 = num.contains(':') && !pm && !am && (h >= 13 || hs.starts_with('0'));
        Some((h, m, pm || am || style24, style24 || h == 0 || h > 12, used))
    }

    fn clock_text(h: u32, m: u32) -> String {
        let h12 = if h % 12 == 0 { 12 } else { h % 12 };
        format!("{h12}:{m:02} {}", if h < 12 { "AM" } else { "PM" })
    }

    fn is_filler(t: &str) -> bool {
        matches!(t, "set" | "a" | "an" | "the" | "timer" | "for" | "of" | "start" | "countdown" | "please" | "me")
    }

    /// Understand a timer or a reminder. None when the words are something else.
    /// "for20 min" as "for 20 min": a word run into the number after it is split.
    fn split_runs(q: &str) -> String {
        let mut out = String::with_capacity(q.len() + 4);
        let mut prev: Option<char> = None;
        for c in q.chars() {
            if prev.is_some_and(|p| p.is_alphabetic()) && c.is_ascii_digit() {
                out.push(' ');
            }
            out.push(c);
            prev = Some(c);
        }
        out
    }

    pub fn parse(q: &str, now: &Now) -> Option<Quick> {
        let spaced = split_runs(q);
        let q = spaced.as_str();
        let orig: Vec<&str> = q.split_whitespace().collect();
        let w: Vec<String> =
            orig.iter().map(|s| s.trim_matches(|c: char| matches!(c, ',' | '.' | '!' | '?')).to_lowercase()).collect();
        if w.is_empty() || w.len() > 40 {
            return None;
        }
        let has = |s: &str| w.iter().any(|x| x == s);
        // -- a timer
        let timer_word = matches!(w[0].as_str(), "timer" | "countdown") || has("timer");
        if timer_word && !has("remind") {
            let starts = matches!(w[0].as_str(), "timer" | "set" | "start" | "countdown" | "create" | "make");
            let ends = w.last().is_some_and(|l| l == "timer");
            if !(starts || ends) {
                return None;
            }
            let (i, (secs, next)) = (0..w.len()).find_map(|i| dur(&w, i).map(|d| (i, d)))?;
            let label: Vec<&str> = (0..w.len())
                .filter(|&k| {
                    (k < i || k >= next) && !is_filler(&w[k]) && !matches!(w[k].as_str(), "start" | "create" | "make")
                })
                .map(|k| orig[k])
                .collect();
            let label = label.join(" ");
            let tail = if label.is_empty() { String::new() } else { format!(" ({label})") };
            return Some(Quick {
                secs,
                reply: format!("Timer set for {}{tail}.", fmt_dur(secs)),
                fire: if label.is_empty() {
                    format!("Your {} timer is done.", fmt_dur(secs))
                } else {
                    format!("{}: your {} timer is done.", cap(&label), fmt_dur(secs))
                },
            });
        }
        // -- a reminder
        let r = w.iter().position(|x| x == "remind")?;
        if r > 2 {
            return None;
        }
        let mut used = vec![false; w.len()];
        for k in 0..=r {
            used[k] = true;
        }
        if matches!(w.get(r + 1).map(|s| s.as_str()), Some("me" | "us")) {
            used[r + 1] = true;
        }
        let mut after: Option<(u64, String)> = None; // in ... (secs, "in 10 minutes")
        let mut at: Option<(u32, u32, bool, bool, String)> = None;
        let mut day: Option<(i64, String)> = None;
        let mut k = r + 1;
        while k < w.len() {
            let t = w[k].as_str();
            if t == "in" && after.is_none() {
                if let Some((s, nx)) = dur(&w, k + 1) {
                    after = Some((s, format!("in {}", fmt_dur(s))));
                    (k..nx).for_each(|j| used[j] = true);
                    k = nx;
                    continue;
                }
            }
            if t == "at" && at.is_none() {
                if let Some((h, m, said, h24, n)) = clock(&w, k + 1) {
                    at = Some((h, m, said || h24, h24, String::new()));
                    (k..k + 1 + n).for_each(|j| used[j] = true);
                    k += 1 + n;
                    continue;
                }
            }
            if (t == "tomorrow" || t == "tonight" || t == "today") && day.is_none() {
                let n = i64::from(t == "tomorrow");
                day = Some((n, if n == 1 { "tomorrow".into() } else { t.to_string() }));
                used[k] = true;
                if t == "tonight" && at.is_none() {
                    at = Some((20, 0, true, false, String::new()));
                }
                k += 1;
                continue;
            }
            if let Some(d) = DAYS.iter().position(|x| *x == t) {
                if day.is_none() {
                    let n = (d as i64 - i64::from(now.wd) + 7) % 7;
                    day = Some((n, format!("on {}", cap(t))));
                    used[k] = true;
                    if k > 0 && w[k - 1] == "on" {
                        used[k - 1] = true;
                    }
                    k += 1;
                    continue;
                }
            }
            k += 1;
        }
        // a bare time after a day word ("tomorrow 9am")
        if at.is_none() && day.is_some() {
            if let Some(p) = (r + 1..w.len()).find(|&j| !used[j] && clock(&w, j).is_some_and(|c| c.2 || c.3)) {
                if let Some((h, m, said, h24, n)) = clock(&w, p) {
                    at = Some((h, m, said, h24, String::new()));
                    (p..p + n).for_each(|j| used[j] = true);
                }
            }
        }
        let mut words: Vec<&str> = (0..w.len()).filter(|&j| !used[j]).map(|j| orig[j]).collect();
        while words.first().is_some_and(|x| matches!(x.to_lowercase().as_str(), "to" | "about" | "that")) {
            words.remove(0);
        }
        while words.last().is_some_and(|x| matches!(x.to_lowercase().as_str(), "to" | "at" | "in" | "on")) {
            words.pop();
        }
        let text = words.join(" ");
        let (secs, when) = if let Some((s, when)) = after {
            (s, when)
        } else if at.is_some() || day.is_some() {
            let now_s = i64::from(now.h * 3600 + now.mi * 60 + now.s);
            let (h, m, said, h24) = match &at {
                Some(a) => (a.0, a.1, a.2, a.3),
                None => (9, 0, true, true),
            };
            let explicit_day = day.as_ref().map(|d| d.0);
            let mut target = None::<i64>;
            let mut cands: Vec<u32> = vec![h];
            if !said && !h24 && (1..=12).contains(&h) {
                cands = if explicit_day.is_some() {
                    vec![if (1..=6).contains(&h) { h + 12 } else { h % 12 }]
                } else {
                    vec![h % 12, h % 12 + 12]
                };
            }
            for c in cands {
                let mut d = i64::from(c) * 3600 + i64::from(m) * 60 - now_s + explicit_day.unwrap_or(0) * 86_400;
                if d <= 0 {
                    d += if explicit_day.is_some_and(|n| n >= 1) && d > -86_400 * 7 {
                        if day.as_ref().is_some_and(|x| x.1.starts_with("on ")) {
                            7 * 86_400
                        } else {
                            86_400
                        }
                    } else {
                        86_400
                    };
                }
                target = Some(target.map_or(d, |t| t.min(d)));
            }
            let d = target?;
            let ahead = (now_s + d) / 86_400;
            let hh = ((now_s + d) % 86_400) / 3600;
            let mm = ((now_s + d) % 3600) / 60;
            let day_word = match (&day, ahead) {
                (Some((_, s)), _) if s != "today" && s != "tonight" => format!("{s} "),
                (_, 0) => String::new(),
                (_, 1) => "tomorrow ".to_string(),
                _ => format!("on {} ", cap(DAYS[((i64::from(now.wd) + ahead) % 7) as usize])),
            };
            (d as u64, format!("{day_word}at {}", clock_text(hh as u32, mm as u32)))
        } else {
            return None;
        };
        if secs == 0 {
            return None;
        }
        let (reply, fire) = if text.is_empty() {
            (format!("Okay, I'll remind you {when}."), "Reminder".to_string())
        } else {
            (format!("Okay, I'll remind you to {text} {when}."), format!("Reminder: {text}"))
        };
        Some(Quick { secs, reply, fire })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn at(h: u32, mi: u32) -> Now {
            Now { wd: 3, h, mi, s: 0 }
        }

        #[test]
        fn timers() {
            let q = parse("timer 10 min", &at(12, 0)).unwrap();
            assert_eq!(q.secs, 600);
            assert_eq!(q.reply, "Timer set for 10 minutes.");
            assert_eq!(parse("set a timer for 1h30m", &at(1, 0)).unwrap().secs, 5400);
            assert_eq!(parse("set a timer for an hour", &at(1, 0)).unwrap().secs, 3600);
            assert_eq!(parse("timer half an hour", &at(1, 0)).unwrap().secs, 1800);
            assert_eq!(parse("start a 25 minute timer", &at(1, 0)).unwrap().secs, 1500);
            assert_eq!(parse("timer 45 seconds pasta", &at(1, 0)).unwrap().reply, "Timer set for 45 seconds (pasta).");
            assert_eq!(parse("1 hour and 30 minutes timer", &at(1, 0)).unwrap().secs, 5400);
            assert!(parse("timer", &at(1, 0)).is_none());
            assert!(parse("what is a timer", &at(1, 0)).is_none());
        }

        #[test]
        fn reminders() {
            let q = parse("remind me at 5pm to call mom", &at(12, 0)).unwrap();
            assert_eq!(q.secs, 5 * 3600);
            assert_eq!(q.reply, "Okay, I'll remind you to call mom at 5:00 PM.");
            assert_eq!(q.fire, "Reminder: call mom");
            let q = parse("remind me to call mom in 2 hours", &at(12, 0)).unwrap();
            assert_eq!((q.secs, q.fire.as_str()), (7200, "Reminder: call mom"));
            assert_eq!(q.reply, "Okay, I'll remind you to call mom in 2 hours.");
            // already past: tomorrow
            assert_eq!(parse("remind me at 9am to stretch", &at(10, 0)).unwrap().secs, 23 * 3600);
            // no am/pm: the next one that comes
            assert_eq!(parse("remind me at 5 to leave", &at(12, 0)).unwrap().secs, 5 * 3600);
            assert_eq!(parse("remind me at 5 to leave", &at(18, 0)).unwrap().secs, 11 * 3600);
            let q = parse("remind me tomorrow at 9 to send the report", &at(12, 0)).unwrap();
            assert_eq!(q.secs, 21 * 3600);
            assert_eq!(q.reply, "Okay, I'll remind you to send the report tomorrow at 9:00 AM.");
            // wednesday now, friday at 5pm
            let q = parse("remind me on friday at 5pm to pay rent", &at(12, 0)).unwrap();
            assert_eq!(q.secs, 2 * 86_400 + 5 * 3600);
            assert_eq!(parse("remind me at 17:30 to eat", &at(12, 0)).unwrap().secs, 5 * 3600 + 1800);
            assert_eq!(parse("remind me at noon to eat", &at(10, 0)).unwrap().secs, 7200);
            assert!(parse("remind me to call mom", &at(12, 0)).is_none());
            assert!(parse("please remind me", &at(12, 0)).is_none());
            assert!(parse("tell me a joke", &at(12, 0)).is_none());
        }
    }
}
