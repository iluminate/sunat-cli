mod config;
mod consulta;
mod model;
mod portal;
mod storage;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, NaiveDate};
use clap::{Args, Parser, Subcommand};
use dialoguer::Confirm;

use crate::config::Config;
use crate::consulta::ConsultaError;
use crate::model::{PortalReceipt, Receipt, RetentionMode, parse_retention};
use crate::portal::{Portal, PortalError, Preview};

#[derive(Debug, Parser)]
#[command(
    name = "sunat-cli",
    version,
    about = "Issue and list Peruvian electronic receipts (RHE) through SUNAT"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Work with SUNAT receipts for professional services (RHE)
    Rxh {
        #[command(subcommand)]
        command: RxhCommand,
    },
}

#[derive(Debug, Subcommand)]
enum RxhCommand {
    /// Create or update the local configuration
    Config,
    /// Issue a receipt for professional services
    Emit(EmitArgs),
    /// Update the local database from SUNAT and list this year's receipts
    List,
    /// Show the full detail of one receipt
    Show(ShowArgs),
}

#[derive(Debug, Args)]
struct EmitArgs {
    /// Client RUC (11 digits)
    #[arg(long, value_name = "RUC")]
    ruc: String,

    /// Amount in soles, without withholding
    #[arg(long, value_name = "AMOUNT")]
    amount: f64,

    /// Description of the service
    #[arg(long, value_name = "TEXT")]
    description: String,

    /// Client name; SUNAT fills it in automatically
    #[arg(long, value_name = "NAME")]
    client_name: Option<String>,

    /// Payment method: deposit, bank_draft, transfer, payment_order,
    /// debit_card, credit_card, check, cash, or a code 001-013
    #[arg(long, value_name = "METHOD", default_value = "deposit")]
    payment_method: String,

    /// Withholding: no (default, exempt), auto (8% only above S/ 1,500) or yes
    #[arg(long, value_name = "MODE", default_value = "no")]
    retention: String,

    /// Fill the form and show SUNAT's preview without emitting anything
    #[arg(long)]
    dry_run: bool,

    /// Do not ask for confirmation before emitting
    #[arg(long)]
    yes: bool,

    /// Emit even if the same receipt was already issued today
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Receipt number, for example E001-119
    #[arg(value_name = "NUMBER")]
    number: String,

    /// Print machine-readable JSON
    #[arg(long)]
    json: bool,

    /// Do not contact SUNAT to fill a missing description
    #[arg(long)]
    offline: bool,
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Rxh { command } => match command {
            RxhCommand::Config => {
                config::setup()?;
                Ok(())
            }
            RxhCommand::Emit(args) => emit(args).await,
            RxhCommand::List => list().await,
            RxhCommand::Show(args) => show(args).await,
        },
    }
}

async fn emit(args: EmitArgs) -> Result<()> {
    let config = Config::load()?;
    let receipt = Receipt::new(
        &args.ruc,
        args.client_name.as_deref().unwrap_or_default(),
        &args.description,
        args.amount,
        &args.payment_method,
        parse_retention(&args.retention)?,
    )?;

    print_plan(&receipt);
    if args.dry_run {
        println!(
            "\nDry run: the browser will stop at SUNAT's preview and nothing will be emitted."
        );
    }

    let first_visible = !config.headless;
    match run_attempt(
        &config,
        &receipt,
        args.dry_run,
        args.yes,
        args.force,
        first_visible,
    )
    .await
    {
        Err(PortalError::CaptchaPending) if !first_visible => {
            println!("\nSUNAT asks for a captcha: opening the browser window...");
            run_attempt(&config, &receipt, args.dry_run, args.yes, args.force, true).await?;
        }
        other => other?,
    }
    Ok(())
}

async fn run_attempt(
    config: &Config,
    receipt: &Receipt,
    dry_run: bool,
    yes: bool,
    force: bool,
    visible: bool,
) -> Result<(), PortalError> {
    let mut portal = Portal::open(visible, dry_run).await?;
    let result = attempt(&mut portal, config, receipt, dry_run, yes, force).await;
    // Best effort: keep any fresh SOL session, even if the attempt failed.
    let _ = portal.save_session().await;
    portal.shutdown().await;
    result
}

