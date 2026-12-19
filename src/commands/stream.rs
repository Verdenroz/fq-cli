use crate::error::Result;
use crate::output;
use clap::Parser;
use colored::Colorize;
use finance_query::streaming::{MarketHoursType, PriceStream};
use futures::StreamExt;

#[derive(Parser)]
pub struct StreamArgs {
    /// Stock symbols to stream prices for (e.g., AAPL MSFT TSLA)
    #[arg(required = true)]
    symbols: Vec<String>,
}

pub async fn execute(args: StreamArgs) -> Result<()> {
    output::print_info(&format!(
        "Streaming prices for: {}",
        args.symbols.join(", ")
    ));
    output::print_info("Press Ctrl+C to stop");
    println!();

    // Subscribe to price stream
    let mut stream = PriceStream::subscribe(args.symbols.iter().map(|s| s.as_str()))
        .await
        .map_err(|e| crate::error::CliError::Other(e.into()))?;

    // Process price updates as they arrive
    while let Some(update) = stream.next().await {
        let price = update?;
        let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();

        // Color code the change
        let change_str = match price.change {
            Some(change) if change >= 0.0 => format!("+{:.2}", change).green(),
            Some(change) => format!("{:.2}", change).red(),
            None => "-".normal(),
        };

        let change_pct_str = match price.change_percent {
            Some(pct) if pct >= 0.0 => format!("+{:.2}%", pct).green(),
            Some(pct) => format!("{:.2}%", pct).red(),
            None => "-".normal(),
        };

        let market_label = price
            .market_hours
            .map_or_else(|| "-".normal(), format_market_hours);
        println!(
            "{} {} {} {} {} Vol: {} {}",
            timestamp.bright_black(),
            price.symbol.bright_white().bold(),
            price
                .price
                .map_or_else(|| "-".to_string(), |p| format!("${:.2}", p)),
            change_str,
            change_pct_str,
            price
                .day_volume
                .map_or_else(|| "-".to_string(), |v| format_volume(v as i64)),
            market_label
        );
    }

    Ok(())
}

/// Format volume with abbreviations (K, M, B)
fn format_volume(volume: i64) -> String {
    match volume {
        v if v >= 1_000_000_000 => format!("{:.2}B", v as f64 / 1_000_000_000.0),
        v if v >= 1_000_000 => format!("{:.2}M", v as f64 / 1_000_000.0),
        v if v >= 1_000 => format!("{:.2}K", v as f64 / 1_000.0),
        _ => volume.to_string(),
    }
}

/// Format market hours type with colored output
fn format_market_hours(market_hours: MarketHoursType) -> colored::ColoredString {
    match market_hours {
        MarketHoursType::RegularMarket => "Regular".green(),
        MarketHoursType::PreMarket => {
            // Distinguish overnight (8 PM - 4 AM ET) from pre-market (4 AM - 9:30 AM ET)
            if is_overnight_session() {
                "Overnight".cyan()
            } else {
                "Pre-Market".yellow()
            }
        }
        MarketHoursType::PostMarket => "After-Hours".yellow(),
        _ => "Extended".cyan(),
    }
}

/// Check if current time is during overnight trading session (8 PM - 4 AM ET)
fn is_overnight_session() -> bool {
    use chrono::{Timelike, Utc};
    use chrono_tz::America::New_York;

    let now_et = Utc::now().with_timezone(&New_York);
    let hour = now_et.hour();

    // Overnight: 8 PM (20:00) to 4 AM (04:00) ET
    !(4..20).contains(&hour)
}
