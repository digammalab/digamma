//! Markdown dates are local calendar days. There are no times or time zones
//! in a card: moving a bar one day must work across DST and leap days alike.
use crate::{PlanBand, PlanCard, PlanTick, Timeline};
use chrono::{Datelike, Local, NaiveDate, TimeDelta};
use slint::{ModelRc, VecModel};

const MONTHS: [&str; 12] = [
    "Январь",
    "Февраль",
    "Март",
    "Апрель",
    "Май",
    "Июнь",
    "Июль",
    "Август",
    "Сентябрь",
    "Октябрь",
    "Ноябрь",
    "Декабрь",
];
const SHORT: [&str; 12] = [
    "янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
];
const WEEK: [&str; 7] = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Вс"];

fn date(s: &str, name: &str) -> Result<Option<NaiveDate>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    if s.len() == 10
        && let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && d.year() >= 1
        && d.to_string() == s
    {
        return Ok(Some(d));
    }
    Err(format!(
        "{name} — укажите существующую дату в формате ГГГГ-ММ-ДД"
    ))
}

fn parse(start: &str, end: &str) -> Result<(Option<NaiveDate>, Option<NaiveDate>), String> {
    let start = date(start, "Начало")?;
    let end = date(end, "Срок")?;
    if matches!((start, end), (Some(a), Some(b)) if a > b) {
        return Err("Срок не может быть раньше начала задачи".into());
    }
    Ok((start, end))
}

pub(super) fn validate(start: &str, end: &str) -> Result<(), String> {
    parse(start, end).map(|_| ())
}

pub(super) fn shift(start: &str, end: &str, days: i32) -> Result<(String, String), String> {
    let (a, b) = parse(start, end)?;
    if a.is_none() && b.is_none() {
        return Err("Сначала укажите начало или срок задачи".into());
    }
    let shifted = |value: Option<NaiveDate>| -> Result<String, String> {
        let Some(d) = value else {
            return Ok(String::new());
        };
        d.checked_add_signed(TimeDelta::days(i64::from(days)))
            .filter(|t| (1..=9999).contains(&t.year()))
            .map(|t| t.to_string())
            .ok_or_else(|| "Полученная дата выходит за пределы календаря".to_owned())
    };
    Ok((shifted(a)?, shifted(b)?))
}

fn short(d: NaiveDate, year: bool) -> String {
    let month = SHORT[d.month0() as usize];
    if year {
        format!("{} {month} {:04}", d.day(), d.year())
    } else {
        format!("{} {month}", d.day())
    }
}

fn label(a: Option<NaiveDate>, b: Option<NaiveDate>, year: i32) -> String {
    match (a, b) {
        (Some(a), Some(b)) if a.year() != b.year() => {
            format!("{} – {}", short(a, true), short(b, true))
        }
        (Some(a), Some(b)) if a.month() != b.month() => {
            format!("{} – {}", short(a, false), short(b, b.year() != year))
        }
        (Some(a), Some(b)) if a != b => format!("{}–{}", a.day(), short(b, b.year() != year)),
        (Some(a), Some(_)) => short(a, a.year() != year),
        (Some(a), None) => format!("С {}", short(a, a.year() != year)),
        (None, Some(b)) => format!("До {}", short(b, b.year() != year)),
        _ => String::new(),
    }
}

#[derive(Clone, Copy)]
enum Step {
    Day,
    Week,
    Month(i32),
    Year(i32),
}

impl Step {
    fn start(self, d: NaiveDate) -> NaiveDate {
        match self {
            Self::Day => d,
            Self::Week => d - TimeDelta::days(i64::from(d.weekday().num_days_from_monday())),
            Self::Month(n) => {
                NaiveDate::from_ymd_opt(d.year(), d.month0() / n as u32 * n as u32 + 1, 1).unwrap()
            }
            Self::Year(n) => NaiveDate::from_ymd_opt(d.year() / n * n, 1, 1).unwrap(),
        }
    }

    fn next(self, d: NaiveDate) -> NaiveDate {
        match self {
            Self::Day => d + TimeDelta::days(1),
            Self::Week => d + TimeDelta::days(7),
            Self::Month(n) => d.checked_add_months(chrono::Months::new(n as u32)).unwrap(),
            Self::Year(n) => NaiveDate::from_ymd_opt(d.year() + n, 1, 1).unwrap(),
        }
    }

    // Clip the first and last cells at the view boundary. Months and years
    // have unequal lengths, so labels follow dates rather than fixed widths.
    fn cells(self, first: i32, last: i32, mut add: impl FnMut(NaiveDate, i32, i32)) {
        let mut d = self.start(NaiveDate::from_num_days_from_ce_opt(first).unwrap());
        while d.num_days_from_ce() <= last {
            let next = self.next(d);
            let at = d.num_days_from_ce().max(first);
            add(d, at - first, next.num_days_from_ce().min(last + 1) - at);
            d = next;
        }
    }
}

