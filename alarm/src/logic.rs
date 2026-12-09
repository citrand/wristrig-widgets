//! What the alarm app knows and decides, kept free of clocks, sockets and sound so it can
//! be tested: every function takes the current local time as an argument.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Weekday};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_ALARMS: usize = 4;
/// A ring nobody answers stops by itself.
const RING_SECONDS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Once,
    Daily,
    Weekdays,
}

impl Repeat {
    fn next(self) -> Self {
        match self {
            Self::Once => Self::Daily,
            Self::Daily => Self::Weekdays,
            Self::Weekdays => Self::Once,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Once => "Once",
            Self::Daily => "Daily",
            Self::Weekdays => "Mon-Fri",
        }
    }

    fn allows(self, day: Weekday) -> bool {
        self != Self::Weekdays || !matches!(day, Weekday::Sat | Weekday::Sun)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    pub hour: u32,
    pub minute: u32,
    #[serde(default)]
    pub repeat: Repeat,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Day it last went off, so one minute does not ring twice.
    #[serde(default)]
    pub last_fired: Option<NaiveDate>,
}

fn yes() -> bool {
    true
}

impl Alarm {
    fn label(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// The next moment this alarm rings at or after `now`, if it is switched on.
    fn next_ring(&self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        if !self.enabled {
            return None;
        }
        (0..8).find_map(|days| {
            let date = now.date() + Duration::days(days);
            let at = date.and_hms_opt(self.hour, self.minute, 0)?;
            let already = self.last_fired == Some(date);
            // The minute it is set for still counts as "now".
            (at + Duration::seconds(59) >= now && !already && self.repeat.allows(date.weekday())).then_some(at)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fired {
    Alarm(String),
    Timer,
    Snooze(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ringing {
    pub label: String,
    pub since: NaiveDateTime,
}

/// Everything the app remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    #[serde(default)]
    pub alarms: Vec<Alarm>,
    /// The time being dialled in before "Add".
    #[serde(default = "default_hour")]
    pub draft_hour: u32,
    #[serde(default)]
    pub draft_minute: u32,
    #[serde(default)]
    pub draft_repeat: Repeat,
    #[serde(default)]
    pub timer_end: Option<NaiveDateTime>,
    #[serde(default)]
    pub snooze: Option<(NaiveDateTime, String)>,
    #[serde(skip)]
    pub ringing: Option<Ringing>,
}

fn default_hour() -> u32 {
    7
}

impl Default for Book {
    fn default() -> Self {
        Self {
            alarms: Vec::new(),
            draft_hour: default_hour(),
            draft_minute: 0,
            draft_repeat: Repeat::Once,
            timer_end: None,
            snooze: None,
            ringing: None,
        }
    }
}

impl Book {
    /// Repair values a hand-edited or damaged file may carry.
    pub fn sanitized(mut self) -> Self {
        self.alarms.retain(|a| a.hour < 24 && a.minute < 60);
        self.alarms.truncate(MAX_ALARMS);
        self.draft_hour %= 24;
        self.draft_minute %= 60;
        self
    }

    /// Handle a button. Returns whether something worth saving changed.
    pub fn apply(&mut self, target: &str, now: NaiveDateTime, snooze_minutes: i64) -> bool {
        match target {
            "h_up" => self.draft_hour = (self.draft_hour + 1) % 24,
            "h_down" => self.draft_hour = (self.draft_hour + 23) % 24,
            "m_up" => self.draft_minute = (self.draft_minute / 5 * 5 + 5) % 60,
            "m_down" => self.draft_minute = ((self.draft_minute + 4) / 5 * 5 + 55) % 60,
            "m1_up" => self.draft_minute = (self.draft_minute + 1) % 60,
            "m1_down" => self.draft_minute = (self.draft_minute + 59) % 60,
            "repeat" => self.draft_repeat = self.draft_repeat.next(),
            "add" => {
                let (hour, minute, repeat) = (self.draft_hour, self.draft_minute, self.draft_repeat);
                if let Some(same) = self.alarms.iter_mut().find(|a| a.hour == hour && a.minute == minute) {
                    same.repeat = repeat;
                    same.enabled = true;
                    same.last_fired = None;
                } else if self.alarms.len() < MAX_ALARMS {
                    self.alarms.push(Alarm { hour, minute, repeat, enabled: true, last_fired: None });
                    self.alarms.sort_by_key(|a| (a.hour, a.minute));
                } else {
                    return false;
                }
            }
            "stop" => {
                self.ringing = None;
                self.snooze = None;
            }
            "snooze" => {
                let Some(ring) = self.ringing.take() else { return false };
                self.snooze = Some((now + Duration::minutes(snooze_minutes.clamp(1, 60)), ring.label));
            }
            "timer_cancel" => self.timer_end = None,
            _ => {
                if let Some(minutes) = target.strip_prefix("timer_add_").and_then(|m| m.parse::<i64>().ok()) {
                    let base = self.timer_end.filter(|end| *end > now).unwrap_or(now);
                    self.timer_end = Some((base + Duration::minutes(minutes.clamp(1, 600))).min(now + Duration::hours(24)));
                } else if let Some(index) = slot_index(target, "toggle_") {
                    let Some(alarm) = self.alarms.get_mut(index) else { return false };
                    alarm.enabled = !alarm.enabled;
                    alarm.last_fired = None;
                } else if let Some(index) = slot_index(target, "del_") {
                    if index >= self.alarms.len() {
                        return false;
                    }
                    self.alarms.remove(index);
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// Move to `now`: returns what just went off (and starts ringing for it).
    pub fn advance(&mut self, now: NaiveDateTime) -> Vec<Fired> {
        let mut fired = Vec::new();
        let today = now.date();
        for alarm in &mut self.alarms {
            let due = alarm.enabled
                && alarm.hour == now.hour()
                && alarm.minute == now.minute()
                && alarm.last_fired != Some(today)
                && alarm.repeat.allows(today.weekday());
            if due {
                alarm.last_fired = Some(today);
                if alarm.repeat == Repeat::Once {
                    alarm.enabled = false;
                }
                fired.push(Fired::Alarm(alarm.label()));
            }
        }
        if self.timer_end.is_some_and(|end| end <= now) {
            self.timer_end = None;
            fired.push(Fired::Timer);
        }
        if self.snooze.as_ref().is_some_and(|(at, _)| *at <= now) {
            let (_, label) = self.snooze.take().unwrap();
            fired.push(Fired::Snooze(label));
        }
        if let Some(first) = fired.first() {
            let label = match first {
                Fired::Alarm(label) | Fired::Snooze(label) => label.clone(),
                Fired::Timer => "Timer".to_string(),
            };
            self.ringing = Some(Ringing { label, since: now });
        } else if self.ringing.as_ref().is_some_and(|r| (now - r.since).num_seconds() >= RING_SECONDS) {
            self.ringing = None;
        }
        fired
    }

    /// The values the screen shows.
    pub fn view(&self, now: NaiveDateTime) -> Value {
        let mut data = json!({
            "draft": format!("{:02}:{:02}", self.draft_hour, self.draft_minute),
            "draft_hour": format!("{:02}", self.draft_hour),
            "draft_minute": format!("{:02}", self.draft_minute),
            "repeat": self.draft_repeat.label(),
            "count": self.alarms.len(),
            "full": self.alarms.len() >= MAX_ALARMS,
            "ringing": self.ringing.is_some(),
            "timer_on": self.timer_end.is_some(),
            "timer": match self.timer_end {
                Some(end) => countdown((end - now).num_seconds()),
                None => "--:--".to_string(),
            },
        });
        let next = self.alarms.iter().filter_map(|a| a.next_ring(now)).min();
        let snoozed = self.snooze.as_ref().map(|(at, _)| *at);
        data["status"] = Value::String(if let Some(ring) = &self.ringing {
            format!("RINGING  {}", ring.label)
        } else if let Some(at) = snoozed {
            format!("Snoozed until {:02}:{:02}", at.hour(), at.minute())
        } else if let Some(at) = next {
            format!("Next {:02}:{:02}  {}", at.hour(), at.minute(), until(at - now))
        } else {
            "No alarm set".to_string()
        });
        data["next"] = Value::String(match (self.ringing.as_ref(), next) {
            (Some(ring), _) => format!("RINGING {}", ring.label),
            (None, Some(at)) => format!("{:02}:{:02}", at.hour(), at.minute()),
            (None, None) => "--:--".to_string(),
        });
        for index in 0..MAX_ALARMS {
            let n = index + 1;
            let alarm = self.alarms.get(index);
            data[format!("slot{n}_used")] = Value::Bool(alarm.is_some());
            data[format!("slot{n}_on")] = Value::Bool(alarm.is_some_and(|a| a.enabled));
            data[format!("slot{n}_time")] = Value::String(alarm.map(Alarm::label).unwrap_or_default());
            data[format!("slot{n}_info")] = Value::String(
                alarm
                    .map(|a| format!("{}  {}", a.repeat.label(), if a.enabled { "ON" } else { "OFF" }))
                    .unwrap_or_default(),
            );
        }
        data
    }
}

fn slot_index(target: &str, prefix: &str) -> Option<usize> {
    let n = target.strip_prefix(prefix)?.parse::<usize>().ok()?;
    (1..=MAX_ALARMS).contains(&n).then(|| n - 1)
}

fn countdown(seconds: i64) -> String {
    let s = seconds.max(0);
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn until(span: Duration) -> String {
    let minutes = (span.num_seconds().max(0) + 59) / 60;
    match (minutes / 1440, minutes % 1440 / 60, minutes % 60) {
        (0, 0, m) => format!("in {m}m"),
        (0, h, m) => format!("in {h}h {m}m"),
        (d, h, _) => format!("in {d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-09 is a Wednesday.
    fn at(day: u32, h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(h, m, s).unwrap()
    }

    fn book_with(hour: u32, minute: u32, repeat: Repeat) -> Book {
        let mut book = Book { draft_hour: hour, draft_minute: minute, draft_repeat: repeat, ..Book::default() };
        assert!(book.apply("add", at(9, 0, 0, 0), 5));
        book
    }

    #[test]
    fn dialling_wraps_and_minutes_snap_to_five() {
        let mut book = Book { draft_hour: 23, draft_minute: 58, ..Book::default() };
        let now = at(9, 0, 0, 0);
        book.apply("h_up", now, 5);
        book.apply("m_up", now, 5);
        assert_eq!((book.draft_hour, book.draft_minute), (0, 0));
        book.apply("h_down", now, 5);
        book.apply("m_down", now, 5);
        assert_eq!((book.draft_hour, book.draft_minute), (23, 55));
        book.draft_minute = 7;
        book.apply("m_down", now, 5);
        assert_eq!(book.draft_minute, 5);
        book.apply("m1_down", now, 5);
        book.apply("m1_up", now, 5);
        book.apply("m1_up", now, 5);
        assert_eq!(book.draft_minute, 6);
        book.apply("repeat", now, 5);
        book.apply("repeat", now, 5);
        assert_eq!(book.draft_repeat, Repeat::Weekdays);
    }

    #[test]
    fn a_one_time_alarm_rings_once_and_switches_itself_off() {
        let mut book = book_with(7, 30, Repeat::Once);
        assert!(book.advance(at(9, 7, 29, 59)).is_empty());
        assert_eq!(book.advance(at(9, 7, 30, 0)), vec![Fired::Alarm("07:30".into())]);
        assert!(book.ringing.is_some());
        assert!(book.advance(at(9, 7, 30, 30)).is_empty(), "same minute does not ring twice");
        assert!(!book.alarms[0].enabled);
        assert!(book.advance(at(10, 7, 30, 0)).is_empty());
    }

    #[test]
    fn daily_rings_every_day_and_weekdays_skip_the_weekend() {
        let mut daily = book_with(7, 30, Repeat::Daily);
        assert_eq!(daily.advance(at(9, 7, 30, 0)).len(), 1);
        assert_eq!(daily.advance(at(10, 7, 30, 5)).len(), 1);

        let mut weekdays = book_with(7, 30, Repeat::Weekdays);
        assert_eq!(weekdays.advance(at(11, 7, 30, 0)).len(), 1, "Friday");
        assert!(weekdays.advance(at(12, 7, 30, 0)).is_empty(), "Saturday");
        assert!(weekdays.advance(at(13, 7, 30, 0)).is_empty(), "Sunday");
        assert_eq!(weekdays.advance(at(14, 7, 30, 0)).len(), 1, "Monday");
        let mut friday = book_with(7, 30, Repeat::Weekdays);
        friday.advance(at(11, 7, 30, 0));
        friday.apply("stop", at(11, 7, 30, 5), 5);
        let view = friday.view(at(11, 8, 0, 0));
        assert_eq!(view["status"], "Next 07:30  in 2d 23h", "from Friday morning to Monday");
    }

    #[test]
    fn stop_snooze_and_the_unanswered_ring() {
        let mut book = book_with(7, 30, Repeat::Daily);
        book.advance(at(9, 7, 30, 0));
        assert!(book.apply("snooze", at(9, 7, 30, 10), 5));
        assert!(book.ringing.is_none());
        assert_eq!(book.view(at(9, 7, 31, 0))["status"], "Snoozed until 07:35");
        assert!(book.advance(at(9, 7, 35, 9)).is_empty());
        assert_eq!(book.advance(at(9, 7, 35, 10)), vec![Fired::Snooze("07:30".into())]);
        assert!(book.apply("stop", at(9, 7, 35, 20), 5));
        assert!(book.ringing.is_none() && book.snooze.is_none());

        book.advance(at(10, 7, 30, 0));
        assert!(book.ringing.is_some());
        book.advance(at(10, 7, 30, 59));
        assert!(book.ringing.is_some());
        book.advance(at(10, 7, 31, 0));
        assert!(book.ringing.is_none(), "gives up after a minute");
        assert!(!book.apply("snooze", at(10, 7, 32, 0), 5), "nothing to snooze");
    }

    #[test]
    fn the_timer_adds_up_counts_down_and_rings() {
        let mut book = Book::default();
        let start = at(9, 12, 0, 0);
        book.apply("timer_add_5", start, 5);
        book.apply("timer_add_1", start + Duration::seconds(30), 5);
        assert_eq!(book.view(start + Duration::seconds(30))["timer"], "05:30");
        assert_eq!(book.view(start)["timer_on"], true);
        assert!(book.advance(start + Duration::seconds(359)).is_empty());
        assert_eq!(book.advance(start + Duration::seconds(360)), vec![Fired::Timer]);
        assert_eq!(book.view(start + Duration::seconds(361))["status"], "RINGING  Timer");
        book.apply("timer_add_10", start, 5);
        book.apply("timer_cancel", start, 5);
        assert_eq!(book.view(start)["timer"], "--:--");
        book.apply("timer_add_600", start, 5);
        assert_eq!(book.view(start)["timer"], "10:00:00");
    }

    #[test]
    fn four_alarms_at_most_sorted_and_editable() {
        let mut book = Book::default();
        let now = at(9, 0, 0, 0);
        for hour in [9, 6, 22, 7] {
            book.draft_hour = hour;
            assert!(book.apply("add", now, 5));
        }
        book.draft_hour = 12;
        assert!(!book.apply("add", now, 5), "full");
        assert_eq!(book.alarms.iter().map(|a| a.hour).collect::<Vec<_>>(), [6, 7, 9, 22]);
        // Adding the same time again updates it instead of duplicating.
        book.draft_hour = 7;
        book.draft_repeat = Repeat::Daily;
        assert!(book.apply("add", now, 5));
        assert_eq!(book.alarms.len(), 4);
        assert_eq!(book.alarms[1].repeat, Repeat::Daily);

        assert!(book.apply("toggle_1", now, 5));
        assert!(book.apply("del_4", now, 5));
        assert!(!book.apply("del_4", now, 5) && !book.apply("toggle_9", now, 5) && !book.apply("bogus", now, 5));
        let view = book.view(now);
        assert_eq!(view["slot1_time"], "06:00");
        assert_eq!(view["slot1_on"], false);
        assert_eq!(view["slot1_info"], "Once  OFF");
        assert_eq!(view["slot2_info"], "Daily  ON");
        assert_eq!(view["slot4_used"], false);
        assert_eq!(view["status"], "Next 07:00  in 7h 0m");
        assert_eq!(view["next"], "07:00");
        assert_eq!(view["full"], false);
    }

    #[test]
    fn saved_files_round_trip_and_bad_ones_are_repaired() {
        let mut book = book_with(7, 30, Repeat::Weekdays);
        book.apply("timer_add_5", at(9, 0, 0, 0), 5);
        book.advance(at(9, 7, 30, 0));
        let raw = serde_json::to_string(&book).unwrap();
        let back: Book = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.alarms, book.alarms);
        assert!(back.ringing.is_none(), "a ring is not carried across restarts");

        let odd: Book = serde_json::from_str(
            r#"{ "alarms": [ {"hour": 25, "minute": 0}, {"hour": 8, "minute": 15} ], "draft_hour": 99 }"#,
        )
        .unwrap();
        let odd = odd.sanitized();
        assert_eq!(odd.alarms.len(), 1);
        assert!(odd.alarms[0].enabled);
        assert_eq!(odd.draft_hour, 3);
    }
}
