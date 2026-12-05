//! `crawl usage` and `crawl requests`: the dashboard's own numbers, by day, domain or request.

use jiff::civil::Date;
use jiff::tz::Offset;
use reqwest::Method;

use crate::api::{self, Client};
use crate::app::{self, call, show};
use crate::args::RangeArgs;
use crate::codes::Exit;
use crate::problem::Problem;
use crate::report::grouped;
use crate::session::Session;
use crate::table::{self, Align};
use crate::wire::{DailyUsage, DomainUsage, RecentRequests, Tally};

/// The most days one usage read may span.
pub const MAX_USAGE_DAYS: u32 = 366;
const TALLY_COLUMNS: [(&str, Align); 4] = [
    ("REQUESTS", Align::Right),
    ("OK", Align::Right),
    ("FAILED", Align::Right),
    ("CREDITS", Align::Right),
];

/// `from` and `to` dates: the days given, or the last `days` up to today (UTC).
pub fn range(args: &RangeArgs, today: Date) -> Result<(Date, Date), Problem> {
    let day = |text: &str| {
        text.parse::<Date>()
            .map_err(|_| Problem::usage(format!("`{text}` is not a day like 2026-01-31")))
    };
    let (from, to) = match (&args.from, &args.to) {
        (Some(from), Some(to)) => (day(from)?, day(to)?),
        _ => {
            let back = jiff::Span::new().days(i64::from(args.days) - 1);
            let from = today
                .checked_sub(back)
                .map_err(|_| Problem::usage("--days reaches before the calendar"))?;
            (from, today)
        }
    };
    if from > to {
        return Err(Problem::usage("--from comes after --to"));
    }
    let days = from
        .until(to)
        .map_or(i64::MAX, |span| i64::from(span.get_days()))
        + 1;
    if days > i64::from(MAX_USAGE_DAYS) {
        return Err(Problem::usage(format!(
            "--from to --to spans {days} days; the most is {MAX_USAGE_DAYS}."
        )));
    }
    Ok((from, to))
}

pub fn today() -> Date {
    Offset::UTC.to_datetime(jiff::Timestamp::now()).date()
}

pub async fn usage(session: &Session, args: &RangeArgs, by_domain: bool) -> Exit {
    let action = "read your usage";
    let result = async {
        let (from, to) = range(args, today())?;
        let (_, client, _) = session.account_client()?;
        let kind = if by_domain { "domains" } else { "daily" };
        let value = get(&client, &format!("/usage/{kind}?from={from}&to={to}")).await?;
        if by_domain {
            show(session, value, |usage: DomainUsage| {
                let rows = usage
                    .domains
                    .iter()
                    .map(|row| (domain_cell(&row.domain), &row.tally));
                print_tallies("DOMAIN", rows);
            })
        } else {
            show(session, value, |usage: DailyUsage| {
                let rows = usage.days.iter().map(|row| (row.day.clone(), &row.tally));
                print_tallies("DAY", rows);
            })
        }
    }
    .await;
    app::finish(session, action, result)
}

fn domain_cell(domain: &str) -> String {
    if domain.is_empty() {
        "(invalid)".to_owned()
    } else {
        domain.to_owned()
    }
}

fn print_tallies<'a>(first: &str, rows: impl Iterator<Item = (String, &'a Tally)>) {
    let mut total = [0u64; 4];
    let mut lines: Vec<Vec<String>> = Vec::new();
    for (name, tally) in rows {
        let numbers = [
            tally.requests,
            tally.successes,
            tally.failures,
            tally.credits,
        ];
        for (sum, number) in total.iter_mut().zip(numbers) {
            *sum += number;
        }
        lines.push(std::iter::once(name).chain(numbers.map(grouped)).collect());
    }
    lines.push(
        std::iter::once("TOTAL".to_owned())
            .chain(total.map(grouped))
            .collect(),
    );
    let columns: Vec<(&str, Align)> = std::iter::once((first, Align::Left))
        .chain(TALLY_COLUMNS)
        .collect();
    table::print(&columns, &lines);
}

pub async fn requests(session: &Session, args: &RangeArgs, limit: u32) -> Exit {
    let action = "read your requests";
    let result = async {
        let (from, to) = range(args, today())?;
        let (_, client, _) = session.account_client()?;
        let value = get(
            &client,
            &format!("/usage/requests?from={from}&to={to}&limit={limit}"),
        )
        .await?;
        show(session, value, |recent: RecentRequests| {
            let rows: Vec<Vec<String>> = recent
                .requests
                .iter()
                .map(|request| {
                    vec![
                        table::when(&request.created_at),
                        domain_cell(&request.domain),
                        request.code.clone(),
                        grouped(request.credits),
                        grouped(request.ms),
                        request.request_id.clone(),
                    ]
                })
                .collect();
            table::print(
                &[
                    ("TIME (UTC)", Align::Left),
                    ("DOMAIN", Align::Left),
                    ("CODE", Align::Left),
                    ("CREDITS", Align::Right),
                    ("MS", Align::Right),
                    ("REQUEST", Align::Left),
                ],
                &rows,
            );
        })
    }
    .await;
    app::finish(session, action, result)
}

async fn get(client: &Client, path: &str) -> Result<serde_json::Value, Problem> {
    call(client, Method::GET, path, None, api::READ).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(days: u32, from: Option<&str>, to: Option<&str>) -> RangeArgs {
        RangeArgs {
            days,
            from: from.map(str::to_owned),
            to: to.map(str::to_owned),
        }
    }

    #[test]
    fn the_last_days_end_today_and_given_days_are_kept() {
        let today: Date = "2026-03-05".parse().unwrap();
        let day = |text: &str| text.parse::<Date>().unwrap();

        assert_eq!(
            range(&args(7, None, None), today).unwrap(),
            (day("2026-02-27"), today)
        );
        assert_eq!(range(&args(1, None, None), today).unwrap(), (today, today));
        assert_eq!(
            range(&args(7, Some("2026-01-01"), Some("2026-01-31")), today).unwrap(),
            (day("2026-01-01"), day("2026-01-31"))
        );
        assert!(range(&args(7, Some("2026-02-01"), Some("2026-01-01")), today).is_err());
        assert!(range(&args(7, Some("01/02/2026"), Some("2026-01-01")), today).is_err());
        assert!(range(&args(366, None, None), today).is_ok());
        assert!(range(&args(7, Some("2025-01-01"), Some("2025-12-31")), today).is_ok());
        assert!(range(&args(7, Some("2024-01-01"), Some("2024-12-31")), today).is_ok());
        let over = range(&args(7, Some("2024-01-01"), Some("2025-01-01")), today).unwrap_err();
        assert_eq!(over.exit(), Exit::Usage);
        assert!(over.message.contains("367 days"), "{}", over.message);
    }
}
