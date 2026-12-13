use anyhow::{Result, bail};
use chrono::Local;

/// Retention of 8% applies only above S/ 1,500 (SUNAT, fourth-category income).
pub const WITHHOLDING_THRESHOLD: f64 = 1500.0;
pub const WITHHOLDING_RATE: f64 = 0.08;

/// Payment method names accepted on the command line mapped to the codes used
/// by the SUNAT form.
pub const PAYMENT_METHODS: &[(&str, &str)] = &[
    ("deposit", "001"),
    ("bank_draft", "002"),
    ("transfer", "003"),
    ("payment_order", "004"),
    ("debit_card", "005"),
    ("credit_card", "006"),
    ("check", "007"),
    ("cash", "009"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionMode {
    Auto,
    Yes,
    No,
}

impl std::fmt::Display for RetentionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            RetentionMode::Auto => "auto",
            RetentionMode::Yes => "yes",
            RetentionMode::No => "no",
        };
        write!(f, "{value}")
    }
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub ruc: String,
    pub client_name: String,
    pub description: String,
    pub amount: f64,
    pub payment_method: String,
    pub income_clause: String,
    pub retention_mode: RetentionMode,
    /// dd/mm/yyyy. The SUNAT form only accepts the current date.
    pub issue_date: String,
}

impl Receipt {
    pub fn new(
        ruc: &str,
        client_name: &str,
        description: &str,
        amount: f64,
        payment_method: &str,
        retention_mode: RetentionMode,
    ) -> Result<Self> {
        let ruc = ruc.trim().to_string();
        if !crate::config::valid_ruc(&ruc) {
            bail!("--ruc must be exactly 11 digits");
        }
        if !amount.is_finite() || amount <= 0.0 {
            bail!("--amount must be greater than 0");
        }
        let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
        let description = description.to_uppercase();
        if description.is_empty() {
            bail!("--description cannot be empty");
        }
        if description.chars().count() > 200 {
            bail!("--description cannot be longer than 200 characters");
        }

        Ok(Self {
            ruc,
            client_name: client_name.trim().to_string(),
            description,
            amount: round2(amount),
            payment_method: parse_payment_method(payment_method)?,
            income_clause: "A".to_string(),
            retention_mode,
            issue_date: today_ddmmyyyy(),
        })
    }

    pub fn withholding(&self) -> f64 {
        match self.retention_mode {
            RetentionMode::No => 0.0,
            RetentionMode::Auto if self.amount <= WITHHOLDING_THRESHOLD => 0.0,
            _ => round2(self.amount * WITHHOLDING_RATE),
        }
    }

    pub fn net(&self) -> f64 {
        round2(self.amount - self.withholding())
    }
}

pub fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub fn parse_payment_method(value: &str) -> Result<String> {
    let value = value.trim().to_lowercase();
    if let Some((_, code)) = PAYMENT_METHODS.iter().find(|(name, _)| *name == value) {
        return Ok(code.to_string());
    }
    if value.len() == 3
        && value.chars().all(|c| c.is_ascii_digit())
        && value.as_str() >= "001"
        && value.as_str() <= "013"
    {
        return Ok(value);
    }
    let names = PAYMENT_METHODS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    bail!("invalid --payment-method '{value}'; use one of {names}, or a code 001-013")
}

pub fn parse_retention(value: &str) -> Result<RetentionMode> {
    match value.trim().to_lowercase().as_str() {
        "auto" => Ok(RetentionMode::Auto),
        "yes" | "si" | "sí" => Ok(RetentionMode::Yes),
        "no" => Ok(RetentionMode::No),
        other => bail!("invalid --retention '{other}'; use auto, yes or no"),
    }
}

pub fn today_ddmmyyyy() -> String {
    Local::now().format("%d/%m/%Y").to_string()
}

/// A receipt as reported by SUNAT's "Consulta de emisores" page.
#[derive(Debug, Clone)]
pub struct PortalReceipt {
    pub number: String,
    /// yyyy-mm-dd
    pub issue_date: String,
    pub client_ruc: String,
    pub client_name: String,
    pub amount: f64,
    pub withholding: f64,
    pub net: f64,
    /// issued or cancelled
    pub status: String,
}

/// The receipt page returned by SUNAT's detail endpoint. It contains fields
/// that the listing table does not expose, such as the service description.
#[derive(Debug, Clone, Default)]
pub struct PortalDetail {
    pub description: String,
}
