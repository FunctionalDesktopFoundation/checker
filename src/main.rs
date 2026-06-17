use async_native_tls::TlsConnector;
use async_pop::response::types::DataType;
use axum::{
    http::HeaderMap,
    response::{Html, IntoResponse},
    routing::get,
    Router,
};
use chrono::{DateTime, Datelike, Local, Utc};
use dotenvy::dotenv;
use mailparse::parse_mail;
use notify_rust::Notification;
use rusqlite::{params, Connection};
use rusty_money::{iso, Money};
use scraper::{Html as ScraperHtml, Selector};
use std::env;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
struct Donation {
    sender: String,
    amount: f64,
    date: DateTime<Utc>,
    tx_number: String,
    memo: String,
    volunteer_share: f64,
    reserve_share: f64,
    personal_share: f64,
}

type SharedState = Arc<Mutex<Vec<Donation>>>;

#[tokio::main]
async fn main() {
    dotenv().ok();

    let args: Vec<String> = env::args().collect();
    if args.len() >= 3 && args[1] == "test" {
        if let Ok(test_amount) = args[2].parse::<f64>() {
            println!("[Test Subcommand] Simulating a donation of ${:.2}", test_amount);
            
            let mut test_donation = Donation {
                sender: "Test Donor".to_string(),
                amount: test_amount,
                date: Utc::now(),
                tx_number: format!("test-tx-{}", Utc::now().timestamp()),
                memo: "DONATION: CLI Test Simulation".to_string(),
                volunteer_share: test_amount * 0.50,
                reserve_share: test_amount * 0.30,
                personal_share: test_amount * 0.20,
            };

            if let Ok(conn) = Connection::open("ledger.db") {
                let _ = conn.execute(
                    "CREATE TABLE IF NOT EXISTS donations (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        sender TEXT NOT NULL,
                        amount REAL NOT NULL,
                        date TEXT NOT NULL,
                        tx_number TEXT NOT NULL UNIQUE,
                        memo TEXT,
                        volunteer_share REAL NOT NULL,
                        reserve_share REAL NOT NULL,
                        personal_share REAL NOT NULL
                    )",
                    [],
                );

                let db_result = conn.execute(
                    "INSERT INTO donations (sender, amount, date, tx_number, memo, volunteer_share, reserve_share, personal_share) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        test_donation.sender,
                        test_donation.amount,
                        test_donation.date.to_rfc3339(),
                        test_donation.tx_number,
                        test_donation.memo,
                        test_donation.volunteer_share,
                        test_donation.reserve_share,
                        test_donation.personal_share
                    ],
                );
                
                match db_result {
                    Ok(_) => println!("[Test Subcommand] Successfully written to ledger.db"),
                    Err(e) => eprintln!("[Test Subcommand DB Error] {}", e),
                }
            }

            let _ = Notification::new()
                .summary("New Payment Received!")
                .body(&format!("Amount: ${:.2}", test_donation.amount))
                .icon("emblem-favorite")
                .show();

            if let Ok(recipient) = env::var("SIGNAL_RECIPIENT") {
            if let Ok(source) = env::var("SIGNAL_SOURCE") {
                let signal_message = format!(
                    "Donation\n\nTotal: ${:.2}\nMemo: {}\n\nLedgers:\n- Volunteers/Dev (50%): ${:.2}\n- Reserve (30%): ${:.2}\n- Admin (20%): ${:.2}",
                    test_donation.amount, test_donation.memo, test_donation.volunteer_share, test_donation.reserve_share, test_donation.personal_share
                );

                let output = Command::new("signal-cli")
                    .arg("-u")
                    .arg(&source)
                    .arg("send")
                    .arg("-g")
                    .arg(&recipient)
                    .arg("-m")
                    .arg(&signal_message)
                    .output();

                match output {
                    Ok(out) if out.status.success() => println!("[Test Subcommand] Signal alert delivered successfully"),
                    Ok(out) => eprintln!("[Test Subcommand Signal Error] signal-cli failed: {}", String::from_utf8_lossy(&out.stderr)),
                    Err(e) => eprintln!("[Test Subcommand Signal Error] Failed to execute process: {}", e),
                }
            }}
            return;
        } else {
            eprintln!("Error: Invalid amount provided for test subcommand. Example: cargo run -- test 25.00");
            return;
        }
    }

    let conn = Connection::open("ledger.db").expect("Failed to open database");
    conn.execute(
        "CREATE TABLE IF NOT EXISTS donations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sender TEXT NOT NULL,
            amount REAL NOT NULL,
            date TEXT NOT NULL,
            tx_number TEXT NOT NULL UNIQUE,
            memo TEXT,
            volunteer_share REAL NOT NULL,
            reserve_share REAL NOT NULL,
            personal_share REAL NOT NULL
        )",
        [],
    )
    .expect("Failed to initialize database schema");

    let mut stmt = conn.prepare("SELECT sender, amount, date, tx_number, memo, volunteer_share, reserve_share, personal_share FROM donations").unwrap();
    let rows = stmt.query_map([], |row| {
        let date_str: String = row.get(2)?;
        let parsed_date = DateTime::parse_from_rfc3339(&date_str)
            .unwrap_or_else(|_| Utc::now().into())
            .with_timezone(&Utc);
        Ok(Donation {
            sender: row.get(0)?,
            amount: row.get(1)?,
            date: parsed_date,
            tx_number: row.get(3)?,
            memo: row.get(4).unwrap_or_default(),
            volunteer_share: row.get(5)?,
            reserve_share: row.get(6)?,
            personal_share: row.get(7)?,
        })
    }).unwrap();

    let mut initial_donations = Vec::new();
    for row in rows {
        if let Ok(donation) = row {
            initial_donations.push(donation);
        }
    }

    let state: SharedState = Arc::new(Mutex::new(initial_donations));

    let pop3_state = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            println!("[POP3 Sync] Checking mailbox for receipts...");
            if let Err(e) = check_mailbox(&pop3_state).await {
                eprintln!("[POP3 Error] Failed fetching or parsing emails: {}", e);
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });

    let app = Router::new()
        .route("/", get(serve_widget))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await.unwrap();
    println!("[Server] Widget streaming live at http://localhost:8080");
    axum::serve(listener, app).await.unwrap();
}

