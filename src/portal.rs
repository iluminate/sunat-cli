use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EventRequestPaused, FailRequestParams,
};
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, CookieSameSite, ErrorReason, TimeSinceEpoch,
};
use chromiumoxide::cdp::browser_protocol::page::{
    EventJavascriptDialogOpening, HandleJavaScriptDialogParams,
};
use chromiumoxide::layout::Point;
use chromiumoxide::page::Page;
use futures::StreamExt;
use regex::Regex;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use crate::config::{self, Config, SavedCookie};
use crate::model::{Receipt, RetentionMode, WITHHOLDING_RATE, WITHHOLDING_THRESHOLD, round2};

const MENU_URL: &str = "https://ww1.sunat.gob.pe/ol-ti-itrheopciones/RHESunat.htm";
const EMISION_URL: &str = "https://ww1.sunat.gob.pe/ol-ti-itrheemision/emisionrhe.do";
const CONSULTA_URL: &str = "https://ww1.sunat.gob.pe/ol-ti-itrheconsemisor/consemisor.do";

const EMISION_LINK: &str = "a.btn-primary";
const CONSULTA_LINK: &str = "a.btn-info";
const EMISION_LINK_TEXT: &str = "EMISION RHE";
const CONSULTA_LINK_TEXT: &str = "DE EMISORES";

const POLL: Duration = Duration::from_millis(300);
const READY_JS: &str = "() => document.readyState !== 'loading'";
const LOGIN_JS: &str = "() => !!(document.querySelector('#formauth, #txtContrasena'))";

#[derive(Debug, thiserror::Error)]
pub enum PortalError {
    #[error("SUNAT asks to solve a captcha and the browser is hidden")]
    CaptchaPending,
    #[error("SUNAT did not log in: {0}")]
    Login(String),
    #[error("the emission form did not load at {url}: {detail}")]
    FormNotLoaded { url: String, detail: String },
    #[error("SUNAT did not accept the receipt data: {0}")]
    Rejected(String),
    #[error(
        "the portal proposes the date {portal} but the receipt requires {expected}; only today's date is allowed"
    )]
    WrongDate { portal: String, expected: String },
    #[error(
        "the portal calculated a withholding of S/ {portal:.2} and S/ {expected:.2} was expected; not continuing"
    )]
    WrongWithholding { portal: f64, expected: f64 },
    #[error("SUNAT exempts this receipt from retention; use --retention auto or --retention no")]
    RetentionExempt,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Data shown on SUNAT's preview page, before the receipt is emitted.
#[derive(Debug, Clone, Default)]
pub struct Preview {
    pub client: String,
    pub document: String,
    pub concept: String,
    pub amount_in_words: String,
    pub date: String,
    pub payment: String,
    pub clause: String,
    /// Client name validated by SUNAT.
    pub client_name: String,
    /// SUNAT removed the withholding option for this issuer.
    pub exonerated: bool,
    pub withholding: f64,
    pub net: f64,
}

impl Preview {
    pub fn client_name(&self) -> &str {
        if self.client.is_empty() {
            "-"
        } else {
            &self.client
        }
    }
}

pub struct Portal {
    browser: Browser,
    page: Page,
    tasks: Vec<JoinHandle<()>>,
    alerts: Arc<Mutex<Vec<String>>>,
    blocked: Arc<Mutex<Vec<String>>>,
    visible: bool,
}