async fn attempt(
    portal: &mut Portal,
    config: &Config,
    receipt: &Receipt,
    dry_run: bool,
    yes: bool,
    force: bool,
) -> Result<(), PortalError> {
    portal.login(config).await?;
    // Log in to the query module too: the duplicate check and the PDF download
    // reuse those cookies over plain HTTP.
    portal.authorize_query(config).await?;
    portal.save_session().await.map_err(PortalError::Other)?;

    let today = Local::now().date_naive();
    let previous = match consulta::list_range(today, today).await {
        Ok(rows) => Some(rows),
        Err(error) => {
            println!("warning: could not read today's receipts from SUNAT: {error}");
            None
        }
    };
    if previous.is_none() && !force && !dry_run {
        return Err(PortalError::Other(anyhow!(
            "could not check whether this receipt was already issued today; \
             run the command again, or use --force to skip the check"
        )));
    }
    if let Some(rows) = &previous {
        let duplicates: Vec<String> = rows
            .iter()
            .filter(|row| row.status == "issued")
            .filter(|row| row.client_ruc == receipt.ruc)
            .filter(|row| (row.amount - receipt.amount).abs() < 0.01)
            .map(|row| row.number.clone())
            .collect();
        if !duplicates.is_empty() && !force {
            if dry_run {
                println!(
                    "warning: {} to {} for S/ {} was already issued today; \
                     a real emission would be rejected without --force",
                    duplicates.join(", "),
                    receipt.ruc,
                    money(receipt.amount)
                );
            } else {
                return Err(PortalError::Other(anyhow!(
                    "today you already issued {} to {} for S/ {}; use --force to issue another one",
                    duplicates.join(", "),
                    receipt.ruc,
                    money(receipt.amount)
                )));
            }
        }
    }

    let preview = portal.prepare(receipt).await?;
    print_preview(&preview);

    if dry_run {
        let blocked = portal.blocked_snapshot();
        if !blocked.is_empty() {
            println!(
                "\nBlocked {} request(s) that would have emitted the receipt:",
                blocked.len()
            );
            for url in blocked {
                println!("  {url}");
            }
        }
        println!("\nDry run finished: no receipt was emitted.");
        return Ok(());
    }

    if !yes
        && config.confirm
        && !Confirm::new()
            .with_prompt("Issue this receipt in SUNAT now? This cannot be undone")
            .default(false)
            .interact()
            .context("could not read the confirmation")?
    {
        println!("Cancelled. Nothing was emitted.");
        return Ok(());
    }

    let previously_known: Vec<String> = previous
        .unwrap_or_default()
        .into_iter()
        .map(|row| row.number)
        .collect();

    let number = match portal.confirm().await {
        Ok(number) if !number.is_empty() => Some(number),
        Ok(_) => {
            println!("warning: SUNAT did not show the receipt number on the confirmation page");
            None
        }
        Err(error) => {
            println!("warning: {error}");
            None
        }
    };

    // Emitting rotates the SOL cookies; refresh them before the HTTP calls.
    let _ = portal.save_session().await;

    // Never retry blindly after pressing Emitir: check SUNAT first.
    let number = match number {
        Some(number) => number,
        None => match find_just_issued(&previously_known, receipt).await {
            Some(number) => {
                println!("SUNAT confirms receipt {number}.");
                number
            }
            None => {
                if let Err(error) = record(
                    receipt,
                    storage::EmissionRecord {
                        client_name: Some(&preview.client_name),
                        withholding: preview.withholding,
                        net: preview.net,
                        number: None,
                        pdf: None,
                        status: "verify",
                        error: Some("could not confirm emission"),
                    },
                ) {
                    println!("warning: could not record the attempt locally: {error}");
                }
                return Err(PortalError::Other(anyhow!(
                    "pressed Emitir but could not confirm the receipt. Do NOT retry: \
                     run `sunat-cli rxh list` first."
                )));
            }
        },
    };

    let pdf = match consulta::download_pdf(&number).await {
        Ok(path) => Some(path),
        Err(error) => {
            println!("warning: could not download the PDF: {error}");
            None
        }
    };
    if let Err(error) = record(
        receipt,
        storage::EmissionRecord {
            client_name: Some(&preview.client_name),
            withholding: preview.withholding,
            net: preview.net,
            number: Some(&number),
            pdf: pdf.as_deref(),
            status: "issued",
            error: None,
        },
    ) {
        println!("warning: the receipt was emitted but could not be stored locally: {error}");
    }

    println!("\nReceipt {number} issued.");
    match &pdf {
        Some(path) => println!("PDF: {}", path.display()),
        None => {
            println!("PDF: not downloaded; the receipt is recorded, download it later from SUNAT.")
        }
    }
    Ok(())
}