async fn check_mailbox(state: &SharedState) -> Result<(), Box<dyn std::error::Error>> {
    let host = "pop.gmail.com";
    let tls = TlsConnector::new();

    let mut client = async_pop::connect((host, 995), host, &tls).await?;
    client.login(env::var("APP_EMAIL").expect("APP_EMAIL must be set"), env::var("APP_PASSWORD").expect("APP_PASSWORD must be set")).await?;

    let stat = client.stat().await?;
    let count = stat.counter().value().unwrap();

    if count == 0 {
        client.quit().await?;
        return Ok(());
    }

    let start_msg = if count > 10 { count - 9 } else { 1 };
    for i in start_msg..=count {
        let header_bytes = client.top(i, 0).await?;
        let parsed_headers = parse_mail(&header_bytes)?;

        let subject = parsed_headers
            .headers
            .iter()
            .find(|h| h.get_key().to_lowercase() == "subject")
            .map(|h| h.get_value())
            .unwrap_or_default();

        let mut matched_donation = None;

        if subject.contains("You received money with Zelle") {
            let raw_bytes = client.retr(i).await?;
            let parsed_email = parse_mail(&raw_bytes)?;
            let html_body = parsed_email.get_body()?;
            matched_donation = parse_zelle_html(&html_body);
        } else if subject.contains("bought you a coffee") || subject.contains("New supporter") {
            let raw_bytes = client.retr(i).await?;
            let parsed_email = parse_mail(&raw_bytes)?;
            let html_body = parsed_email.get_body()?;
            matched_donation = parse_bmc_html(&html_body);
        }

        if let Some(mut donation) = matched_donation {
            let mut lock = state.lock().unwrap();

            if !lock.iter().any(|d| d.tx_number == donation.tx_number) {
                donation.volunteer_share = donation.amount * 0.50;
                donation.reserve_share = donation.amount * 0.30;
                donation.personal_share = donation.amount * 0.20;

                if let Ok(conn) = Connection::open("ledger.db") {
                    let _ = conn.execute(
                        "INSERT INTO donations (sender, amount, date, tx_number, memo, volunteer_share, reserve_share, personal_share) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            donation.sender,
                            donation.amount,
                            donation.date.to_rfc3339(),
                            donation.tx_number,
                            donation.memo,
                            donation.volunteer_share,
                            donation.reserve_share,
                            donation.personal_share
                        ],
                    );
                }

                let _ = Notification::new()
                    .summary("New Payment Received!")
                    .body(&format!("Amount: ${:.2}", donation.amount))
                    .icon("emblem-favorite")
                    .show();

                if let Ok(recipient) = env::var("SIGNAL_RECIPIENT") {
                    let memo_str = if donation.memo.is_empty() { "None".to_string() } else { donation.memo.clone() };
                    let signal_message = format!(
                        "New Donation Distributed!\n\nFrom: Contributor\nTotal Received: ${:.2}\nMemo: {}\n\nItemized Ledgers Distribution:\n- Volunteer Dev (50%): ${:.2}\n- Projects Reserve (30%): ${:.2}\n- Personal/Admin (20%): ${:.2}",
                        donation.amount, memo_str, donation.volunteer_share, donation.reserve_share, donation.personal_share
                    );

                    let output = Command::new("signal-cli")
                        .arg("send")
                        .arg("-m")
                        .arg(&signal_message)
                        .arg(&recipient)
                        .output();

                    if let Err(e) = output {
                        eprintln!("[Signal Error] Failed to execute signal-cli binary: {}", e);
                    } else if let Ok(out) = output {
                        if !out.status.success() {
                            eprintln!("[Signal Error] signal-cli exited with failure status: {}", String::from_utf8_lossy(&out.stderr));
                        }
                    }
                }

                lock.push(donation);
            }
        }
    }

    client.quit().await?;
    Ok(())
}

