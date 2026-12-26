//! Statistics payload builder matching StatsPayloadBuilder.cs wire format.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate};
use serde_json::{Value, json};

use crate::db::{EventRepository, day_string, local_midnight_unix};
use crate::models::{
    AppCategory, DaySummary, LiveSnapshot, MetricsSnapshot, StatsQuery, TrackHeatMap,
};
use crate::settings::MonitorSettings;

const KEYBOARD_OP_KINDS: &[&str] = &["keyDown"];
const KEYBOARD_ACTIVE_KINDS: &[&str] = &["keyDown", "keyUp", "flagsChanged"];
const MOUSE_KINDS: &[&str] = &["leftClick", "rightClick", "scroll"];
const ALL_OP_KINDS: &[&str] = &["keyDown", "leftClick", "rightClick", "scroll"];

pub fn build_stats_payload(
    repository: &EventRepository,
    live: &LiveSnapshot,
    settings: &MonitorSettings,
    query: &StatsQuery,
) -> Result<Value> {
    let today = day_string(Local::now().fixed_offset());
    let selected_day = match query.day.as_deref() {
        Some(d) if !d.trim().is_empty() => d.trim().to_string(),
        _ => today.clone(),
    };
    let grain = normalize_grain(&query.grain);
    let dimension = normalize_dimension(&query.dimension);
    let category_filter = query
        .category
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| AppCategory::parse(s).unwrap_or(AppCategory::Other));

    let (range_start, range_end, start_day, end_day) = range_for_grain(&selected_day, grain);
    let (aligned_start, week_days) = week_grid(&start_day, &end_day, grain);
    let grid_start_day = if grain == "day" {
        start_day.as_str()
    } else {
        aligned_start.as_str()
    };

    let header_day = if grain == "day" {
        selected_day.as_str()
    } else {
        today.as_str()
    };
    let app_seconds = repository.app_seconds_by_day(grid_start_day, &end_day)?;
    let overview = if header_day == live.metrics.day {
        live.metrics.clone()
    } else {
        let summary = repository.day_summary_for(header_day)?;
        let interaction = repository.interaction_seconds(header_day)?;
        MetricsSnapshot::from_summary(&summary, interaction)
    };

    let (op_kinds, active_kinds, include_track) = dimension_kinds(dimension);
    let (hourly_activity, per_day_activity) = if grain == "day" {
        let map = activity_hours(
            repository,
            &selected_day,
            dimension,
            active_kinds,
            include_track,
            category_filter,
        )?;
        (hours_array(&map), Vec::new())
    } else {
        let by_day = activity_days(
            repository,
            &start_day,
            &end_day,
            dimension,
            active_kinds,
            include_track,
            category_filter,
        )?;
        let rows = fill_days(&start_day, &end_day)
            .into_iter()
            .map(|day| {
                let seconds = by_day.get(&day).copied().unwrap_or(0.0);
                json!({ "day": day, "seconds": seconds })
            })
            .collect();
        ([0.0; 24], rows)
    };

    let mut recent7 = Vec::new();
    if grain == "day" {
        let selected_date = parse_day(&selected_day).unwrap_or_else(|| Local::now().date_naive());
        for offset in (0..=6).rev() {
            let day = (selected_date - chrono::Duration::days(offset))
                .format("%Y-%m-%d")
                .to_string();
            let hourly = recent_hourly(repository, &day, dimension, category_filter)?;
            recent7.push(json!({
                "day": day,
                "hourly": hours_array(&hourly)
            }));
        }
    }

    let heat_day_values: BTreeMap<String, f64> = if grain == "day" {
        BTreeMap::new()
    } else {
        match dimension {
            "app" => repository.per_day_app_seconds(grid_start_day, &end_day, category_filter)?,
            "all" => {
                repository.per_day_interaction_seconds(grid_start_day, &end_day, category_filter)?
            }
            _ => heat_from_summaries(
                &repository.day_summaries(grid_start_day, &end_day)?,
                dimension,
            ),
        }
    };

    let (per_minute, per_day_frequency) = if grain == "day" {
        let series = minute_series(repository, &selected_day, dimension, op_kinds)?;
        let pm: Vec<Value> = series
            .into_iter()
            .map(|(minute, count)| json!({ "minute": minute, "count": count }))
            .collect();
        (pm, Vec::new())
    } else {
        let mut counts = if dimension == "app" {
            repository.per_day_session_starts(&start_day, &end_day)?
        } else {
            repository.per_day_operation_counts(&start_day, &end_day, op_kinds)?
        };
        if dimension == "all" {
            for (day, count) in repository.per_day_session_starts(&start_day, &end_day)? {
                *counts.entry(day).or_insert(0) += count;
            }
        }
        let pdf = fill_days(&start_day, &end_day)
            .into_iter()
            .map(|day| {
                let count = counts.get(&day).copied().unwrap_or(0);
                json!({ "day": day, "count": count })
            })
            .collect();
        (Vec::new(), pdf)
    };

    let apps: Vec<Value> = repository
        .app_usage(range_start, range_end)?
        .into_iter()
        .filter(|app| category_filter.is_none_or(|c| app.category == c))
        .map(|app| {
            json!({
                "appName": app.app_name,
                "bundleId": app.bundle_id,
                "category": app.category.as_storage(),
                "categoryLabel": app.category.display_name(),
                "totalSeconds": app.total_seconds
            })
        })
        .collect();

    let key_heat = if grain == "day" && dimension == "keyboard" {
        repository.key_heat(&selected_day, 30)?
    } else {
        Vec::new()
    };

    let points = if grain == "day" {
        repository.track_points(&selected_day)?
    } else {
        Vec::new()
    };
    let screens = TrackHeatMap::fallback_screens(query);
    let track_screens: Vec<TrackHeatMap> = screens
        .iter()
        .map(|screen| TrackHeatMap::from_points(&points, screen))
        .collect();
    let track_heat = track_screens
        .iter()
        .find(|map| map.is_primary)
        .or_else(|| track_screens.first())
        .cloned()
        .unwrap_or(TrackHeatMap {
            name: String::new(),
            is_primary: true,
            sample_count: 0,
            counts: Vec::new(),
            cols: TrackHeatMap::LONG_SIDE,
            rows: 27,
            width: 1920,
            height: 1080,
        });
    let track_sample_count: i32 = track_screens.iter().map(|map| map.sample_count).sum();
    let day_summaries = repository.day_summaries(grid_start_day, &end_day)?;
    let selected_day_interaction = if grain == "day" {
        repository.interaction_seconds(&selected_day)?
    } else {
        0.0
    };

    Ok(json!({
        "snapshot": live,
        "selectedDay": selected_day,
        "grain": grain,
        "dimension": dimension,
        "category": query.category,
        "overview": overview,
        "selectedDayAppSeconds": app_seconds.get(header_day).copied().unwrap_or(0.0),
        "todayAppSeconds": app_seconds.get(&today).copied().unwrap_or(0.0),
        "selectedDayInteraction": selected_day_interaction,
        "hourlyActivity": hourly_activity,
        "perDayActivity": per_day_activity,
        "recent7Hourly": recent7,
        "keyHeat": key_heat,
        "trackHeat": track_heat,
        "trackSampleCount": track_sample_count,
        "trackCounts": track_heat.counts,
        "trackScreens": track_screens,
        "apps": apps,
        "perMinute": per_minute,
        "perDayFrequency": per_day_frequency,
        "heatDayValues": heat_day_values,
        "weekAlignedStart": aligned_start,
        "weekDays": week_days,
        "daySummaries": day_summaries,
        "settings": settings,
    }))
}