impl Portal {
    pub async fn open(visible: bool, dry_run: bool) -> Result<Self, PortalError> {
        config::ensure_dirs()?;
        let executable = config::chrome_executable()?;

        let mut builder = BrowserConfig::builder()
            .chrome_executable(&executable)
            .user_data_dir(config::profile_dir())
            .window_size(1280, 900)
            .enable_request_intercept()
            .arg("--disable-dev-shm-usage")
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--lang=es-PE,es");
        builder = if visible {
            builder.with_head()
        } else {
            builder.new_headless_mode()
        };
        let browser_config = builder.build().map_err(|error| {
            PortalError::Other(anyhow!("invalid browser configuration: {error}"))
        })?;

        let (browser, mut handler) = Browser::launch(browser_config).await.map_err(|error| {
            PortalError::Other(anyhow!(error).context(format!(
                "could not launch Chromium at {} (set CHROME_PATH to override)",
                executable.display()
            )))
        })?;

        // The CDP connection is driven by this stream: it must be polled for the
        // whole session or every browser call stalls.
        let handler_task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if event.is_err() {
                    break;
                }
            }
        });

        let page = browser.new_page("about:blank").await.map_err(|error| {
            PortalError::Other(anyhow!(error).context("could not open a browser tab"))
        })?;

        let alerts = Arc::new(Mutex::new(Vec::new()));
        let blocked = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = vec![handler_task];
        attach_guards(
            &page,
            dry_run,
            Arc::clone(&alerts),
            Arc::clone(&blocked),
            &mut tasks,
        )
        .await?;

        let portal = Self {
            browser,
            page,
            tasks,
            alerts,
            blocked,
            visible,
        };
        portal.restore_session().await?;
        Ok(portal)
    }

    pub async fn shutdown(mut self) {
        // Closing needs the handler stream alive; stop the auxiliary tasks after.
        let _ = self.browser.close().await;
        for task in self.tasks.drain(..) {
            task.abort();
        }
        let _ = self.browser.wait().await;
    }

    /// Open the RHE menu, log in if SUNAT asks for it and leave the browser on
    /// the emission form.
    pub async fn login(&mut self, config: &Config) -> Result<(), PortalError> {
        goto(&self.page, MENU_URL).await?;
        wait_ready(&self.page, Duration::from_secs(60)).await;
        self.close_modals().await;

        click_by_text(
            &self.page,
            EMISION_LINK,
            EMISION_LINK_TEXT,
            Duration::from_secs(60),
        )
        .await
        .map_err(PortalError::Other)?;

        let shown = wait_js(
            &self.page,
            "() => !!(document.querySelector('#txtRuc, #selTipodocide, #form-busqueda-avanzada'))",
            Duration::from_secs(60),
        )
        .await;
        if !shown {
            return Err(PortalError::Login(
                "SUNAT showed neither the SOL login nor the RHE module".to_string(),
            ));
        }
        if is_login(&self.page).await {
            complete_login(&self.page, config, self.visible).await?;
        }
        self.ensure_form().await
    }

    /// Log in straight into the receipt query module (used by `list`).
    pub async fn open_query(&mut self, config: &Config) -> Result<(), PortalError> {
        goto(&self.page, MENU_URL).await?;
        wait_ready(&self.page, Duration::from_secs(60)).await;
        self.close_modals().await;

        if click_by_text(
            &self.page,
            CONSULTA_LINK,
            CONSULTA_LINK_TEXT,
            Duration::from_secs(20),
        )
        .await
        .is_ok()
        {
            wait_ready(&self.page, Duration::from_secs(60)).await;
        } else {
            goto(&self.page, CONSULTA_URL).await?;
            wait_ready(&self.page, Duration::from_secs(60)).await;
        }
        self.close_modals().await;

        let shown = wait_js(
            &self.page,
            "() => !!(document.querySelector('#txtRuc, #form-busqueda-avanzada'))",
            Duration::from_secs(60),
        )
        .await;
        if !shown {
            return Err(PortalError::Login(
                "SUNAT did not open the receipt query page".to_string(),
            ));
        }
        if is_login(&self.page).await {
            complete_login(&self.page, config, self.visible).await?;
        }

        let ready = wait_js(
            &self.page,
            "() => !!(document.querySelector('#form-busqueda-avanzada'))",
            Duration::from_secs(60),
        )
        .await;
        if !ready {
            return Err(PortalError::Login(
                "SUNAT did not open the receipt query form after logging in".to_string(),
            ));
        }
        Ok(())
    }

    /// The query module keeps its own authorization: opening it in a second tab
    /// (with the same SOL session) lets the HTTP client use those cookies.
    pub async fn authorize_query(&mut self, config: &Config) -> Result<(), PortalError> {
        let page = self
            .browser
            .new_page("about:blank")
            .await
            .map_err(|error| {
                PortalError::Other(anyhow!(error).context("could not open a second tab"))
            })?;
        attach_guards(
            &page,
            false,
            Arc::clone(&self.alerts),
            Arc::clone(&self.blocked),
            &mut self.tasks,
        )
        .await?;

        let result = async {
            goto(&page, CONSULTA_URL).await?;
            wait_ready(&page, Duration::from_secs(60)).await;
            let shown = wait_js(
                &page,
                "() => !!(document.querySelector('#txtRuc, #form-busqueda-avanzada'))",
                Duration::from_secs(60),
            )
            .await;
            if !shown {
                return Err(PortalError::Login(
                    "SUNAT did not open the receipt query page".to_string(),
                ));
            }
            if is_login(&page).await {
                complete_login(&page, config, self.visible).await?;
            }
            Ok(())
        }
        .await;
        let _ = page.close().await;
        result?;

        if is_login(&self.page).await {
            goto(&self.page, EMISION_URL).await?;
            wait_ready(&self.page, Duration::from_secs(60)).await;
            self.close_modals().await;
            if is_login(&self.page).await {
                complete_login(&self.page, config, self.visible).await?;
            }
        }
        self.ensure_form().await
    }

    pub async fn save_session(&self) -> Result<()> {
        let cookies = self
            .browser
            .get_cookies()
            .await
            .context("could not read the browser cookies")?;
        let saved: Vec<SavedCookie> = cookies
            .iter()
            .filter(|cookie| cookie.domain.contains("sunat.gob.pe"))
            .map(|cookie| SavedCookie {
                name: cookie.name.clone(),
                value: cookie.value.clone(),
                domain: cookie.domain.clone(),
                path: cookie.path.clone(),
                expires: (cookie.expires >= 0.0).then_some(cookie.expires),
                http_only: cookie.http_only,
                secure: cookie.secure,
                same_site: cookie
                    .same_site
                    .as_ref()
                    .map(|value| value.as_ref().to_string()),
            })
            .collect();
        config::write_cookies(&saved)
    }

    async fn restore_session(&self) -> Result<(), PortalError> {
        let saved = config::read_cookies()?;
        if saved.is_empty() {
            return Ok(());
        }

        let mut cookies = Vec::with_capacity(saved.len());
        for cookie in saved {
            let path = if cookie.path.is_empty() {
                "/".to_string()
            } else {
                cookie.path.clone()
            };
            let mut builder = CookieParam::builder()
                .name(cookie.name)
                .value(cookie.value)
                .path(path)
                .secure(cookie.secure)
                .http_only(cookie.http_only);
            if !cookie.domain.is_empty() {
                builder = builder.domain(cookie.domain);
            }
            if let Some(expires) = cookie.expires.filter(|value| *value > 0.0) {
                builder = builder.expires(TimeSinceEpoch::new(expires));
            }
            if let Some(same_site) = cookie
                .same_site
                .and_then(|value| value.parse::<CookieSameSite>().ok())
            {
                builder = builder.same_site(same_site);
            }
            let param = builder
                .build()
                .map_err(|error| PortalError::Other(anyhow!("invalid saved cookie: {error}")))?;
            cookies.push(param);
        }

        if !cookies.is_empty() {
            self.browser.set_cookies(cookies).await.map_err(|error| {
                PortalError::Other(anyhow!(error).context("could not restore the SUNAT session"))
            })?;
        }
        Ok(())
    }

    /// Fill steps 1 and 2 of the wizard and return SUNAT's preview.
    pub async fn prepare(&mut self, receipt: &Receipt) -> Result<Preview, PortalError> {
        self.close_modals().await;
        if is_login(&self.page).await {
            return Err(PortalError::Login(format!(
                "the SOL session was lost before completing the receipt; SUNAT shows the login at {}",
                self.url().await
            )));
        }
        if !wait_visible(&self.page, "#selTipodocide", Duration::from_secs(30)).await {
            return Err(PortalError::FormNotLoaded {
                url: self.url().await,
                detail: "the document type selector is not present".to_string(),
            });
        }

        // Step 1: payment type, client document and SUNAT validation.
        click_required(&self.page, "#formaPago1").await?;
        select_required(&self.page, "#selTipodocide", "6").await?;
        set_value_required(&self.page, "#txtNumdocide", &receipt.ruc).await?;
        click_required(&self.page, "#validar").await?;

        let validated = wait_js(
            &self.page,
            r#"() => {
                const el = document.querySelector('#txtNombreCliente, #txtNombrecliente');
                if (!el) return false;
                const value = (el.value || '').trim();
                return value !== '' && value !== '-';
            }"#,
            Duration::from_secs(30),
        )
        .await;
        if !validated {
            let detail = self.failure_detail().await;
            return Err(PortalError::Rejected(format!(
                "SUNAT could not validate RUC {}: {detail}",
                receipt.ruc
            )));
        }

        let client_name = js_string(
            &self.page,
            r#"() => {
                const el = document.querySelector('#txtNombreCliente, #txtNombrecliente');
                return el ? (el.value || '').trim() : '';
            }"#,
        )
        .await
        .unwrap_or_default();

        click_required(&self.page, "#enviar").await?;
        if !wait_visible(&self.page, "#txtMotivo", Duration::from_secs(60)).await {
            let detail = self.failure_detail().await;
            return Err(PortalError::Rejected(format!(
                "the service step did not load: {detail}"
            )));
        }

        // Step 2: service data.
        let portal_date = input_value(&self.page, "#txtFechaEmision").await?;
        if portal_date.trim() != receipt.issue_date {
            return Err(PortalError::WrongDate {
                portal: portal_date.trim().to_string(),
                expected: receipt.issue_date.clone(),
            });
        }

        check_required(&self.page, "#rbtnIndgratuito_no").await?;
        set_value_required(&self.page, "#txtMotivo", &receipt.description).await?;
        check_required(&self.page, "#rbtnIndrenta_A").await?;

        if !is_checked(&self.page, "#rbtnIndpago_si").await {
            check_required(&self.page, "#rbtnIndpago_si").await?;
            sleep(Duration::from_millis(400)).await;
        }
        select_required(&self.page, "#selMediopago", &receipt.payment_method).await?;
        select_required(&self.page, "#selMoneda", "PEN").await?;
        set_value_required(
            &self.page,
            "#txtCantidad",
            &format!("{:.2}", receipt.amount),
        )
        .await?;
        // The portal recalculates on blur; give it a moment before reading.
        sleep(Duration::from_millis(800)).await;

        // SUNAT removes the "yes" option for issuers that are exempt from
        // retention, so the portal's decision wins over the requested mode.
        let can_withhold = element_available(&self.page, "#rbtnIndretencion_si").await;
        let mut exonerated = !can_withhold;
        let mut apply = match receipt.retention_mode {
            RetentionMode::No => false,
            RetentionMode::Auto => can_withhold && receipt.amount > WITHHOLDING_THRESHOLD,
            RetentionMode::Yes => {
                if !can_withhold {
                    return Err(PortalError::RetentionExempt);
                }
                true
            }
        };

        if apply {
            check_required(&self.page, "#rbtnIndretencion_si").await?;
            // SUNAT warns when retention does not correspond for this issuer,
            // even when the option is still visible. Follow its decision.
            sleep(Duration::from_millis(700)).await;
            let alerts = self.alerts_snapshot();
            if alerts.iter().any(|alert| is_no_retention_alert(alert)) {
                if receipt.retention_mode == RetentionMode::Yes {
                    return Err(PortalError::RetentionExempt);
                }
                self.clear_alerts();
                exonerated = true;
                apply = false;
            }
        }
        if !apply {
            check_required(&self.page, "#rbtnIndretencion_no").await?;
        }
        // Selecting a radio recalculates the totals with the final amount.
        sleep(Duration::from_millis(500)).await;

        let portal_withholding = input_amount(&self.page, "#txtRetencion").await?;
        let expected = if apply {
            let rate = input_amount(&self.page, "#porcentaje").await?;
            let rate = if rate > 0.0 && rate <= 1.0 {
                rate
            } else {
                WITHHOLDING_RATE
            };
            round2(receipt.amount * rate)
        } else {
            0.0
        };
        if (portal_withholding - expected).abs() > 0.01 {
            return Err(PortalError::WrongWithholding {
                portal: portal_withholding,
                expected,
            });
        }

        click_required(&self.page, "#btnContinuarRHE").await?;
        if !wait_visible(&self.page, "#btnEmitir", Duration::from_secs(30)).await {
            let detail = self.failure_detail().await;
            return Err(PortalError::Rejected(detail));
        }
        let alerts = self.alerts_snapshot();
        if !alerts.is_empty() {
            return Err(PortalError::Rejected(alerts.join("; ")));
        }

        let mut preview = self.read_preview().await?;
        preview.client_name = client_name;
        preview.exonerated = exonerated;
        preview.withholding = portal_withholding;
        preview.net = round2(receipt.amount - portal_withholding);
        Ok(preview)
    }

    /// Press "Emitir recibo" on the preview. THIS EMITS THE RECEIPT.
    pub async fn confirm(&mut self) -> Result<String, PortalError> {
        click_required(&self.page, "#btnEmitir").await?;
        let shown = wait_js(
            &self.page,
            r#"() => !!document.body && (document.body.innerText || '').includes('Descargar en Formato PDF')"#,
            Duration::from_secs(120),
        )
        .await;
        if !shown {
            return Err(PortalError::Rejected(self.failure_detail().await));
        }
        let text = js_string(&self.page, "() => document.body.innerText").await?;
        Ok(extract_receipt_number(&text).unwrap_or_default())
    }

    pub fn blocked_snapshot(&self) -> Vec<String> {
        lock(&self.blocked).clone()
    }

    fn alerts_snapshot(&self) -> Vec<String> {
        lock(&self.alerts).clone()
    }

    fn clear_alerts(&self) {
        lock(&self.alerts).clear();
    }

    async fn read_preview(&self) -> Result<Preview, PortalError> {
        const SCRIPT: &str = r#"() => {
            const text = id => {
                const el = document.getElementById(id);
                return el ? (el.innerText || '').replace(/\s+/g, ' ').trim() : '';
            };
            return {
                client: text('divCliente'),
                document: text('divRucCliente'),
                concept: text('divConcepto'),
                amount_in_words: text('divMonto'),
                date: text('divFecha'),
                payment: text('divTipoTransaccion'),
                clause: text('divInciso')
            };
        }"#;
        let value: serde_json::Value = js_value(&self.page, SCRIPT).await?;
        Ok(Preview {
            client: string_field(&value, "client"),
            document: string_field(&value, "document"),
            concept: string_field(&value, "concept"),
            amount_in_words: string_field(&value, "amount_in_words"),
            date: string_field(&value, "date"),
            payment: string_field(&value, "payment"),
            clause: string_field(&value, "clause"),
            ..Default::default()
        })
    }

    async fn ensure_form(&mut self) -> Result<(), PortalError> {
        if wait_visible(&self.page, "#selTipodocide", Duration::from_secs(20)).await {
            self.close_modals().await;
            return Ok(());
        }

        goto(&self.page, EMISION_URL).await?;
        wait_ready(&self.page, Duration::from_secs(60)).await;
        self.close_modals().await;
        if wait_visible(&self.page, "#selTipodocide", Duration::from_secs(60)).await {
            return Ok(());
        }

        let url = self.url().await;
        if is_login(&self.page).await {
            return Err(PortalError::Login(format!(
                "SUNAT asked for the login again at {url}"
            )));
        }
        Err(PortalError::FormNotLoaded {
            url,
            detail: "the document type selector is not present; SUNAT may have changed the portal"
                .to_string(),
        })
    }

    async fn close_modals(&self) {
        sleep(Duration::from_millis(800)).await;
        let _ = js_value(
            &self.page,
            r#"() => {
                for (const selector of ['#divModalCampanaBak', '#divModalCampana', '#divModalFin']) {
                    const el = document.querySelector(selector);
                    if (el) el.remove();
                }
                document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
                return true;
            }"#,
        )
        .await;
    }

    async fn url(&self) -> String {
        self.page
            .url()
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| "about:blank".to_string())
    }

    async fn failure_detail(&self) -> String {
        let alerts = self.alerts_snapshot();
        if !alerts.is_empty() {
            return alerts.join("; ");
        }
        match visible_errors(&self.page).await {
            Ok(detail) if !detail.is_empty() => detail,
            _ => format!("SUNAT did not show a message ({})", self.url().await),
        }
    }
}

