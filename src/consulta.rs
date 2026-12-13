use std::fs;
use std::path::PathBuf;

use anyhow::{Context, anyhow};
use chrono::NaiveDate;
use encoding_rs::WINDOWS_1252;
use regex::Regex;
use scraper::{Html, Selector};

use crate::config;
use crate::model::{PortalDetail, PortalReceipt};

const CONSULTA_URL: &str = "https://ww1.sunat.gob.pe/ol-ti-itrheconsemisor/consemisor.do";
const BUSQUEDA_URL: &str =
    "https://ww1.sunat.gob.pe/ol-ti-itrheconsemisor/consemisor.do?action=capturaCriterioBusqueda1";
const DETALLE_URL: &str =
    "https://ww1.sunat.gob.pe/ol-ti-itrheconsemisor/consemisor.do?action=capturaCriterioBusqueda2";
const PDF_URL: &str =
    "https://ww1.sunat.gob.pe/ol-ti-itrheconsemisor/consemisor.do?action=descargaConsultaRhePdf";
/// Document type code of a receipt for professional services in the detail form.
const COD_TIPDOC_RECIBO: &str = "01";
/// SUNAT closes connections that do not present a browser User-Agent.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
const ESTADO_TODOS: &str = "00";

#[derive(Debug, thiserror::Error)]
pub enum ConsultaError {
    #[error("SUNAT session expired")]
    SessionExpired,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

type CResult<T> = Result<T, ConsultaError>;

/// Receipts issued by the taxpayer between `from` and `to` (inclusive).
pub async fn list_range(from: NaiveDate, to: NaiveDate) -> CResult<Vec<PortalReceipt>> {
    let html = post_html(
        BUSQUEDA_URL,
        &[
            ("selCod_docide", ""),
            ("txtNumdocide", ""),
            ("chkRecibo", "01"),
            ("selCod_estado", ESTADO_TODOS),
            ("txtFec_desde", &from.format("%d/%m/%Y").to_string()),
            ("txtFec_hasta", &to.format("%d/%m/%Y").to_string()),
        ],
    )
    .await?;
    Ok(parse_rows(&html))
}

/// Full receipt page returned by SUNAT's detail endpoint. It is the same page
/// used to find the PDF and includes the service description.
pub async fn fetch_detail(number: &str) -> CResult<PortalDetail> {
    let normalized = normalize_number(number)
        .ok_or_else(|| anyhow!("invalid receipt number '{number}' (example: E001-19)"))?;
    let (serie, correlativo) = normalized
        .split_once('-')
        .ok_or_else(|| anyhow!("invalid receipt number '{normalized}'"))?;

    let html = post_html(
        DETALLE_URL,
        &[
            ("num_serie", serie),
            ("num_comprob", correlativo),
            ("cod_tipdoc", COD_TIPDOC_RECIBO),
        ],
    )
    .await?;
    let document = Html::parse_document(&html);

    Ok(PortalDetail {
        description: paragraph_value(&document, "Por concepto").unwrap_or_default(),
    })
}

/// Download the PDF of a receipt such as `E001-22` into
/// `~/.sunat-cli/salida/E001-22/` and return its path.
pub async fn download_pdf(number: &str) -> CResult<PathBuf> {
    let normalized = normalize_number(number)
        .ok_or_else(|| anyhow!("invalid receipt number '{number}' (example: E001-22)"))?;
    let (serie, correlativo) = normalized
        .split_once('-')
        .ok_or_else(|| anyhow!("invalid receipt number '{normalized}'"))?;

    let detail = post_html(
        DETALLE_URL,
        &[
            ("num_serie", serie),
            ("num_comprob", correlativo),
            ("cod_tipdoc", COD_TIPDOC_RECIBO),
        ],
    )
    .await?;

    let pattern = Regex::new(r#"name="hidNum_archpdf"\s+value="(\d+)""#)
        .context("invalid receipt number pattern")?;
    let file_id = pattern
        .captures(&detail)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_string())
        .ok_or_else(|| anyhow!("SUNAT did not return the PDF of {normalized}; does it exist?"))?;

    let response = post(PDF_URL, &[("hidNum_archpdf", &file_id)]).await?;
    let file_name = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(file_name_from_header)
        .unwrap_or_else(|| format!("{normalized}.pdf"));
    let bytes = response
        .bytes()
        .await
        .context("could not read the PDF from SUNAT")?;
    if !bytes.starts_with(b"%PDF") {
        return Err(ConsultaError::SessionExpired);
    }

    let dir = config::output_dir().join(normalized.replace('/', "-"));
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    let path = dir.join(file_name);
    fs::write(&path, &bytes).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

async fn post(url: &str, fields: &[(&str, &str)]) -> CResult<reqwest::Response> {
    let cookies = cookie_header().ok_or(ConsultaError::SessionExpired)?;
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("could not create the HTTP client")?;
    let response = client
        .post(url)
        .header("Cookie", cookies)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", USER_AGENT)
        .header("Referer", CONSULTA_URL)
        .body(body)
        .send()
        .await
        .context("could not connect to SUNAT")?;
    if !response.status().is_success() {
        return Err(anyhow::anyhow!("SUNAT returned HTTP {}", response.status()).into());
    }
    Ok(response)
}

async fn post_html(url: &str, fields: &[(&str, &str)]) -> CResult<String> {
    let response = post(url, fields).await?;
    let final_url = response.url().to_string();
    let bytes = response
        .bytes()
        .await
        .context("could not read the response from SUNAT")?;
    let (html, _, _) = WINDOWS_1252.decode(&bytes);
    let html = html.into_owned();
    // Without a valid session SUNAT redirects to the SOL login instead of
    // answering the form.
    if final_url.contains("xssecurity")
        || html.contains("id=\"txtRuc\"")
        || html.contains("Autenticacion SOL")
    {
        return Err(ConsultaError::SessionExpired);
    }
    Ok(html)
}

fn cookie_header() -> Option<String> {
    let cookies = config::read_cookies().ok()?;
    if cookies.is_empty() {
        return None;
    }
    let host = url::Url::parse(CONSULTA_URL).ok()?.host_str()?.to_string();
    let header = cookies
        .iter()
        .filter(|cookie| {
            let domain = cookie.domain.trim_start_matches('.');
            !domain.is_empty() && host.ends_with(domain)
        })
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect::<Vec<_>>()
        .join("; ");
    (!header.is_empty()).then_some(header)
}

fn file_name_from_header(header: &str) -> Option<String> {
    let pattern = Regex::new(r##"filename="?([^";]+)"?"##).ok()?;
    let name = pattern.captures(header)?.get(1)?.as_str().trim();
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// `E001 - 119`, `E001-119` or `E001119` -> `E001-119`.
pub fn normalize_number(value: &str) -> Option<String> {
    let pattern = Regex::new(r"(?i)(E\d{3})\s*-?\s*0*(\d+)").ok()?;
    let captures = pattern.captures(value)?;
    let serie = captures.get(1)?.as_str().to_uppercase();
    let correlativo = captures.get(2)?.as_str();
    Some(format!("{serie}-{correlativo}"))
}

fn parse_rows(html: &str) -> Vec<PortalReceipt> {
    let document = Html::parse_document(html);
    let row_selector = Selector::parse("table#table tbody tr").expect("valid selector");
    let cell_selector = Selector::parse("td").expect("valid selector");
    let input_selector = Selector::parse("input[type=submit]").expect("valid selector");

    let mut receipts = Vec::new();
    for row in document.select(&row_selector) {
        let mut cells = Vec::new();
        for cell in row.select(&cell_selector) {
            let text = cell.text().collect::<Vec<_>>().join(" ");
            let mut value = normalize_ws(&text);
            // The "NRO" cell has no text: the number lives in a submit button.
            if let Some(input) = cell.select(&input_selector).next()
                && let Some(button_value) = input.value().attr("value")
            {
                let button_value = normalize_ws(button_value);
                if !button_value.is_empty() {
                    value = button_value;
                }
            }
            cells.push(value);
        }
        if cells.iter().any(|cell| !cell.is_empty()) {
            receipts.push(to_receipt(&cells));
        }
    }
    receipts
}

fn paragraph_value(document: &Html, label: &str) -> Option<String> {
    let selector = Selector::parse("p").expect("valid selector");
    for paragraph in document.select(&selector) {
        let text = normalize_ws(&paragraph.text().collect::<Vec<_>>().join(" "));
        let Some(rest) = text.strip_prefix(label) else {
            continue;
        };
        let value = normalize_ws(rest.trim().trim_start_matches(':').trim());
        if !value.is_empty() && value != "-" {
            return Some(value);
        }
    }
    None
}

fn to_receipt(cells: &[String]) -> PortalReceipt {
    let get = |index: usize| cells.get(index).cloned().unwrap_or_default();
    let status = if get(4).to_uppercase() == "EMITIDO" {
        "issued"
    } else {
        "cancelled"
    };
    PortalReceipt {
        number: get(3).replace(' ', ""),
        issue_date: portal_date_to_iso(&get(1)),
        client_ruc: get(6),
        client_name: get(7),
        amount: parse_amount(&get(11)),
        withholding: parse_amount(&get(12)),
        net: parse_amount(&get(13)),
        status: status.to_string(),
    }
}

fn portal_date_to_iso(value: &str) -> String {
    NaiveDate::parse_from_str(value.trim(), "%d/%m/%Y")
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn parse_amount(value: &str) -> f64 {
    value.replace(',', "").trim().parse::<f64>().unwrap_or(0.0)
}

fn normalize_ws(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