pub fn fill_days(start_day: &str, end_day: &str) -> Vec<String> {
    let (Some(mut cursor), Some(end)) = (parse_day(start_day), parse_day(end_day)) else {
        return Vec::new();
    };
    if end < cursor {
        return Vec::new();
    }
    let mut days = Vec::new();
    while cursor <= end {
        days.push(cursor.format("%Y-%m-%d").to_string());
        let Some(next) = cursor.succ_opt() else {
            break;
        };
        cursor = next;
    }
    days
}

pub fn range_for_grain(selected_day: &str, grain: &str) -> (f64, f64, String, String) {
    let selected = parse_day(selected_day).unwrap_or_else(|| Local::now().date_naive());
    let (start_date, end_date) = match grain {
        "month" => {
            let start = NaiveDate::from_ymd_opt(selected.year(), selected.month(), 1)
                .unwrap_or(selected);
            let next_month = if selected.month() == 12 {
                NaiveDate::from_ymd_opt(selected.year() + 1, 1, 1)
            } else {
                NaiveDate::from_ymd_opt(selected.year(), selected.month() + 1, 1)
            };
            let end = next_month
                .and_then(|d| d.pred_opt())
                .unwrap_or(selected);
            (start, end)
        }
        "quarter" => {
            let q_month = ((selected.month() - 1) / 3) * 3 + 1;
            let start = NaiveDate::from_ymd_opt(selected.year(), q_month, 1).unwrap_or(selected);
            let next_q = if q_month + 3 > 12 {
                NaiveDate::from_ymd_opt(selected.year() + 1, 1, 1)
            } else {
                NaiveDate::from_ymd_opt(selected.year(), q_month + 3, 1)
            };
            let end = next_q.and_then(|d| d.pred_opt()).unwrap_or(selected);
            (start, end)
        }
        "year" => {
            let start = NaiveDate::from_ymd_opt(selected.year(), 1, 1).unwrap_or(selected);
            let end = NaiveDate::from_ymd_opt(selected.year(), 12, 31).unwrap_or(selected);
            (start, end)
        }
        _ => (selected, selected),
    };

    let start = local_midnight_unix(start_date);
    let end = end_date
        .succ_opt()
        .map(local_midnight_unix)
        .unwrap_or(start + 86_400.0);
    (
        start,
        end,
        start_date.format("%Y-%m-%d").to_string(),
        end_date.format("%Y-%m-%d").to_string(),
    )
}