// ---------------------------------------------------------------------------
// Page helpers
// ---------------------------------------------------------------------------

async fn attach_guards(
    page: &Page,
    dry_run: bool,
    alerts: Arc<Mutex<Vec<String>>>,
    blocked: Arc<Mutex<Vec<String>>>,
    tasks: &mut Vec<JoinHandle<()>>,
) -> Result<(), PortalError> {
    // Alert/confirm dialogs block the page until they are answered; record the
    // message so it can be reported, then dismiss it.
    let mut dialogs = page
        .event_listener::<EventJavascriptDialogOpening>()
        .await
        .map_err(|error| {
            PortalError::Other(anyhow!(error).context("could not listen for page dialogs"))
        })?;
    let dialog_page = page.clone();
    tasks.push(tokio::spawn(async move {
        while let Some(event) = dialogs.next().await {
            lock(&alerts).push(event.message.clone());
            let _ = dialog_page
                .execute(HandleJavaScriptDialogParams::new(false))
                .await;
        }
    }));

    // Fetch domain is enabled in the browser configuration, so every request
    // must be continued or aborted explicitly.
    let mut paused = page
        .event_listener::<EventRequestPaused>()
        .await
        .map_err(|error| {
            PortalError::Other(anyhow!(error).context("could not listen for requests"))
        })?;
    let request_page = page.clone();
    tasks.push(tokio::spawn(async move {
        while let Some(event) = paused.next().await {
            let url = event.request.url.to_lowercase();
            // The preview form submits to emisionrhe.do?action=grabaReciboHonorarios.
            let must_block = dry_run && url.contains("graba");
            if must_block {
                lock(&blocked).push(event.request.url.clone());
                let _ = request_page
                    .execute(FailRequestParams::new(
                        event.request_id.clone(),
                        ErrorReason::Aborted,
                    ))
                    .await;
            } else {
                let _ = request_page
                    .execute(ContinueRequestParams::new(event.request_id.clone()))
                    .await;
            }
        }
    }));

    Ok(())
}

