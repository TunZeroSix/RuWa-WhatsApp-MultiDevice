//! Messages sent later, once or repeatedly.

use crate::{
    app::App,
    content::hex,
    device::Device,
    error::{ApiError, Result},
    media::File,
    ops::{self, Args, Reply},
    store::{Schedule, now, rfc3339},
};
use chrono::{Datelike, Days, Months, NaiveDate, NaiveTime, TimeDelta, TimeZone, Timelike};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

const MAX_ATTEMPTS: u32 = 10;
const KINDS: [&str; 11] = ["text", "image", "file", "video", "audio", "sticker", "contact", "link", "location", "poll", "forward"];
const FIELDS: [&str; 7] = ["scheduled_at", "timezone", "recurrence", "weekdays", "day_of_month", "end_at", "occurrence_limit"];

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Spec {
    scheduled_at: i64,
    timezone: Tz,
    recurrence: String,
    weekdays: Vec<u32>,
    day_of_month: u32,
    end_at: Option<i64>,
    occurrence_limit: u32,
}

fn parse(args: &Args, at: i64) -> Result<Spec> {
    let bad = |text: &str| ApiError::invalid(text);
    let time = |key: &str| args.time(key).map_err(|_| ApiError::invalid(format!("{key} must be an RFC3339 timestamp")));
    let zone = args.opt("timezone")?;
    if zone.trim().is_empty() {
        return Err(bad("timezone is required for scheduled sends"));
    }
    let timezone = zone.trim().parse().map_err(|_| bad("timezone must be a valid IANA timezone"))?;
    let scheduled_at = time("scheduled_at")?.ok_or_else(|| bad("scheduled_at must be an RFC3339 timestamp"))?;
    if scheduled_at <= at {
        return Err(bad("scheduled_at must be in the future"));
    }
    let recurrence = match args.opt("recurrence")?.trim().to_lowercase() {
        r if r.is_empty() => "once".to_owned(),
        r => r,
    };
    if !["once", "daily", "weekly", "monthly"].contains(&recurrence.as_str()) {
        return Err(bad("recurrence must be once, daily, weekly, or monthly"));
    }
    let wrong_day = || bad("weekdays must contain unique values from 0 to 6");
    let mut weekdays = Vec::new();
    for day in args.list("weekdays")? {
        let day: u32 = day.parse().map_err(|_| wrong_day())?;
        if day > 6 || weekdays.contains(&day) {
            return Err(wrong_day());
        }
        weekdays.push(day);
    }
    let day_of_month = args.int("day_of_month")?.unwrap_or(0);
    if recurrence == "once" && (!weekdays.is_empty() || day_of_month != 0) {
        return Err(bad("weekly and monthly recurrence fields require a recurring schedule"));
    }
    if recurrence == "weekly" && weekdays.is_empty() {
        return Err(bad("weekdays are required for weekly recurrence"));
    }
    if recurrence == "monthly" && !(1..=31).contains(&day_of_month) {
        return Err(bad("day_of_month must be between 1 and 31 for monthly recurrence"));
    }
    if recurrence != "monthly" && day_of_month != 0 {
        return Err(bad("day_of_month requires monthly recurrence"));
    }
    let end_at = time("end_at")?;
    if end_at.is_some_and(|end| end <= scheduled_at) {
        return Err(bad("end_at must be after scheduled_at"));
    }
    let limit = args.int("occurrence_limit")?.unwrap_or(0);
    if limit < 0 {
        return Err(bad("occurrence_limit cannot be negative"));
    }
    if recurrence == "once" && limit > 1 {
        return Err(bad("occurrence_limit must be 1 or omitted for one-time sends"));
    }
    let occurrence_limit = u32::try_from(limit).map_err(|_| bad("occurrence_limit is too large"))?;
    Ok(Spec { scheduled_at, timezone, recurrence, weekdays, day_of_month: day_of_month as u32, end_at, occurrence_limit })
}

