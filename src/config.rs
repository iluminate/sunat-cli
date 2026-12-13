use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use dialoguer::{Confirm, Input, Password};
use serde::{Deserialize, Serialize};

/// Root directory for all local state: configuration, database, PDFs and the
/// Chromium profile.
pub fn base_dir() -> PathBuf {
    dirs::home_dir()
        .expect("home directory not found")
        .join(".sunat-cli")
}

pub fn config_path() -> PathBuf {
    base_dir().join("config.toml")
}

pub fn db_path() -> PathBuf {
    base_dir().join("rhe.db")
}

pub fn output_dir() -> PathBuf {
    base_dir().join("salida")
}

pub fn profile_dir() -> PathBuf {
    base_dir().join("perfil")
}

pub fn session_path() -> PathBuf {
    base_dir().join("sesion_sol.json")
}

pub fn ensure_dirs() -> Result<()> {
    for dir in [base_dir(), output_dir(), profile_dir()] {
        fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub ruc: String,
    pub sol_user: String,
    pub sol_password: String,
    #[serde(default)]
    pub headless: bool,
    #[serde(default = "default_true")]
    pub confirm: bool,
}

fn default_true() -> bool {
    true
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_path();
        if !path.exists() {
            bail!("No configuration found. Run: sunat-cli rxh config");
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if !valid_ruc(&self.ruc) {
            bail!("configuration error: ruc must be exactly 11 digits");
        }
        if self.sol_user.trim().is_empty() {
            bail!("configuration error: sol_user is empty");
        }
        if self.sol_password.is_empty() {
            bail!("configuration error: sol_password is empty");
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        ensure_dirs()?;
        let text = toml::to_string_pretty(self)?;
        let path = config_path();
        fs::write(&path, text).with_context(|| format!("could not write {}", path.display()))?;
        restrict_permissions(&path)?;
        Ok(())
    }
}

/// Ask for every required value, validating each one until it is correct, then
/// save the configuration to `~/.sunat-cli/config.toml` with owner-only access.
pub fn setup() -> Result<Config> {
    println!("SUNAT RHE setup\n");

    let ruc = prompt_valid("RUC (11 digits)", valid_ruc)?;
    let sol_user = prompt_valid("SOL user", |value| !value.trim().is_empty())?;
    let sol_password = loop {
        let value = Password::new().with_prompt("SOL password").interact()?;
        if value.is_empty() {
            eprintln!("SOL password cannot be empty.");
            continue;
        }
        break value;
    };
    let headless = Confirm::new()
        .with_prompt("Run the browser hidden? (a captcha still opens a window)")
        .default(true)
        .interact()?;
    let confirm = Confirm::new()
        .with_prompt("Ask for confirmation before emitting?")
        .default(true)
        .interact()?;

    let config = Config {
        ruc,
        sol_user,
        sol_password,
        headless,
        confirm,
    };
    config.validate()?;

    println!("\nRUC:          {}", config.ruc);
    println!("SOL user:     {}", config.sol_user);
    println!("SOL password: ********");
    println!(
        "Browser:      {}",
        if config.headless { "hidden" } else { "visible" }
    );
    println!(
        "Confirmation: {}",
        if config.confirm { "ask" } else { "skip" }
    );

    if !Confirm::new()
        .with_prompt("Save this configuration?")
        .default(true)
        .interact()?
    {
        bail!("configuration cancelled");
    }

    config.save()?;
    println!("\nConfiguration saved to {}", config_path().display());
    Ok(config)
}

fn prompt_valid<F>(label: &str, check: F) -> Result<String>
where
    F: Fn(&str) -> bool,
{
    loop {
        let value: String = Input::new().with_prompt(label).interact_text()?;
        let value = value.trim().to_string();
        if check(&value) {
            return Ok(value);
        }
        eprintln!("Invalid value, try again.");
    }
}

pub fn valid_ruc(value: &str) -> bool {
    let value = value.trim();
    value.len() == 11 && value.chars().all(|c| c.is_ascii_digit())
}

/// Locate a Chromium/Chrome binary. `CHROME_PATH` wins; otherwise the newest
/// Playwright download in `~/.cache/ms-playwright` is used, then anything
/// named like Chrome/Chromium on `PATH`.
pub fn chrome_executable() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("CHROME_PATH") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Ok(path);
        }
        bail!(
            "CHROME_PATH points to a file that does not exist: {}",
            path.display()
        );
    }

    if let Some(cache) = dirs::cache_dir() {
        let root = cache.join("ms-playwright");
        let mut versions = Vec::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let Some(version) = name.strip_prefix("chromium-") else {
                    continue;
                };
                let Ok(version) = version.parse::<u32>() else {
                    continue;
                };
                let dir = entry.path();
                for relative in ["chrome-linux64/chrome", "chrome-linux/chrome"] {
                    let candidate = dir.join(relative);
                    if candidate.is_file() {
                        versions.push((version, candidate));
                        break;
                    }
                }
            }
        }
        versions.sort_by_key(|(version, _)| *version);
        if let Some((_, path)) = versions.pop() {
            return Ok(path);
        }
    }

    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for name in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "chrome",
        ] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "no Chromium/Chrome binary found; install one, run `npx playwright install chromium`, \
         or point CHROME_PATH at the executable"
    )
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

/// Cookie as stored on disk. Compatible with the JSON format used by browsers:
/// the fields we need are name, value, domain, path, expires, httpOnly, secure
/// and sameSite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedCookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default, rename = "httpOnly")]
    pub http_only: bool,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, rename = "sameSite")]
    pub same_site: Option<String>,
}

fn default_path() -> String {
    "/".to_string()
}

/// Returns the saved cookies, or an empty list if there is no session yet.
pub fn read_cookies() -> Result<Vec<SavedCookie>> {
    let path = session_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
    let cookies: Vec<SavedCookie> =
        serde_json::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
    Ok(cookies)
}

pub fn write_cookies(cookies: &[SavedCookie]) -> Result<()> {
    ensure_dirs()?;
    let path = session_path();
    let text = serde_json::to_string(cookies)?;
    fs::write(&path, text).with_context(|| format!("could not write {}", path.display()))?;
    restrict_permissions(&path)?;
    Ok(())
}