async fn complete_login(page: &Page, config: &Config, visible: bool) -> Result<(), PortalError> {
    set_value_required(page, "#txtRuc", &config.ruc).await?;
    set_value_required(page, "#txtUsuario", &config.sol_user).await?;
    set_value_required(page, "#txtContrasena", &config.sol_password).await?;
    handle_captcha(page, visible).await?;
    click_required(page, "#btnAceptar").await?;

    let gone = wait_js(
        page,
        "() => !document.querySelector('#formauth, #txtContrasena')",
        Duration::from_secs(90),
    )
    .await;
    if !gone {
        let detail = visible_errors(page).await.unwrap_or_default();
        return Err(PortalError::Login(if detail.is_empty() {
            "the login form is still visible (captcha not solved or credentials rejected)"
                .to_string()
        } else {
            detail
        }));
    }
    // SUNAT goes through an SSO page ("Acceso autorizado!") before the module.
    let _ = wait_js(
        page,
        "() => !location.href.includes('xssecurity')",
        Duration::from_secs(60),
    )
    .await;
    wait_ready(page, Duration::from_secs(30)).await;
    Ok(())
}

async fn handle_captcha(page: &Page, visible: bool) -> Result<(), PortalError> {
    let present = wait_js(
        page,
        r#"() => !!document.querySelector('iframe[src*="recaptcha"]')"#,
        Duration::from_secs(20),
    )
    .await;
    if !present {
        return Ok(());
    }

    let solved = || async {
        js_bool(
            page,
            r#"() => Array.from(document.querySelectorAll('[name="g-recaptcha-response"]'))
                    .some(el => el.value && el.value.length > 20)"#,
        )
        .await
    };
    if solved().await {
        return Ok(());
    }

    // The checkbox lives inside a cross-origin iframe, so DOM calls cannot
    // reach it; a native click at its coordinates is delivered anyway.
    if let Some((x, y)) = captcha_anchor(page).await {
        let _ = page.click(Point::new(x + 32.0, y + 39.0)).await;
    }

    if wait_for(Duration::from_secs(4), solved).await {
        return Ok(());
    }
    if !visible {
        return Err(PortalError::CaptchaPending);
    }

    println!(
        "SUNAT shows a captcha challenge: solve it in the browser window (tick the box and pick \
         the images if asked). Waiting up to 3 minutes..."
    );
    if wait_for(Duration::from_secs(180), solved).await {
        return Ok(());
    }
    Err(PortalError::Login(
        "the captcha was not solved within 3 minutes".to_string(),
    ))
}