fn axis(t: &mut Timeline) {
    let (step, band, period) = match t.day_width {
        w if w >= 26.0 => (Step::Day, Step::Month(1), "Дни"),
        w if w >= 7.0 => (Step::Week, Step::Month(1), "Недели"),
        w if w >= 1.6 => (Step::Month(1), Step::Year(1), "Месяцы"),
        w if w >= 0.6 => (Step::Month(3), Step::Year(1), "Кварталы"),
        w => {
            let n = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000]
                .into_iter()
                .find(|&n| w * 365.0 * n as f32 >= 56.0)
                .unwrap_or(1000);
            (Step::Year(n), Step::Year(n * 10), "Годы")
        }
    };
    t.period = period.into();
    let last = t.origin + t.days - 1;
    let mut ticks = Vec::new();
    step.cells(t.origin, last, |d, day, days| {
        let dow = d.weekday().num_days_from_monday() as usize;
        let title = match step {
            Step::Day => d.day().to_string(),
            Step::Week => short(d, false),
            Step::Month(1) => [
                "Янв", "Фев", "Мар", "Апр", "Май", "Июн", "Июл", "Авг", "Сен", "Окт", "Ноя", "Дек",
            ][d.month0() as usize]
                .to_owned(),
            Step::Month(_) => format!("{} кв.", d.month0() / 3 + 1),
            Step::Year(_) => d.year().max(1).to_string(),
        };
        ticks.push(PlanTick {
            day,
            days,
            title: title.into(),
            weekday: if matches!(step, Step::Day) {
                WEEK[dow].into()
            } else {
                Default::default()
            },
            weekend: matches!(step, Step::Day) && dow >= 5,
        });
    });
    let mut bands = Vec::new();
    band.cells(t.origin, last, |d, day, days| {
        let title = match band {
            Step::Month(_) => format!("{} {}", MONTHS[d.month0() as usize], d.year()),
            Step::Year(1) => d.year().to_string(),
            Step::Year(n) => format!("{}–{}", d.year().max(1), (d.year() + n - 1).min(9999)),
            _ => unreachable!(),
        };
        bands.push(PlanBand {
            day,
            days,
            title: title.into(),
        });
    });
    t.ticks = ModelRc::new(VecModel::from(ticks));
    t.bands = ModelRc::new(VecModel::from(bands));
}

pub(super) fn timeline(cards: &mut [PlanCard], zoom: i32) -> Timeline {
    layout(cards, zoom, Local::now().date_naive())
}

fn layout(cards: &mut [PlanCard], zoom: i32, today: NaiveDate) -> Timeline {
    let now = today.num_days_from_ce();
    let zoom = zoom.clamp(-2, 2);
    let mut t = Timeline {
        zoom,
        today_label: short(today, false).into(),
        ..Default::default()
    };
    let mut first = i32::MAX;
    let mut last = i32::MIN;
    for c in cards.iter_mut() {
        c.dated = false;
        c.overdue = false;
        c.day = 0;
        c.days = 0;
        let Ok((a, b)) = parse(&c.start, &c.end) else {
            c.time_label = "Проверьте даты".into();
            continue;
        };
        c.time_label = label(a, b, today.year()).into();
        let (Some(start), Some(end)) = (a.or(b), b.or(a)) else {
            continue;
        };
        c.overdue = !c.done && b.is_some_and(|due| due < today);
        c.dated = true;
        c.day = start.num_days_from_ce();
        c.days = end.num_days_from_ce() - c.day + 1;
        first = first.min(c.day);
        last = last.max(end.num_days_from_ce());
        t.dated_count += 1;
        t.overdue_count += i32::from(c.overdue);
    }
    if t.dated_count == 0 {
        first = now;
        last = now;
    }
    // Fit a typical project in the initial viewport, without letting a distant
    // "today" flatten it. Cap the entire grid even for millennia-wide inputs.
    let span = (last - first + 1) as f32;
    let extent = (last.max(now) - first.min(now) + 1) as f32;
    let base = (630.0 / span).clamp(1.0, 36.0).min(4900.0 / extent);
    let scale = |z| (base * 2f32.powi(z)).min(72.0);
    t.day_width = scale(zoom);
    t.can_in = zoom < 2 && scale(zoom + 1) > t.day_width;
    t.can_out = zoom > -2;
    let pad = (780.0 / t.day_width).ceil() as i32;
    t.origin = (first.min(now) - pad).max(1);
    let limit = NaiveDate::from_ymd_opt(9999, 12, 31)
        .unwrap()
        .num_days_from_ce();
    t.days = (last.max(now) + pad).min(limit) - t.origin + 1;
    t.today = now - t.origin;
    t.focus_day = if span * t.day_width < 760.0 {
        first + (last - first) / 2
    } else if (first..=last).contains(&now) {
        now
    } else {
        first
    } - t.origin;
    for c in cards.iter_mut().filter(|c| c.dated) {
        c.day -= t.origin;
    }
    axis(&mut t);
    t
}
