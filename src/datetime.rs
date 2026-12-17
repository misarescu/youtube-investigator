//! RFC 3339 at the API boundary. Persist original metadata as supplied.
use std::sync::LazyLock;

use jiff::{
    SignedDuration,
    civil::{Date, DateTime, Time},
    fmt::temporal::DateTimeParser,
};
use regex::Regex;

// A negative offset on December 31, 9999 can put UTC one day past Jiff's
// civil range. This final day sorts after every representable civil date.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum UtcMinute {
    Civil(DateTime),
    JanuaryFirst10000(Time),
}

// Keep seconds separate because Jiff maps leap seconds to :59. The offset is
// always in whole minutes, so :60 sorts between :59.999… and the next minute.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Rfc3339 {
    utc_minute: UtcMinute,
    second: u8,
    nanos: i32,
}

pub(crate) fn parse_rfc3339(input: &str) -> Option<Rfc3339> {
    // Jiff's Temporal grammar also accepts compact dates, missing seconds,
    // basic offsets and zone annotations. None belong in these filters.
    static FORMAT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^([0-9]{4}-[0-9]{2}-[0-9]{2}[Tt ][0-9]{2}:[0-9]{2}:([0-9]{2})",
            r"(?:\.[0-9]+)?)([Zz]|[+−-](?:[01][0-9]|2[0-3]):[0-9]{2})$",
        ))
        .unwrap()
    });
    let parts = FORMAT.captures(input)?;
    // Keep at most nanoseconds, truncating extra digits without rounding.
    const MAX_LOCAL: usize = "2000-01-01T00:00:00.123456789".len();
    let normalized;
    let value = if parts[1].len() > MAX_LOCAL || parts[3].starts_with('−') {
        let local = &parts[1][..parts[1].len().min(MAX_LOCAL)];
        normalized = format!("{local}{}", parts[3].replace('−', "-"));
        &normalized
    } else {
        input
    };
    let parsed = DateTimeParser::new().parse_pieces(value).ok()?;
    let time = parsed.time()?;
    let offset = SignedDuration::from_secs(i64::from(parsed.to_numeric_offset()?.seconds()));
    let local = parsed.date().at(time.hour(), time.minute(), 0, 0);
    let utc_minute = match local.checked_sub(offset) {
        Ok(utc) => UtcMinute::Civil(utc),
        Err(_) if local.date() == Date::MAX => {
            UtcMinute::JanuaryFirst10000(local.time().wrapping_sub(offset))
        }
        Err(_) => return None,
    };
    Some(Rfc3339 {
        utc_minute,
        second: parts[2].parse().ok()?,
        nanos: time.subsec_nanosecond(),
    })
}