/// Top-left corner of the reCAPTCHA checkbox iframe, in viewport coordinates.
async fn captcha_anchor(page: &Page) -> Option<(f64, f64)> {
    let value = js_value(
        page,
        r#"() => {
            const frame = document.querySelector('iframe[src*="recaptcha/api2/anchor"]');
            if (!frame) return null;
            const rect = frame.getBoundingClientRect();
            if (rect.width <= 0 || rect.height <= 0) return null;
            return [rect.x, rect.y];
        }"#,
    )
    .await
    .ok()?;
    let values = value.as_array()?;
    Some((values.first()?.as_f64()?, values.get(1)?.as_f64()?))
}

async fn wait_for<F, Fut>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = Instant::now();
    loop {
        if check().await {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        sleep(POLL).await;
    }
}

async fn wait_js(page: &Page, script: &str, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if js_bool(page, script).await {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        sleep(POLL).await;
    }
}

async fn wait_ready(page: &Page, timeout: Duration) {
    let _ = wait_js(page, READY_JS, timeout).await;
}

async fn wait_element(page: &Page, selector: &str, timeout: Duration) -> bool {
    let script = format!(
        "() => document.querySelector({}) !== null",
        js_string_literal(selector)
    );
    wait_js(page, &script, timeout).await
}

async fn wait_visible(page: &Page, selector: &str, timeout: Duration) -> bool {
    let script = format!(
        "() => {{ const el = document.querySelector({}); if (!el) return false; \
         const rect = el.getBoundingClientRect(); return rect.width > 0 || rect.height > 0; }}",
        js_string_literal(selector)
    );
    wait_js(page, &script, timeout).await
}