fn parse_zelle_html(html: &str) -> Option<Donation> {
    let document = ScraperHtml::parse_document(html);
    let mut donation = Donation {
        sender: "Unknown".to_string(),
        amount: 0.0,
        date: Utc::now(),
        tx_number: String::new(),
        memo: String::new(),
        volunteer_share: 0.0,
        reserve_share: 0.0,
        personal_share: 0.0,
    };

    let tr_selector = Selector::parse("tr").unwrap();
    let td_selector = Selector::parse("td").unwrap();

    for tr in document.select(&tr_selector) {
        let text = tr.text().collect::<Vec<_>>().join(" ");
        let trimmed = text.trim();
        if trimmed.ends_with("sent you money") {
            donation.sender = trimmed.replace("sent you money", "").trim().to_string();
            break;
        }
    }

    for tr in document.select(&tr_selector) {
        let cells: Vec<_> = tr.select(&td_selector).collect();
        if cells.len() == 2 {
            let label = cells[0].text().collect::<Vec<_>>().join("").trim().to_lowercase();
            let val = cells[1].text().collect::<Vec<_>>().join("").trim().to_string();

            if label.contains("amount") {
                donation.amount = val.replace('$', "").trim().parse::<f64>().unwrap_or(0.0);
            } else if label.contains("transaction number") {
                donation.tx_number = val;
            } else if label.contains("memo") {
                donation.memo = val;
            }
        }
    }

    if donation.memo.to_uppercase().contains("DONATION:") {
        Some(donation)
    } else {
        None
    }
}