/// Receipts issued today that are not in the list captured before pressing
/// Emitir, matching the client and amount. The highest number is the newest.
async fn find_just_issued(previously_known: &[String], receipt: &Receipt) -> Option<String> {
    let today = Local::now().date_naive();
    let rows = consulta::list_range(today, today).await.ok()?;
    let mut candidates: Vec<(u64, String)> = rows
        .iter()
        .filter(|row| row.status == "issued")
        .filter(|row| !previously_known.iter().any(|known| known == &row.number))
        .filter(|row| row.client_ruc == receipt.ruc)
        .filter(|row| (row.amount - receipt.amount).abs() < 0.01)
        .map(|row| (correlative(&row.number), row.number.clone()))
        .collect();
    candidates.sort_by_key(|(number, _)| *number);
    candidates.pop().map(|(_, number)| number)
}

fn correlative(number: &str) -> u64 {
    number
        .split_once('-')
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0)
}

fn record(receipt: &Receipt, record: storage::EmissionRecord<'_>) -> Result<()> {
    let conn = storage::open()?;
    storage::insert_emitted(&conn, receipt, &record)?;
    Ok(())
}

async fn show(args: ShowArgs) -> Result<()> {
    let number = consulta::normalize_number(&args.number).ok_or_else(|| {
        anyhow!(
            "invalid receipt number '{}' (example: E001-119)",
            args.number
        )
    })?;
    let conn = storage::open()?;
    let mut detail = storage::find_by_number(&conn, &number)?.ok_or_else(|| {
        anyhow!("receipt {number} not found in the local database; run `sunat-cli rxh list` first")
    })?;

    if detail.description.trim().is_empty() && !args.offline {
        match Config::load() {
            Ok(config) => {
                if let Some(description) = fetch_description(&config, &number).await {
                    match storage::update_description(&conn, &number, &description) {
                        Ok(()) => detail.description = description,
                        Err(error) => println!("warning: could not store the description: {error}"),
                    }
                }
            }
            Err(_) => println!(
                "warning: the description is not available locally; \
                 run `sunat-cli rxh list` after configuring SUNAT"
            ),
        }
    }

    if args.json {
        print_detail_json(&detail)?;
    } else {
        print_detail(&detail);
    }
    Ok(())
}

async fn fetch_description(config: &Config, number: &str) -> Option<String> {
    match consulta::fetch_detail(number).await {
        Ok(detail) if !detail.description.is_empty() => Some(detail.description),
        Ok(_) => {
            println!("warning: SUNAT did not return a description for {number}");
            None
        }
        Err(ConsultaError::SessionExpired) => {
            println!("The SUNAT session is missing or expired. Logging in...");
            match login_only(config).await {
                Ok(()) => match consulta::fetch_detail(number).await {
                    Ok(detail) if !detail.description.is_empty() => Some(detail.description),
                    Ok(_) => {
                        println!("warning: SUNAT did not return a description for {number}");
                        None
                    }
                    Err(error) => {
                        println!("warning: could not fetch the description: {error}");
                        None
                    }
                },
                Err(error) => {
                    println!("warning: could not log in to fetch the description: {error}");
                    None
                }
            }
        }
        Err(error) => {
            println!("warning: could not fetch the description: {error}");
            None
        }
    }
}