impl Rfc3339 {
    /// Retain the wire format's whole groups of three fractional digits.
    pub(crate) fn format_utc(self, suffix: &str) -> String {
        let fraction = match self.nanos {
            0 => String::new(),
            n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
            n if n % 1_000 == 0 => format!(".{:06}", n / 1_000),
            n => format!(".{n:09}"),
        };
        let minute = match self.utc_minute {
            UtcMinute::Civil(dt) => dt.strftime("%FT%H:%M").to_string(),
            UtcMinute::JanuaryFirst10000(t) => t.strftime("+10000-01-01T%H:%M").to_string(),
        };
        format!("{minute}:{:02}{fraction}{suffix}", self.second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderKind, Settings};
    use crate::evidence::Provenance;
    use crate::ingestion::Investigator;
    use crate::providers::{Discovery, pacific_day_and_midnight};
    use crate::sources::{deadlines, iso_micros};
    use jiff::Timestamp;

    #[test]
    fn source_deadlines_are_fixed_width_utc_even_across_dst() {
        let stamp = "2024-02-29T22:30:00.123456999-05:00".parse().unwrap();
        assert_eq!(
            deadlines(&Provenance::new("test"), stamp, true, false),
            (
                Some("2024-03-01T03:30:00.123456+00:00".into()),
                Some("2024-03-26T03:30:00.123456+00:00".into()),
                Some("2024-03-31T03:30:00.123456+00:00".into()),
            )
        );
        assert_eq!(
            iso_micros(Timestamp::UNIX_EPOCH),
            "1970-01-01T00:00:00.000000+00:00"
        );
    }

    #[test]
    fn rfc3339_utc_filters_keep_fractional_groups_and_leap_seconds() {
        for (input, expected) in [
            ("2024-03-01T00:30:00+01:00", "2024-02-29T23:30:00"),
            ("2024-01-01t00:00:00.000z", "2024-01-01T00:00:00"),
            ("2024-01-01 01:00:00.1−03:30", "2024-01-01T04:30:00.100"),
            (
                "2024-01-01T00:00:00.1234-00:00",
                "2024-01-01T00:00:00.123400",
            ),
            (
                "2024-01-01T00:00:00.1234567899Z",
                "2024-01-01T00:00:00.123456789",
            ),
            ("2017-01-01T01:59:60.5+02:00", "2016-12-31T23:59:60.500"),
            ("9999-12-31T23:59:59Z", "9999-12-31T23:59:59"),
            ("9999-12-31T23:59:59-01:00", "+10000-01-01T00:59:59"),
        ] {
            let parsed = parse_rfc3339(input).unwrap();
            assert_eq!(parsed.format_utc("Z"), format!("{expected}Z"));
            assert_eq!(parsed.format_utc("+00:00"), format!("{expected}+00:00"));
        }
        let leap = parse_rfc3339("2016-12-31T23:59:60Z").unwrap();
        assert!(parse_rfc3339("2016-12-31T23:59:59.999999999Z").unwrap() < leap);
        assert!(leap < parse_rfc3339("2017-01-01T00:00:00Z").unwrap());
    }

    #[test]
    fn rfc3339_rejects_invalid_dates_and_temporal_extensions() {
        for input in [
            "2023-02-29T12:00:00Z",
            "2024-02-29T12:00:00",
            "2024-02-29T12:00Z",
            "20240229T120000Z",
            "2024-02-29T12:00:00+0300",
            "2024-02-29T12:00:00+24:00",
            "2024-02-29T12:00:00-00:60",
            "2024-02-29T12:00:61Z",
            "2024-02-29T12:00:00,1Z",
            "2024-02-29T12:00:001Z",
            "2024-02-29T12:00:00Z[UTC]",
            "2024-02-29T12:00:00Z\n",
        ] {
            assert!(parse_rfc3339(input).is_none(), "{input}");
        }
    }

    #[test]
    fn discovery_compares_instants_and_excludes_the_upper_bound() {
        let dir = tempfile::tempdir().unwrap();
        let app = Investigator::new(Settings {
            evidence_db: dir.path().join("workspace.db"),
            youtube_provider: ProviderKind::Fixture,
            ..Settings::default()
        })
        .unwrap();
        let mut filters: Discovery = serde_json::from_value(serde_json::json!({
            "query": "revenue",
            "published_after": "2025-01-15T07:00:00-05:00",
            "published_before": "2025-01-15T12:00:00.000000001Z"
        }))
        .unwrap();
        let page = app.provider.search(filters.clone(), None).unwrap();
        assert_eq!(page.videos.len(), 1);
        filters.published_before = Some("2025-01-15T14:00:00+02:00".into());
        assert!(filters.validate().is_err());
        filters.published_after = None;
        let page = app.provider.search(filters, None).unwrap();
        assert!(page.videos.is_empty());
    }

    #[test]
    fn pacific_quota_resets_follow_local_midnight_on_short_and_long_days() {
        let epoch = |s: &str| s.parse::<Timestamp>().unwrap().as_second();
        for (day, start, end) in [
            ("2026-03-08", "2026-03-08T08:00:00Z", "2026-03-09T07:00:00Z"),
            ("2026-11-01", "2026-11-01T07:00:00Z", "2026-11-02T08:00:00Z"),
        ] {
            let (start, end) = (epoch(start), epoch(end));
            assert_eq!(pacific_day_and_midnight(start - 1).1, start);
            assert_eq!(pacific_day_and_midnight(start), (day.into(), end));
            assert_eq!(pacific_day_and_midnight(end - 1), (day.into(), end));
            assert_ne!(pacific_day_and_midnight(end).0, day);
        }
    }
}