fn parse_bmc_html(html: &str) -> Option<Donation> {
    let document = ScraperHtml::parse_document(html);
    let mut donation = Donation {
        sender: "Unknown".to_string(),
        amount: 0.0,
        date: Utc::now(),
        tx_number: String::new(),
        memo: String::new(),
        volunteer_share: 0.0,
        reserve_share: 0.0,
        personal_share: 0.0,
    };

    let text_content = document.root_element().text().collect::<Vec<_>>().join(" ");
    
    let bmc_sender_selector = Selector::parse("span, td, div, b").unwrap();
    for element in document.select(&bmc_sender_selector) {
        let txt = element.text().collect::<Vec<_>>().join(" ");
        if txt.contains("bought you a coffee") {
            let extracted = txt.replace("bought you a coffee", "").trim().to_string();
            if !extracted.is_empty() && extracted.len() < 50 {
                donation.sender = extracted;
                break;
            }
        }
    }

    if let Some(pos) = text_content.find('$') {
        let after_dollar = &text_content[pos + 1..];
        let amount_str: String = after_dollar.chars().take_while(|c| c.is_digit(10) || *c == '.').collect();
        if let Ok(parsed_amount) = amount_str.parse::<f64>() {
            donation.amount = parsed_amount;
        }
    }

    let bmc_id_selector = Selector::parse("span, td, div").unwrap();
    for element in document.select(&bmc_id_selector) {
        let txt = element.text().collect::<Vec<_>>().join(" ");
        if txt.contains("Transaction ID:") || txt.contains("ID:") {
            let id = txt.replace("Transaction ID:", "").replace("ID:", "").trim().to_string();
            if !id.is_empty() {
                donation.tx_number = format!("bmc-{}", id);
                break;
            }
        }
    }

    if donation.tx_number.is_empty() {
        donation.tx_number = format!("bmc-fallback-{}", Utc::now().timestamp());
    }

    if donation.amount > 0.0 {
        Some(donation)
    } else {
        None
    }
}