fn print_detail(detail: &storage::Detail) {
    println!("Receipt {}", detail.number.as_deref().unwrap_or("-"));
    println!("  Status:       {}", detail.status);
    println!("  Date:         {}", detail.issue_date);
    if !detail.client_name.is_empty() {
        println!("  Client:       {}", detail.client_name);
    }
    println!("  Client RUC:   {}", detail.client_ruc);
    println!(
        "  Description:  {}",
        if detail.description.trim().is_empty() {
            "-"
        } else {
            &detail.description
        }
    );
    println!("  Amount:       S/ {}", money(detail.amount));
    println!("  Withholding:  S/ {}", money(detail.withholding));
    println!("  Net:          S/ {}", money(detail.net));
    if let Some(code) = &detail.payment_method {
        match payment_name(code) {
            Some(name) => println!("  Payment:      {code} ({name})"),
            None => println!("  Payment:      {code}"),
        }
    }
    if let Some(clause) = &detail.income_clause
        && !clause.is_empty()
    {
        println!("  Clause:       {clause}");
    }
    match &detail.pdf_path {
        Some(path) => println!(
            "  PDF:          {path} ({})",
            if std::path::Path::new(path).is_file() {
                "exists"
            } else {
                "missing"
            }
        ),
        None => println!("  PDF:          not downloaded"),
    }
    println!("  Created:      {}", detail.created_at);
    if let Some(error) = &detail.error
        && !error.is_empty()
    {
        println!("  Error:        {error}");
    }
}

fn print_detail_json(detail: &storage::Detail) -> Result<()> {
    let pdf_exists = detail
        .pdf_path
        .as_ref()
        .is_some_and(|path| std::path::Path::new(path).is_file());
    let mut value = serde_json::to_value(detail)?;
    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "payment_method_name".to_string(),
            serde_json::json!(detail.payment_method.as_deref().and_then(payment_name)),
        );
        map.insert("pdf_exists".to_string(), serde_json::json!(pdf_exists));
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn payment_name(code: &str) -> Option<&'static str> {
    model::PAYMENT_METHODS
        .iter()
        .find(|(_, value)| *value == code)
        .map(|(name, _)| *name)
}

async fn list() -> Result<()> {
    let config = Config::load()?;
    let today = Local::now().date_naive();
    let first_day = NaiveDate::from_ymd_opt(today.year(), 1, 1)
        .context("could not compute the first day of the year")?;

    let receipts = fetch_range(&config, first_day, today).await?;

    let mut conn = storage::open()?;
    let (added, completed, updated) = storage::upsert_portal(&mut conn, &receipts)?;

    // The listing table has no service description: fetch it from each
    // receipt's detail page, once per receipt.
    let from = first_day.format("%Y-%m-%d").to_string();
    let to = today.format("%Y-%m-%d").to_string();
    let mut filled = 0;
    for number in storage::missing_descriptions(&conn, &from, &to)? {
        match consulta::fetch_detail(&number).await {
            Ok(detail) if !detail.description.is_empty() => {
                storage::update_description(&conn, &number, &detail.description)?;
                filled += 1;
            }
            Ok(_) => {}
            Err(ConsultaError::SessionExpired) => {
                println!(
                    "warning: the SUNAT session expired while fetching descriptions; \
                     run the command again"
                );
                break;
            }
            Err(error) => println!("warning: could not fetch the detail of {number}: {error}"),
        }
    }

    let rows = storage::list_all(&conn)?;

    print_table(&rows, first_day, today);
    if filled > 0 {
        println!("\nFetched descriptions for {filled} receipt(s).");
    }
    println!(
        "\nSUNAT returned {} receipt(s): {added} added, {completed} completed, {updated} updated.",
        receipts.len()
    );
    Ok(())
}