pub fn week_grid(start_day: &str, end_day: &str, grain: &str) -> (String, i32) {
    let start = parse_day(start_day).unwrap_or_else(|| Local::now().date_naive());
    let end = parse_day(end_day).unwrap_or(start);
    let aligned = if grain == "day" {
        start
    } else {
        let offset = start.weekday().num_days_from_monday() as i64;
        start - chrono::Duration::days(offset)
    };
    let days = (end - aligned).num_days() as i32 + 1;
    (aligned.format("%Y-%m-%d").to_string(), days)
}

fn activity_hours(
    repository: &EventRepository,
    day: &str,
    dimension: &str,
    active_kinds: &[&str],
    include_track: bool,
    category_filter: Option<AppCategory>,
) -> Result<BTreeMap<i32, f64>> {
    match dimension {
        "keyboard" | "mouse" => {
            repository.hourly_event_active_seconds(day, active_kinds, include_track)
        }
        "app" => repository.hourly_app_seconds(day, category_filter),
        _ => repository.hourly_interaction_seconds(day, category_filter),
    }
}

fn activity_days(
    repository: &EventRepository,
    start_day: &str,
    end_day: &str,
    dimension: &str,
    active_kinds: &[&str],
    include_track: bool,
    category_filter: Option<AppCategory>,
) -> Result<BTreeMap<String, f64>> {
    match dimension {
        "keyboard" | "mouse" => {
            repository.per_day_event_active_seconds(start_day, end_day, active_kinds, include_track)
        }
        "app" => repository.per_day_app_seconds(start_day, end_day, category_filter),
        _ => repository.per_day_interaction_seconds(start_day, end_day, category_filter),
    }
}

fn recent_hourly(
    repository: &EventRepository,
    day: &str,
    dimension: &str,
    category_filter: Option<AppCategory>,
) -> Result<BTreeMap<i32, f64>> {
    match dimension {
        "keyboard" => Ok(repository
            .hourly_counts(day, KEYBOARD_OP_KINDS)?
            .into_iter()
            .map(|(h, c)| (h, c as f64))
            .collect()),
        "mouse" => Ok(repository
            .hourly_counts(day, MOUSE_KINDS)?
            .into_iter()
            .map(|(h, c)| (h, c as f64))
            .collect()),
        "app" => repository.hourly_app_seconds(day, category_filter),
        _ => repository.hourly_interaction_seconds(day, category_filter),
    }
}

fn minute_series(
    repository: &EventRepository,
    day: &str,
    dimension: &str,
    op_kinds: &[&str],
) -> Result<Vec<(i32, i32)>> {
    if dimension == "app" {
        return repository.per_minute_session_starts(day);
    }
    let mut merged: BTreeMap<i32, i32> = BTreeMap::new();
    for (minute, count) in repository.per_minute_counts(day, op_kinds)? {
        *merged.entry(minute).or_insert(0) += count;
    }
    if dimension == "all" {
        for (minute, count) in repository.per_minute_session_starts(day)? {
            *merged.entry(minute).or_insert(0) += count;
        }
    }
    Ok(merged.into_iter().collect())
}

fn heat_from_summaries(
    summaries: &BTreeMap<String, DaySummary>,
    dimension: &str,
) -> BTreeMap<String, f64> {
    summaries
        .iter()
        .map(|(day, summary)| {
            let value = if dimension == "keyboard" {
                summary.key_count as f64
            } else {
                (summary.click_count + summary.scroll_count) as f64
            };
            (day.clone(), value)
        })
        .collect()
}

fn dimension_kinds(dimension: &str) -> (&'static [&'static str], &'static [&'static str], bool) {
    match dimension {
        "keyboard" => (KEYBOARD_OP_KINDS, KEYBOARD_ACTIVE_KINDS, false),
        "mouse" => (MOUSE_KINDS, MOUSE_KINDS, true),
        "app" => (&[], &[], false),
        _ => (ALL_OP_KINDS, &[], false),
    }
}

fn hours_array(map: &BTreeMap<i32, f64>) -> [f64; 24] {
    let mut values = [0.0; 24];
    for (&hour, &value) in map {
        if (0..24).contains(&hour) {
            values[hour as usize] = value;
        }
    }
    values
}

pub fn normalize_grain(grain: &str) -> &'static str {
    match grain.trim().to_lowercase().as_str() {
        "month" | "月" => "month",
        "quarter" | "季" => "quarter",
        "year" | "年" => "year",
        _ => "day",
    }
}

pub fn normalize_dimension(dimension: &str) -> &'static str {
    match dimension.trim().to_lowercase().as_str() {
        "keyboard" | "键盘" => "keyboard",
        "mouse" | "鼠标" => "mouse",
        "app" | "应用" => "app",
        _ => "all",
    }
}

fn parse_day(day: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
}
