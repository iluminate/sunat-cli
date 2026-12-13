use std::path::Path;

use anyhow::{Context, Result};
use chrono::Local;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::config;
use crate::model::{PortalReceipt, Receipt};

#[derive(Debug, Clone)]
pub struct Row {
    pub number: Option<String>,
    pub issue_date: String,
    pub client_ruc: String,
    pub client_name: String,
    pub amount: f64,
    pub withholding: f64,
    pub net: f64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Detail {
    pub number: Option<String>,
    pub issue_date: String,
    pub client_ruc: String,
    pub client_name: String,
    pub description: String,
    pub amount: f64,
    pub withholding: f64,
    pub net: f64,
    pub payment_method: Option<String>,
    pub income_clause: Option<String>,
    pub status: String,
    pub pdf_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
}

pub fn open() -> Result<Connection> {
    config::ensure_dirs()?;
    let path = config::db_path();
    let conn =
        Connection::open(&path).with_context(|| format!("could not open {}", path.display()))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS receipts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            receipt_number TEXT,
            client_ruc TEXT NOT NULL,
            client_name TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '',
            amount REAL NOT NULL,
            withholding REAL NOT NULL DEFAULT 0,
            net REAL NOT NULL DEFAULT 0,
            payment_method TEXT,
            income_clause TEXT,
            status TEXT NOT NULL,
            issue_date TEXT NOT NULL,
            pdf_path TEXT,
            error TEXT,
            created_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_receipts_number
            ON receipts(receipt_number) WHERE receipt_number IS NOT NULL;",
    )?;
    Ok(conn)
}

fn now() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Outcome of an emission attempt, as stored in the local database.
pub struct EmissionRecord<'a> {
    pub client_name: Option<&'a str>,
    pub withholding: f64,
    pub net: f64,
    pub number: Option<&'a str>,
    pub pdf: Option<&'a Path>,
    pub status: &'a str,
    pub error: Option<&'a str>,
}

/// Record the outcome of an emission attempt.
pub fn insert_emitted(
    conn: &Connection,
    receipt: &Receipt,
    record: &EmissionRecord<'_>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO receipts (
            receipt_number, client_ruc, client_name, description, amount,
            withholding, net, payment_method, income_clause, status,
            issue_date, pdf_path, error, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            record.number,
            receipt.ruc,
            record.client_name.unwrap_or(receipt.client_name.as_str()),
            receipt.description,
            receipt.amount,
            record.withholding,
            record.net,
            receipt.payment_method,
            receipt.income_clause,
            record.status,
            iso_date(&receipt.issue_date),
            record.pdf.map(|p| p.to_string_lossy().to_string()),
            record.error,
            now(),
        ],
    )?;
    Ok(())
}