async fn serve_widget(
    axum::extract::State(state): axum::extract::State<SharedState>,
) -> impl IntoResponse {
    let donations = state.lock().unwrap().clone();
    let now = Local::now();

    let monthly_total: f64 = donations
        .iter()
        .filter(|d| {
            let local_date: DateTime<Local> = DateTime::from(d.date);
            let is_current_month = local_date.month() == now.month() && local_date.year() == now.year();
            let is_persistent = d.tx_number.starts_with("liberapay-") || d.tx_number.starts_with("bmc-");
            
            is_current_month || is_persistent
        })
        .map(|d| d.amount)
        .sum();

    let target_goal: f64 = env::var("TARGET_GOAL")
        .unwrap_or_default()
        .parse()
        .unwrap_or(5000.0_f64);

    let progress_percentage = (monthly_total / target_goal * 100.0).min(100.0);

    let mut headers = HeaderMap::new();
    headers.insert("X-Frame-Options", "SAMEORIGIN".parse().unwrap());
    headers.insert(
        "Content-Security-Policy",
        "frame-ancestors 'self' http://localhost:5173 https://functionaldesk.top https://*.functionaldesk.top".parse().unwrap(),
    );

    let raw_html = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Donation Progress</title>
    <link rel="preconnect" href="https://fonts.googleapis.com">
    <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
    <link href="https://fonts.googleapis.com/css2?family=Instrument+Serif:ital@0;1&display=swap" rel="stylesheet">
    <style>
        *, *::before, *::after { box-sizing: border-box; }
        body { margin: 0; padding: 0; display: flex; flex-direction: column; justify-center: center; align-items: center; background: transparent; font-family: 'Instrument Serif', serif; -webkit-font-smoothing: antialiased; }
        .widget { max-width: 480px; background: #f8e4ff; border-radius: 16px; padding: 28px 28px 24px; margin: 12px; }
        .widget-header { display: flex; align-items: flex-start; justify-content: space-between; margin-bottom: 20px; }
        .widget-title { font-size: 1.1rem; font-weight: 700; color: #111827; margin: 0; letter-spacing: -0.01em; }
        .widget-month { font-size: 0.78rem; font-weight: 500; color: #9ca3af; text-transform: uppercase; margin-top: 3px; }
        .amounts { display: flex; align-items: baseline; gap: 8px; margin-bottom: 16px; }
        .amount-raised { font-size: 2rem; font-weight: 800; color: #111827; letter-spacing: -0.03em; line-height: 1; }
        .amount-goal { font-size: 0.95rem; color: #9ca3af; font-weight: 500; }
        .progress-track { background: #f3f4f6; border-radius: 999px; height: 10px; width: 100%; overflow: hidden; margin-bottom: 8px; }
        .progress-fill { background: linear-gradient(90deg, #10b981 0%, #059669 100%); height: 100%; border-radius: 999px; transition: width 0.6s cubic-bezier(0.4, 0, 0.2, 1); }
        .progress-label { display: flex; justify-content: space-between; font-size: 0.8rem; color: #6b7280; font-weight: 500; margin-bottom: 24px; }
        .divider { border: none; border-top: 1px solid #f3f4f6; margin: 0 0 20px; }
        .cta-title { font-size: 0.875rem; font-weight: 600; color: #374151; margin-bottom: 10px; }
        .zelle-card { display: flex; align-items: center; gap: 14px; background: #f9efff; border-radius: 12px; padding: 14px 16px; margin-bottom: 10px; }
        .zelle-details { flex: 1; min-width: 0; }
        .zelle-phone { display: block; font-size: 1rem; font-weight: 700; color: #1d4ed8; text-decoration: none; letter-spacing: 0.01em; }
        .zelle-phone:hover { text-decoration: underline; }
        .lpay-card { display: flex; align-items: center; gap: 14px; background: #fdffef; border-radius: 12px; padding: 14px 16px; }
        .zelle-code { font-family: monospace; }
        .icon { flex-shrink: 0; width: 36px; height: 36px; display: flex; align-items: center; justify-content: center; color: white; font-size: 1rem; }
        .lpay-note { font-size: 0.75rem; color: #6b7280; margin-top: 3px; line-height: 1.4; }
    </style>
</head>
<body>
    <div class="widget">
        <div class="widget-header">
            <div>
                <h3 class="widget-title">Budget</h3>
                <div class="widget-month">%MONTH%</div>
            </div>
        </div>
        <div class="amounts">
            <span class="amount-raised">%RAISED%</span>
            <span class="amount-goal">of %GOAL% goal</span>
        </div>
        <div class="progress-track">
            <div class="progress-fill" style="width: %PROGRESS%%;"></div>
        </div>
        <div class="progress-label">
            <span>$0</span>
            <span>%GOAL%</span>
        </div>
        <hr class="divider">
        <div class="cta-title">We are sorry, but as an independent devteam we rely on donations to keep us and our volunteers functioning.</div>
        <div class="zelle-card">
            <div class="icon"><img src="https://logodownload.org/wp-content/uploads/2022/03/zelle-logo-1.png" height="36" width="36"></div>
            <div class="zelle-details">
                <a href="tel:2678062744" class="zelle-phone" target="_blank">(267) 806-2744</a>
                <div class="zelle-note">Prefix the memo with <span class="zelle-code">DONATION:</span> so we can track it!</div>
            </div>
        </div>
        <div class="lpay-card">
            <div class="icon"><img src="https://liberapay.com/assets/liberapay/icon-v2_black-on-yellow.200.png" height="36" width="36"></div>
            <div class="zelle-details">
                <a href="https://liberapay.com/fdf" class="zelle-phone" target="_blank">@fdf</a>
                <div class="zelle-note">Donate to us on Liberapay!</div>
            </div>
        </div>
    </div>
</body>
</html>"#;

    let month_label = now.format("%B %Y").to_string();
    
    let raised_cents = (monthly_total * 100.0).round() as i64;
    let goal_cents = (target_goal * 100.0).round() as i64;

    let raised_money = Money::from_minor(raised_cents, iso::USD);
    let goal_money = Money::from_minor(goal_cents, iso::USD);

    let formatted_html = raw_html
        .replace("%RAISED%", &raised_money.to_string())
        .replace("%PROGRESS%", &format!("{:.1}", progress_percentage))
        .replace("%MONTH%", &month_label)
        .replace("%GOAL%", &goal_money.to_string());

    (headers, Html(formatted_html))
}