async fn fetch_range(
    config: &Config,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<PortalReceipt>> {
    match consulta::list_range(from, to).await {
        Ok(rows) => Ok(rows),
        Err(ConsultaError::SessionExpired) => {
            println!("The SUNAT session is missing or expired. Logging in...");
            login_only(config).await?;
            match consulta::list_range(from, to).await {
                Ok(rows) => Ok(rows),
                Err(ConsultaError::SessionExpired) => bail!(
                    "SUNAT still reports an expired session after logging in; run the command again"
                ),
                Err(ConsultaError::Other(error)) => Err(error),
            }
        }
        Err(ConsultaError::Other(error)) => Err(error),
    }
}

async fn login_only(config: &Config) -> Result<()> {
    let first_visible = !config.headless;
    match login_attempt(config, first_visible).await {
        Err(PortalError::CaptchaPending) if !first_visible => {
            println!("SUNAT asks for a captcha: opening the browser window...");
            login_attempt(config, true).await?;
        }
        other => other?,
    }
    Ok(())
}

async fn login_attempt(config: &Config, visible: bool) -> Result<(), PortalError> {
    let mut portal = Portal::open(visible, false).await?;
    let result = async {
        portal.open_query(config).await?;
        portal.save_session().await.map_err(PortalError::Other)
    }
    .await;
    portal.shutdown().await;
    result
}

fn print_plan(receipt: &Receipt) {
    println!("Receipt to issue");
    println!("  Client RUC:  {}", receipt.ruc);
    if !receipt.client_name.is_empty() {
        println!("  Client:      {}", receipt.client_name);
    }
    println!("  Description: {}", receipt.description);
    println!("  Amount:      S/ {}", money(receipt.amount));
    println!(
        "  Withholding: S/ {} {}",
        money(receipt.withholding()),
        match receipt.retention_mode {
            RetentionMode::No => "(exempt)",
            RetentionMode::Auto if receipt.amount <= model::WITHHOLDING_THRESHOLD =>
                "(not applicable: amount is S/ 1,500 or less)",
            _ => "(8%)",
        }
    );
    println!("  Net:         S/ {}", money(receipt.net()));
    println!("  Payment:     {}", receipt.payment_method);
    println!("  Date:        {}", receipt.issue_date);
}

fn print_preview(preview: &Preview) {
    println!("\nSUNAT preview");
    println!(
        "  Client:      {}",
        if preview.client_name.is_empty() {
            preview.client_name()
        } else {
            &preview.client_name
        }
    );
    if !preview.document.is_empty() {
        println!("  Document:    {}", preview.document);
    }
    if !preview.concept.is_empty() {
        println!("  Concept:     {}", preview.concept);
    }
    if !preview.amount_in_words.is_empty() {
        println!("  In words:    {}", preview.amount_in_words);
    }
    if !preview.date.is_empty() {
        println!("  Date:        {}", preview.date);
    }
    if !preview.payment.is_empty() {
        println!("  Payment:     {}", preview.payment);
    }
    if !preview.clause.is_empty() {
        println!("  Clause:      {}", preview.clause);
    }
    if preview.withholding == 0.0 {
        println!(
            "  Withholding: S/ 0.00{}",
            if preview.exonerated {
                " (SUNAT exempts this receipt)"
            } else {
                " (exempt)"
            }
        );
    } else {
        println!("  Withholding: S/ {}", money(preview.withholding));
    }
    println!("  Net:         S/ {}", money(preview.net));
}

fn print_table(rows: &[storage::Row], from: NaiveDate, to: NaiveDate) {
    let from_text = from.format("%Y-%m-%d").to_string();
    let to_text = to.format("%Y-%m-%d").to_string();
    let visible: Vec<&storage::Row> = rows
        .iter()
        .filter(|row| row.issue_date >= from_text && row.issue_date <= to_text)
        .collect();

    if visible.is_empty() {
        println!("No receipts between {from_text} and {to_text}.");
        return;
    }

    println!(
        "{:<10} {:<10} {:<12} {:<30} {:>12} {:>10} {:>12}  STATUS",
        "NUMBER", "DATE", "CLIENT RUC", "CLIENT NAME", "AMOUNT", "WITHHELD", "NET"
    );
    let mut total = 0.0;
    let mut withheld = 0.0;
    let mut net = 0.0;
    for row in &visible {
        total += row.amount;
        withheld += row.withholding;
        net += row.net;
        println!(
            "{:<10} {:<10} {:<12} {:<30} {:>12} {:>10} {:>12}  {}",
            row.number.as_deref().unwrap_or("-"),
            row.issue_date,
            row.client_ruc,
            truncate(&row.client_name, 30),
            money(row.amount),
            money(row.withholding),
            money(row.net),
            row.status
        );
    }
    println!(
        "\n{} receipt(s) | amount S/ {} | withheld S/ {} | net S/ {}",
        visible.len(),
        money(total),
        money(withheld),
        money(net)
    );
}

fn truncate(value: &str, width: usize) -> String {
    let mut text: String = value.chars().take(width).collect();
    if value.chars().count() > width {
        text.pop();
        text.push('…');
    }
    if text.is_empty() {
        "-".to_string()
    } else {
        text
    }
}

fn money(value: f64) -> String {
    let formatted = format!("{value:.2}");
    let (integer, decimals) = formatted.split_once('.').unwrap_or((&formatted, "00"));
    let negative = integer.starts_with('-');
    let digits = integer.trim_start_matches('-');
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("{}{grouped}.{decimals}", if negative { "-" } else { "" })
}