/// Merge the receipts returned by SUNAT into the local database.
///
/// Returns (added, completed, updated): `completed` counts local rows that had
/// no receipt number and were matched by issue date and amount.
pub fn upsert_portal(
    conn: &mut Connection,
    receipts: &[PortalReceipt],
) -> Result<(usize, usize, usize)> {
    let mut added = 0;
    let mut completed = 0;
    let mut updated = 0;

    let tx = conn.transaction()?;
    for receipt in receipts {
        if receipt.number.is_empty() {
            continue;
        }

        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT status, client_name FROM receipts WHERE receipt_number = ?1",
                params![receipt.number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        if let Some((status, client_name)) = existing {
            if status != receipt.status || client_name.trim().is_empty() {
                tx.execute(
                    "UPDATE receipts
                        SET status = ?1, withholding = ?2, net = ?3,
                            client_name = CASE WHEN trim(client_name) = '' THEN ?4 ELSE client_name END
                      WHERE receipt_number = ?5",
                    params![
                        receipt.status,
                        receipt.withholding,
                        receipt.net,
                        receipt.client_name,
                        receipt.number
                    ],
                )?;
                updated += 1;
            }
            continue;
        }

        let pending: Option<i64> = tx
            .query_row(
                "SELECT id FROM receipts
                  WHERE receipt_number IS NULL
                    AND status IN ('issued', 'verify')
                    AND issue_date = ?1
                    AND client_ruc = ?2
                    AND abs(amount - ?3) < 0.005
                  ORDER BY id
                  LIMIT 1",
                params![receipt.issue_date, receipt.client_ruc, receipt.amount],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(id) = pending {
            tx.execute(
                "UPDATE receipts
                    SET receipt_number = ?1, status = ?2,
                        client_name = CASE WHEN ?3 = '' THEN client_name ELSE ?3 END,
                        withholding = ?4, net = ?5
                  WHERE id = ?6",
                params![
                    receipt.number,
                    receipt.status,
                    receipt.client_name,
                    receipt.withholding,
                    receipt.net,
                    id
                ],
            )?;
            completed += 1;
        } else {
            tx.execute(
                "INSERT INTO receipts (
                    receipt_number, client_ruc, client_name, description, amount,
                    withholding, net, payment_method, income_clause, status,
                    issue_date, pdf_path, error, created_at
                ) VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, NULL, NULL, ?7, ?8, NULL, NULL, ?9)",
                params![
                    receipt.number,
                    receipt.client_ruc,
                    receipt.client_name,
                    receipt.amount,
                    receipt.withholding,
                    receipt.net,
                    receipt.status,
                    receipt.issue_date,
                    now(),
                ],
            )?;
            added += 1;
        }
    }
    tx.commit()?;
    Ok((added, completed, updated))
}

pub fn list_all(conn: &Connection) -> Result<Vec<Row>> {
    let mut statement = conn.prepare(
        "SELECT receipt_number, issue_date, client_ruc, client_name,
                amount, withholding, net, status
           FROM receipts
          ORDER BY issue_date, id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(Row {
                number: row.get(0)?,
                issue_date: row.get(1)?,
                client_ruc: row.get(2)?,
                client_name: row.get(3)?,
                amount: row.get(4)?,
                withholding: row.get(5)?,
                net: row.get(6)?,
                status: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn find_by_number(conn: &Connection, number: &str) -> Result<Option<Detail>> {
    let detail = conn
        .query_row(
            "SELECT receipt_number, issue_date, client_ruc, client_name,
                    description, amount, withholding, net, payment_method,
                    income_clause, status, pdf_path, error, created_at
               FROM receipts
              WHERE receipt_number = ?1
              ORDER BY id DESC
              LIMIT 1",
            params![number],
            |row| {
                Ok(Detail {
                    number: row.get(0)?,
                    issue_date: row.get(1)?,
                    client_ruc: row.get(2)?,
                    client_name: row.get(3)?,
                    description: row.get(4)?,
                    amount: row.get(5)?,
                    withholding: row.get(6)?,
                    net: row.get(7)?,
                    payment_method: row.get(8)?,
                    income_clause: row.get(9)?,
                    status: row.get(10)?,
                    pdf_path: row.get(11)?,
                    error: row.get(12)?,
                    created_at: row.get(13)?,
                })
            },
        )
        .optional()?;
    Ok(detail)
}

/// Receipts in the given date range whose description is still unknown.
pub fn missing_descriptions(conn: &Connection, from: &str, to: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT receipt_number
           FROM receipts
          WHERE receipt_number IS NOT NULL
            AND (description IS NULL OR trim(description) = '')
            AND issue_date >= ?1
            AND issue_date <= ?2
          ORDER BY issue_date, id",
    )?;
    let numbers = statement
        .query_map(params![from, to], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(numbers)
}

pub fn update_description(conn: &Connection, number: &str, description: &str) -> Result<()> {
    conn.execute(
        "UPDATE receipts SET description = ?1 WHERE receipt_number = ?2",
        params![description, number],
    )?;
    Ok(())
}

// "dd/mm/yyyy" -> "yyyy-mm-dd"
fn iso_date(value: &str) -> String {
    chrono::NaiveDate::parse_from_str(value, "%d/%m/%Y")
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| value.to_string())
}