/// The same clock time on another day. A time skipped by a clock change moves to right after it.
fn on(day: NaiveDate, time: NaiveTime, tz: Tz) -> i64 {
    let mut local = day.and_time(time);
    loop {
        if let Some(found) = tz.from_local_datetime(&local).earliest() {
            return found.timestamp();
        }
        local += TimeDelta::hours(1);
    }
}

/// First repetition after `after`, or None when the series is over.
fn next(spec: &Spec, after: i64) -> Option<i64> {
    let local = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).map(|t| t.with_timezone(&spec.timezone));
    let (today, start) = (local(after)?.date_naive(), local(spec.scheduled_at)?);
    let time = NaiveTime::from_hms_opt(start.hour(), start.minute(), start.second())?;
    let days: Vec<NaiveDate> = match spec.recurrence.as_str() {
        "daily" => (0..=2).filter_map(|n| today.checked_add_days(Days::new(n))).collect(),
        "weekly" => (0..=7)
            .filter_map(|n| today.checked_add_days(Days::new(n)))
            .filter(|d| spec.weekdays.contains(&d.weekday().num_days_from_sunday()))
            .collect(),
        "monthly" => (0..=24)
            .filter_map(|n| {
                let first = today.with_day(1)?.checked_add_months(Months::new(n))?;
                // Day 31 in a shorter month means its last day.
                (0..4).find_map(|less| first.with_day(spec.day_of_month - less))
            })
            .collect(),
        _ => Vec::new(),
    };
    days.into_iter().map(|day| on(day, time, spec.timezone)).find(|at| *at > after).filter(|at| spec.end_at.is_none_or(|end| *at <= end))
}

fn next_run(job: &Schedule, count: u32) -> Option<i64> {
    let spec: Spec = serde_json::from_str(&job.spec).ok()?;
    if spec.occurrence_limit > 0 && count >= spec.occurrence_limit {
        return None;
    }
    next(&spec, now())
}

// ---- files kept until a message is due ----

fn account_dir(app: &App, device_id: &str) -> PathBuf {
    app.cfg.storage_dir().join("scheduled").join(hex(device_id.as_bytes()))
}

fn job_dir(app: &App, job: &Schedule) -> PathBuf {
    account_dir(app, &job.device_id).join(&job.id)
}

fn remove_dir(path: PathBuf) {
    if let Err(err) = std::fs::remove_dir_all(&path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("could not remove queued files: {err}");
    }
}

pub fn remove_account_files(app: &App, device_id: &str) {
    remove_dir(account_dir(app, device_id));
}

fn restore(app: &App, job: &Schedule) -> Result<Args> {
    let saved: Value = serde_json::from_str(&job.payload)?;
    let mut args = Args::from_json(saved["args"].clone());
    for (field, info) in saved["files"].as_object().into_iter().flatten() {
        let data = std::fs::read(job_dir(app, job).join(field)).map_err(|_| ApiError::invalid("the attached file is missing"))?;
        let text = |key: &str| info[key].as_str().unwrap_or_default().to_owned();
        args.files.insert(field.clone(), File { name: text("name"), mime: text("mime"), data: data.into() });
    }
    args.message_id = Some(job.message_id.clone());
    Ok(args)
}

// ---- actions ----