async fn js_bool(page: &Page, script: &str) -> bool {
    match page.evaluate_function(script).await {
        Ok(result) => result.into_value::<bool>().unwrap_or(false),
        // During a navigation the execution context is replaced; keep polling.
        Err(_) => false,
    }
}

async fn js_string(page: &Page, script: &str) -> Result<String> {
    let value = js_value(page, script).await?;
    Ok(match value {
        serde_json::Value::String(text) => text,
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    })
}

async fn js_value(page: &Page, script: &str) -> Result<serde_json::Value> {
    page.evaluate_function(script)
        .await
        .context("the page script failed")?
        .into_value()
        .context("the page returned an unexpected value")
}

async fn goto(page: &Page, url: &str) -> Result<()> {
    page.goto(url)
        .await
        .with_context(|| format!("could not open {url}"))?;
    Ok(())
}

async fn is_login(page: &Page) -> bool {
    js_bool(page, LOGIN_JS).await
}

async fn is_checked(page: &Page, selector: &str) -> bool {
    let script = format!(
        "() => {{ const el = document.querySelector({}); return !!(el && el.checked); }}",
        js_string_literal(selector)
    );
    js_bool(page, &script).await
}

async fn element_available(page: &Page, selector: &str) -> bool {
    let script = format!(
        "() => {{ const el = document.querySelector({}); \
         return !!(el && !el.disabled && el.offsetParent !== null); }}",
        js_string_literal(selector)
    );
    js_bool(page, &script).await
}

