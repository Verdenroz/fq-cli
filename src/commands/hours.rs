use crate::error::Result;
use crate::output;
use clap::Parser;
use finance_query::{MarketState, finance};

#[derive(Parser)]
pub struct HoursArgs {
    /// Region code (e.g., US, JP, GB). Defaults to US.
    #[arg(short, long)]
    region: Option<String>,
}

pub async fn execute(args: HoursArgs) -> Result<()> {
    let region = args.region.as_deref().and_then(|s| s.parse().ok());
    let hours = finance::hours(region).await?;

    if hours.markets.is_empty() {
        output::print_info("No market hours data available");
        return Ok(());
    }

    output::print_success(&format!("Market Hours ({} markets)", hours.markets.len()));
    println!();

    // Header
    println!(
        "{:<15} {:<25} {:<10} {:<20} {:<20}",
        "Market", "Name", "Status", "Open", "Close"
    );
    println!("{}", "-".repeat(95));

    // Data rows
    for market in &hours.markets {
        let status_display = match market.status {
            MarketState::Regular => "🟢 OPEN".to_string(),
            MarketState::Closed => "🔴 CLOSED".to_string(),
            _ => market.status.to_string().to_lowercase(),
        };

        let tz = market
            .timezone
            .as_deref()
            .and_then(|name| name.parse::<chrono_tz::Tz>().ok())
            .unwrap_or(chrono_tz::UTC);

        let open_time = market
            .open
            .and_then(|ts| parse_time_short(ts, tz))
            .unwrap_or_else(|| "N/A".to_string());

        let close_time = market
            .close
            .and_then(|ts| parse_time_short(ts, tz))
            .unwrap_or_else(|| "N/A".to_string());

        println!(
            "{:<15} {:<25} {:<10} {:<20} {:<20}",
            market.id,
            truncate(&market.name, 25),
            status_display,
            open_time,
            close_time
        );
    }

    Ok(())
}

/// Format epoch seconds as time only in the market's timezone
fn parse_time_short(ts: i64, tz: chrono_tz::Tz) -> Option<String> {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&tz).format("%H:%M %Z").to_string())
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() > max_len {
        format!("{}...", &s[..max_len - 3])
    } else {
        s.to_string()
    }
}