/// Queues a message that was already checked.
pub fn create(app: &App, dev: &Device, op: &str, args: &Args) -> Result<Reply> {
    let mut map = args.map.clone();
    if args.opt("timezone")?.trim().is_empty() {
        map.insert("timezone".into(), json!(app.settings().timezone));
    }
    let spec = parse(&Args { map: map.clone(), ..Default::default() }, now())?;
    map.retain(|key, _| !FIELDS.contains(&key.as_str()));
    let files: BTreeMap<&String, Value> = args.files.iter().map(|(field, f)| (field, json!({"name": f.name, "mime": f.mime}))).collect();
    let job = Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        device_id: dev.id.clone(),
        op: op.into(),
        phone: args.str("phone")?,
        summary: ops::send::summary(op, args)?.chars().take(500).collect(),
        payload: json!({"args": map, "files": files}).to_string(),
        spec: json!(spec).to_string(),
        status: "active".into(),
        next_run_at: Some(spec.scheduled_at),
        occurrence_count: 0,
        attempts: 0,
        message_id: String::new(),
        last_run_at: None,
        last_message_id: String::new(),
        last_error: String::new(),
        created_at: now(),
        updated_at: now(),
    };
    let dir = job_dir(app, &job);
    let save = || -> Result<()> {
        if !args.files.is_empty() {
            std::fs::create_dir_all(&dir)?;
            for (field, file) in &args.files {
                std::fs::write(dir.join(field), &file.data)?;
            }
        }
        app.store.add_schedule(&job)
    };
    if let Err(err) = save() {
        remove_dir(dir);
        return Err(err);
    }
    app.notify(&dev.id, "SCHEDULES_UPDATED", "Message scheduled", json!({"schedule_id": job.id}));
    let at = rfc3339(spec.scheduled_at);
    Ok(Reply::new("Message scheduled", json!({"status": "scheduled", "schedule_id": job.id, "scheduled_at": at, "next_run_at": at})))
}

fn view(job: &Schedule) -> Value {
    let mut out = Map::new();
    let spec: Value = serde_json::from_str(&job.spec).unwrap_or_default();
    for (key, value) in [
        ("id", json!(job.id)),
        ("message_type", json!(job.op)),
        ("phone", json!(job.phone)),
        ("summary", json!(job.summary)),
        ("status", json!(job.status)),
        ("scheduled_at", json!(spec["scheduled_at"].as_i64().map(rfc3339))),
        ("next_run_at", json!(job.next_run_at.map(rfc3339))),
        ("timezone", spec["timezone"].clone()),
        ("recurrence", spec["recurrence"].clone()),
        ("weekdays", spec["weekdays"].clone()),
        ("day_of_month", spec["day_of_month"].clone()),
        ("end_at", json!(spec["end_at"].as_i64().map(rfc3339))),
        ("occurrence_limit", spec["occurrence_limit"].clone()),
        ("last_run_at", json!(job.last_run_at.map(rfc3339))),
        ("last_message_id", json!(job.last_message_id)),
        ("last_error", json!(job.last_error)),
    ] {
        let empty = value.is_null() || value == json!("") || value == json!(0) || value == json!([]);
        if !empty {
            out.insert(key.into(), value);
        }
    }
    out.insert("occurrence_count".into(), json!(job.occurrence_count));
    out.insert("attempts".into(), json!(job.attempts));
    out.insert("created_at".into(), json!(rfc3339(job.created_at)));
    out.insert("updated_at".into(), json!(rfc3339(job.updated_at)));
    Value::Object(out)
}

pub fn run(app: &Arc<App>, dev: &Arc<Device>, action: &str, args: &Args) -> Result<Reply> {
    if action == "list" {
        let (status, kind) = (args.opt("status")?, args.opt("message_type")?);
        if !["", "active", "running", "paused", "completed", "failed", "cancelled"].contains(&status.as_str()) {
            return Err(ApiError::invalid("status: must be a valid value."));
        }
        if !kind.is_empty() && !KINDS.contains(&kind.as_str()) {
            return Err(ApiError::invalid("message_type: must be a valid value."));
        }
        let (limit, offset) = args.page()?;
        let (jobs, total) = app.store.schedules(&dev.id, &status, &args.opt("search")?, &kind, limit, offset)?;
        return Ok(Reply::new("Schedules fetched", ops::page(jobs.iter().map(view).collect(), limit, offset, total)));
    }
    let id = args.str("schedule_id")?;
    let mut job = app.store.schedule(&dev.id, &id)?.ok_or_else(|| ApiError::not_found("scheduled send not found"))?;
    let from = job.status.clone();
    let (allowed, done): (&[&str], _) = match action {
        "get" => return Ok(Reply::new("Schedule fetched", view(&job))),
        "pause" => (&["active"], "paused"),
        "resume" => (&["paused"], "resumed"),
        "cancel" => (&["active", "paused", "failed"], "cancelled"),
        _ => return Err(ApiError::not_found("unknown schedule action")),
    };
    let refused = || ApiError::invalid(format!("scheduled send cannot be {done} while {from}"));
    if !allowed.contains(&from.as_str()) {
        return Err(refused());
    }
    match action {
        "pause" => job.status = "paused".into(),
        "cancel" => {
            job.status = "cancelled".into();
            job.next_run_at = None;
        }
        _ => {
            job.status = "active".into();
            let repeats = !job.spec.contains("\"once\"");
            if repeats && job.next_run_at.is_none_or(|at| at <= now()) {
                // A repeating message skips what it missed instead of sending it late.
                job.next_run_at = next_run(&job, job.occurrence_count);
                job.message_id.clear();
                job.attempts = 0;
                if job.next_run_at.is_none() {
                    job.status = "completed".into();
                }
            }
        }
    }
    if !app.store.move_schedule(&from, &job)? {
        return Err(refused());
    }
    if matches!(job.status.as_str(), "cancelled" | "completed") {
        remove_dir(job_dir(app, &job));
    }
    app.notify(&dev.id, "SCHEDULES_UPDATED", format!("Schedule {done}"), json!({"schedule_id": id}));
    Ok(Reply::new(format!("Schedule {done}"), view(&job)))
}

