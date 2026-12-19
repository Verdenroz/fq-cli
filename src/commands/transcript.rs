use crate::error::{CliError, Result};
use crate::output;
use clap::Parser;
use finance_query::FiscalQuarter;
use finance_query::finance;

#[derive(Parser)]
pub struct TranscriptArgs {
    /// Stock symbol to get earnings transcript for
    #[arg(required = true)]
    symbol: String,

    /// Fiscal quarter (Q1, Q2, Q3, Q4). If not specified, gets latest.
    #[arg(short, long)]
    quarter: Option<String>,

    /// Fiscal year. If not specified, gets latest.
    #[arg(short, long)]
    year: Option<i32>,

    /// Show full transcript text
    #[arg(short, long)]
    full: bool,

    /// Number of lines to preview (if not showing full)
    #[arg(short, long, default_value = "20")]
    preview: usize,
}

pub async fn execute(args: TranscriptArgs) -> Result<()> {
    let quarter = args
        .quarter
        .as_deref()
        .map(|q| {
            q.parse::<FiscalQuarter>()
                .map_err(|e| CliError::InvalidArgument(e.to_string()))
        })
        .transpose()?;
    let transcript = finance::yahoo_transcript(&args.symbol, quarter, args.year).await?;

    // Print metadata
    output::print_success(&format!(
        "Earnings Transcript: {} {} {}",
        args.symbol,
        transcript
            .quarter
            .map_or_else(|| "N/A".to_string(), |q| q.to_string()),
        transcript
            .year
            .map_or_else(|| "N/A".to_string(), |y| y.to_string())
    ));
    println!();

    let date = transcript
        .date
        .map_or_else(|| "N/A".to_string(), |d| d.to_string());

    println!("Date:  {}", date);
    println!("Title: {}", transcript.title.as_deref().unwrap_or("N/A"));
    println!();

    // Print transcript
    let text = &transcript.text;
    if text.is_empty() {
        output::print_info("No transcript text available");
        return Ok(());
    }

    if args.full {
        println!("{}", text);
    } else {
        // Show preview
        let lines: Vec<&str> = text.lines().take(args.preview).collect();
        for line in lines {
            println!("{}", line);
        }

        let total_lines = text.lines().count();
        if total_lines > args.preview {
            println!();
            println!(
                "... {} more lines (use --full to see complete transcript)",
                total_lines - args.preview
            );
        }
    }

    Ok(())
}
