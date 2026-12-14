//! Compare successful local receipts without opening the bot or its lock.
use super::{Error, Result, identifier, status, storage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_REFERENCE: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    date: String,
    items: BTreeSet<String>,
    artifacts: u64,
}

#[derive(Default)]
struct Coverage {
    reference: Option<Reference>,
    items: BTreeSet<String>,
    artifact: bool,
    incomplete: bool,
}

#[derive(Serialize)]
pub struct Comparison {
    days: Vec<Day>,
}

impl Comparison {
    pub fn matches(&self) -> bool {
        self.days.iter().all(|day| day.matches)
    }
}

#[derive(Serialize)]
struct Day {
    date: String,
    matched: Option<usize>,
    missing: Option<usize>,
    extra: Option<usize>,
    reference_artifacts: Option<u64>,
    actual_artifacts: u8,
    #[serde(rename = "match")]
    matches: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

impl Coverage {
    fn report(self, date: String) -> Day {
        let reference_artifacts = self.reference.as_ref().map(|r| r.artifacts);
        let expected = self.reference.map(|r| r.items).unwrap_or_default();
        let matched = self.items.intersection(&expected).count();
        let actual_artifacts = u8::from(self.artifact);
        let reason = if self.incomplete {
            Some("unusable_receipt")
        } else if reference_artifacts.is_none() {
            Some("unlisted_day")
        } else if self.items != expected || reference_artifacts != Some(u64::from(actual_artifacts))
        {
            Some("coverage_mismatch")
        } else {
            None
        };
        Day {
            date,
            matched: (!self.incomplete).then_some(matched),
            missing: (!self.incomplete).then_some(expected.len() - matched),
            extra: (!self.incomplete).then_some(self.items.len() - matched),
            reference_artifacts,
            actual_artifacts,
            matches: reason.is_none(),
            reason,
        }
    }
}

fn offset_seconds(s: &str) -> Result<i64> {
    let [sign @ (b'+' | b'-'), a, b, b':', c, d] = *s.as_bytes() else {
        return Err(Error::InvalidOffset);
    };
    if ![a, b, c, d].iter().all(u8::is_ascii_digit) {
        return Err(Error::InvalidOffset);
    }
    let hours = (a - b'0') * 10 + (b - b'0');
    let minutes = (c - b'0') * 10 + (d - b'0');
    if hours > 23 || minutes > 59 {
        return Err(Error::InvalidOffset);
    }
    let seconds = i64::from(hours) * 3600 + i64::from(minutes) * 60;
    Ok(if sign == b'-' { -seconds } else { seconds })
}

// Signed Euclidean division also handles a negative offset on the Unix epoch.
// Gregorian dates repeat every 400 years (146097 days).
fn local_date(at: u64, offset: i64) -> Result<String> {
    let days = (i128::from(at) + i128::from(offset)).div_euclid(86400);
    if days < 0 {
        return Ok("1969-12-31".into());
    }
    let mut year = 1970 + days / 146097 * 400;
    let mut day = days % 146097;
    while year <= 9999 {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let feb = if leap { 29 } else { 28 };
        let length = 337 + feb;
        if day < length {
            for (month, count) in [31, feb, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
                .into_iter()
                .enumerate()
            {
                if day < count {
                    return Ok(format!("{year:04}-{:02}-{:02}", month + 1, day + 1));
                }
                day -= count;
            }
        }
        day -= length;
        year += 1;
    }
    Err(Error::StateUnavailable)
}

fn read_reference(root: &Path, path: &Path) -> Result<BTreeMap<String, Coverage>> {
    storage::validate_relative(path)?;
    let file = storage::checked(root, path)?;
    let text = storage::read_text(&file, MAX_REFERENCE).map_err(|_| Error::InvalidReference)?;
    let mut days = BTreeMap::new();
    for line in text.lines() {
        // Serde also accepts positional arrays for structs. JSONL requires named fields.
        if !line.trim_start().starts_with('{') {
            return Err(Error::InvalidReference);
        }
        let row: Reference = serde_json::from_str(line).map_err(|_| Error::InvalidReference)?;
        let date = row
            .date
            .parse::<toml::value::Datetime>()
            .map_err(|_| Error::InvalidReference)?;
        if row.date.len() != 10
            || date.date.is_none_or(|d| d.year == 0)
            || row
                .items
                .iter()
                .any(|item| storage::validate_relative(Path::new(item)).is_err())
        {
            return Err(Error::InvalidReference);
        }
        let key = row.date.clone();
        let coverage = Coverage {
            reference: Some(row),
            ..Coverage::default()
        };
        if days.insert(key, coverage).is_some() {
            return Err(Error::InvalidReference);
        }
    }
    Ok(days)
}

pub fn compare(root: &Path, id: &str, reference: &Path, offset: &str) -> Result<Comparison> {
    let offset = offset_seconds(offset)?;
    if !identifier(id) {
        return Err(Error::InvalidDeclaration);
    }
    let mut days = read_reference(root, reference)?;
    let first = days.keys().next().ok_or(Error::InvalidReference)?.clone();
    let last = days
        .keys()
        .next_back()
        .ok_or(Error::InvalidReference)?
        .clone();
    status::visit_runs(root, Some(id), None, |_, run| {
        if run.status != "success" {
            return Ok(());
        }
        let date = local_date(run.at, offset)?;
        if date < first || date > last {
            return Ok(());
        }
        let day = days.entry(date).or_default();
        if let Some(hash) = run.artifact_sha256 {
            let valid = status::hash(&hash);
            day.incomplete |= !valid;
            day.artifact |= valid;
        }
        if let Some(items) = run.items {
            day.incomplete |= items.len() > storage::MAX_ENTRIES
                || items
                    .iter()
                    .any(|item| storage::validate_relative(Path::new(item)).is_err());
            day.items.extend(items);
        } else {
            day.incomplete = true;
        }
        Ok(())
    })?;
    Ok(Comparison {
        days: days
            .into_iter()
            .map(|(date, day)| day.report(date))
            .collect(),
    })
}