// ---- worker ----

/// Sends what is due, until the server stops. One slow account does not hold up the others.
pub async fn work(app: Arc<App>) {
    match app.store.recover_schedules() {
        Ok(0) => {}
        Ok(n) => log::info!("{n} scheduled messages were interrupted by a restart and will be tried again"),
        Err(err) => log::error!("could not recover scheduled messages: {err}"),
    }
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let due = app.store.due_schedules(now()).unwrap_or_else(|err| {
            log::error!("could not read scheduled messages: {err}");
            Vec::new()
        });
        let mut by_account: BTreeMap<String, Vec<Schedule>> = BTreeMap::new();
        for mut job in due {
            job.status = "running".into();
            if app.store.move_schedule("active", &job).unwrap_or(false) {
                by_account.entry(job.device_id.clone()).or_default().push(job);
            }
        }
        for jobs in by_account.into_values() {
            let app = app.clone();
            tokio::spawn(async move {
                for job in jobs {
                    let (device_id, id) = (job.device_id.clone(), job.id.clone());
                    if let Err(err) = process(&app, job).await {
                        log::error!("{device_id}: could not save the outcome of scheduled message {id}: {err}");
                    }
                    app.notify(&device_id, "SCHEDULES_UPDATED", "Schedule updated", json!({"schedule_id": id}));
                }
            });
        }
    }
}

async fn process(app: &Arc<App>, mut job: Schedule) -> Result<()> {
    let spec: Spec = serde_json::from_str(&job.spec)?;
    if spec.end_at.is_some_and(|end| now() > end) {
        return finish(app, job, "completed", None);
    }
    let dev = match app.device(&job.device_id) {
        Ok(dev) if dev.ready().is_ok() => dev,
        _ => {
            // Waiting for the account to come back costs no attempt.
            job.last_error = "device is offline".into();
            return finish(app, job, "active", Some(now() + 30));
        }
    };
    if job.message_id.is_empty() {
        job.message_id = format!("3EB0{}", hex(&uuid::Uuid::new_v4().into_bytes()[..9]).to_uppercase());
        app.store.move_schedule("running", &job)?;
    }
    let sent = async {
        let args = restore(app, &job)?;
        match job.op.as_str() {
            "forward" => ops::message::run(app, &dev, "forward", &args).await,
            kind => ops::send::run(app, &dev, kind, &args).await,
        }
    };
    let sent = tokio::time::timeout(Duration::from_secs(600), sent).await.unwrap_or_else(|_| Err(ApiError::internal("sending took too long")));
    job.last_run_at = Some(now());
    match sent {
        Ok(_) => {
            job.occurrence_count += 1;
            job.last_message_id = std::mem::take(&mut job.message_id);
            job.last_error.clear();
            job.attempts = 0;
            let next = next_run(&job, job.occurrence_count);
            finish(app, job, if next.is_some() { "active" } else { "completed" }, next)
        }
        Err(err) => {
            job.last_error = err.message;
            job.attempts += 1;
            // A request that is wrong now will still be wrong in a minute.
            if matches!(err.code, "VALIDATION_ERROR" | "INVALID_JID") {
                return finish(app, job, "failed", None);
            }
            if job.attempts < MAX_ATTEMPTS {
                let wait = (15 << (job.attempts - 1).min(8)).min(300);
                return finish(app, job, "active", Some(now() + wait));
            }
            job.message_id.clear();
            let next = next_run(&job, job.occurrence_count);
            if next.is_some() {
                job.attempts = 0;
            }
            finish(app, job, if next.is_some() { "active" } else { "failed" }, next)
        }
    }
}