async fn click(page: &Page, selector: &str) -> Result<bool> {
    let script = format!(
        "() => {{ const el = document.querySelector({}); if (!el) return false; \
         el.scrollIntoView({{ block: 'center' }}); el.click(); return true; }}",
        js_string_literal(selector)
    );
    match page.evaluate_function(&script).await {
        Ok(result) => Ok(result.into_value::<bool>().unwrap_or(false)),
        // A click that starts a navigation destroys the execution context before
        // the result arrives; the element existed, so treat it as clicked.
        Err(_) => Ok(true),
    }
}

async fn click_required(page: &Page, selector: &str) -> Result<()> {
    if !wait_visible(page, selector, Duration::from_secs(60)).await {
        bail!("element '{selector}' was not found or is not visible");
    }
    if !click(page, selector).await? {
        bail!("could not click '{selector}'");
    }
    Ok(())
}

async fn click_by_text(page: &Page, selector: &str, needle: &str, timeout: Duration) -> Result<()> {
    let script = format!(
        r#"() => {{ const els = [...document.querySelectorAll({selector})];
         const el = els.find(e => ((e.innerText || '').replace(/\s+/g, ' ').trim().toUpperCase()).includes({needle}));
         if (!el) return false; el.scrollIntoView({{ block: 'center' }}); el.click(); return true; }}"#,
        selector = js_string_literal(selector),
        needle = js_string_literal(&needle.to_uppercase())
    );
    let started = Instant::now();
    loop {
        match page.evaluate_function(&script).await {
            Ok(result) => {
                if result.into_value::<bool>().unwrap_or(false) {
                    return Ok(());
                }
            }
            // The click navigated away; the following wait reports any real issue.
            Err(_) => return Ok(()),
        }
        if started.elapsed() >= timeout {
            bail!("menu option '{needle}' was not found");
        }
        sleep(POLL).await;
    }
}

async fn set_value(page: &Page, selector: &str, value: &str) -> bool {
    let script = format!(
        "() => {{ const el = document.querySelector({}); if (!el) return false; \
         el.focus(); el.value = {}; \
         el.dispatchEvent(new Event('input', {{ bubbles: true }})); \
         el.dispatchEvent(new Event('change', {{ bubbles: true }})); \
         el.dispatchEvent(new KeyboardEvent('keyup', {{ bubbles: true, key: 'Unidentified' }})); \
         el.blur(); return true; }}",
        js_string_literal(selector),
        js_string_literal(value)
    );
    js_bool(page, &script).await
}

async fn set_value_required(page: &Page, selector: &str, value: &str) -> Result<()> {
    if !wait_visible(page, selector, Duration::from_secs(60)).await {
        bail!("field '{selector}' was not found or is not visible");
    }
    if !set_value(page, selector, value).await {
        bail!("could not fill '{selector}'");
    }
    Ok(())
}

async fn check_required(page: &Page, selector: &str) -> Result<()> {
    if !wait_element(page, selector, Duration::from_secs(30)).await {
        bail!("option '{selector}' was not found");
    }
    let script = format!(
        "() => {{ const el = document.querySelector({}); if (!el) return false; \
         if (!el.checked) el.click(); return true; }}",
        js_string_literal(selector)
    );
    if !js_bool(page, &script).await {
        bail!("could not select '{selector}'");
    }
    Ok(())
}

async fn select_required(page: &Page, selector: &str, value: &str) -> Result<()> {
    if !wait_visible(page, selector, Duration::from_secs(60)).await {
        bail!("field '{selector}' was not found or is not visible");
    }
    let has_option = format!(
        "() => {{ const el = document.querySelector({selector}); if (!el) return false; \
         return Array.from(el.options || []).some(option => option.value === {value}); }}",
        selector = js_string_literal(selector),
        value = js_string_literal(value)
    );
    if !wait_js(page, &has_option, Duration::from_secs(20)).await {
        bail!("option '{value}' is not available in '{selector}'");
    }
    let select = format!(
        "() => {{ const el = document.querySelector({selector}); if (!el) return false; \
         el.value = {value}; \
         if (el.value !== {value}) return false; \
         el.dispatchEvent(new Event('input', {{ bubbles: true }})); \
         el.dispatchEvent(new Event('change', {{ bubbles: true }})); \
         return true; }}",
        selector = js_string_literal(selector),
        value = js_string_literal(value)
    );
    if !js_bool(page, &select).await {
        bail!("could not select '{value}' in '{selector}'");
    }
    Ok(())
}

async fn input_value(page: &Page, selector: &str) -> Result<String> {
    let script = format!(
        "() => {{ const el = document.querySelector({}); return el ? String(el.value ?? '') : ''; }}",
        js_string_literal(selector)
    );
    js_string(page, &script).await
}

async fn input_amount(page: &Page, selector: &str) -> Result<f64> {
    let value = input_value(page, selector).await?;
    Ok(value.replace(',', "").trim().parse::<f64>().unwrap_or(0.0))
}

async fn visible_errors(page: &Page) -> Result<String> {
    const SCRIPT: &str = r#"() => Array.from(document.querySelectorAll(
            '.alert, .error, .has-error, .help-block, [role=alert], #fails, #divMensajeError'))
        .filter(el => el.offsetParent !== null)
        .map(el => (el.innerText || '').trim())
        .filter(Boolean)
        .join(' | ')"#;
    js_string(page, SCRIPT).await
}

fn js_string_literal(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// SUNAT's warning when the issuer is exempt from retention.
fn is_no_retention_alert(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("no corresponder") && message.contains("retenci")
}

fn string_field(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|field| field.as_str())
        .unwrap_or_default()
        .to_string()
}

fn extract_receipt_number(text: &str) -> Option<String> {
    let pattern = Regex::new(r"(?i)\b(E\d{3})\s*-?\s*0*(\d+)\b").ok()?;
    let captures = pattern.captures(text)?;
    Some(format!(
        "{}-{}",
        captures.get(1)?.as_str().to_uppercase(),
        captures.get(2)?.as_str()
    ))
}