fn finish(app: &App, mut job: Schedule, status: &str, next: Option<i64>) -> Result<()> {
    job.status = status.into();
    job.next_run_at = next;
    let saved = app.store.move_schedule("running", &job)?;
    if saved && next.is_none() {
        remove_dir(job_dir(app, &job));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(text).unwrap().timestamp()
    }

    fn spec(value: Value) -> Spec {
        parse(&Args::from_json(value), 0).unwrap()
    }

    #[test]
    fn repeats_keep_the_local_clock_time() {
        let daily = spec(json!({"scheduled_at": "2026-03-07T02:30:00-05:00", "timezone": "America/New_York", "recurrence": "daily"}));
        // 02:30 does not exist on 8 March; the message goes out right after the gap.
        assert_eq!(next(&daily, at("2026-03-07T02:30:00-05:00")), Some(at("2026-03-08T03:30:00-04:00")));
        assert_eq!(next(&daily, at("2026-03-08T03:30:00-04:00")), Some(at("2026-03-09T02:30:00-04:00")));

        let weekly = spec(json!({"scheduled_at": "2026-01-05T09:00:00+07:00", "timezone": "Asia/Jakarta", "recurrence": "weekly", "weekdays": [1, 5]}));
        assert_eq!(next(&weekly, at("2026-01-05T09:00:00+07:00")), Some(at("2026-01-09T09:00:00+07:00")));
        assert_eq!(next(&weekly, at("2026-01-09T09:00:00+07:00")), Some(at("2026-01-12T09:00:00+07:00")));

        let monthly = spec(json!({"scheduled_at": "2026-01-31T09:00:00Z", "timezone": "UTC", "recurrence": "monthly", "day_of_month": 31, "end_at": "2026-04-01T00:00:00Z"}));
        assert_eq!(next(&monthly, at("2026-01-31T09:00:00Z")), Some(at("2026-02-28T09:00:00Z")));
        assert_eq!(next(&monthly, at("2026-02-28T09:00:00Z")), Some(at("2026-03-31T09:00:00Z")));
        assert_eq!(next(&monthly, at("2026-03-31T09:00:00Z")), None);
    }

    #[test]
    fn refuses_impossible_schedules() {
        let base = json!({"scheduled_at": "2030-01-01T00:00:00Z", "timezone": "UTC"});
        for (extra, want) in [
            (json!({"timezone": "Mars/Base"}), "IANA"),
            (json!({"scheduled_at": "tomorrow"}), "RFC3339"),
            (json!({"scheduled_at": "2001-01-01T00:00:00Z"}), "future"),
            (json!({"recurrence": "weekly"}), "weekdays are required"),
            (json!({"recurrence": "weekly", "weekdays": [1, 1]}), "unique"),
            (json!({"recurrence": "daily", "day_of_month": 3}), "requires monthly"),
            (json!({"end_at": "2029-01-01T00:00:00Z"}), "after scheduled_at"),
            (json!({"occurrence_limit": 2}), "one-time"),
        ] {
            let mut map = base.as_object().unwrap().clone();
            map.extend(extra.as_object().unwrap().clone());
            let err = parse(&Args { map, ..Default::default() }, at("2026-01-01T00:00:00Z")).unwrap_err();
            assert!(err.message.contains(want), "{extra}: {err}");
        }
    }
}
