# sunat-cli

Command-line tool to issue and list Peruvian electronic receipts for professional
services (**RHE**, *Recibo por Honorarios Electrónico*) through the SUNAT portal.

The tool drives a real Chromium browser for the parts SUNAT only offers through
its web wizard (login, captcha, form steps), then reuses the SOL session cookies
to query issued receipts and download their PDFs over plain HTTP.

Only four commands exist:

```
sunat-cli rxh config
sunat-cli rxh emit ...
sunat-cli rxh list
sunat-cli rxh show E001-119
```

## Install

On Linux x86_64, install the latest release:

```sh
curl -fsSL https://raw.githubusercontent.com/iluminate/sunat-cli/main/install.sh | bash
```

The script downloads the release, verifies its SHA-256 checksum and installs the
binary in `~/.local/bin` (make sure that directory is on your `PATH`).

Pin a version or choose another directory with environment variables:

```sh
curl -fsSL https://raw.githubusercontent.com/iluminate/sunat-cli/main/install.sh \
  | SUNAT_CLI_VERSION=v0.3.1 bash

curl -fsSL https://raw.githubusercontent.com/iluminate/sunat-cli/main/install.sh \
  | SUNAT_CLI_INSTALL_DIR="$HOME/bin" bash
```

To uninstall, delete the binary:

```sh
rm ~/.local/bin/sunat-cli
```

Your configuration and data in `~/.sunat-cli` are kept; remove that directory
too if you want to delete them.

## Requirements

- Linux x86_64 for the prebuilt binaries; other platforms must build from
  source.
- Rust 1.85 or newer (the crate uses edition 2024) when building from source.
- Chromium or Google Chrome. The binary is auto-detected in this order:
  1. `CHROME_PATH` environment variable.
  2. The newest Playwright download under `~/.cache/ms-playwright/chromium-*/`.
  3. `google-chrome`, `google-chrome-stable`, `chromium`, `chromium-browser` or
     `chrome` on `PATH`.

If you already use Playwright, `npx playwright install chromium` is enough.

## Build

```sh
cargo build --release
install -Dm755 target/release/sunat-cli ~/.local/bin/sunat-cli
```

## Configuration

```sh
sunat-cli rxh config
```

The command asks, validating every answer, for:

| Value | Meaning |
| --- | --- |
| RUC | Your own RUC (11 digits), the issuer of the receipts. |
| SOL user | Your SUNAT SOL user. |
| SOL password | Hidden while typing. |
| Run the browser hidden | Whether Chromium runs headless. A captcha still opens a window. |
| Ask for confirmation | Whether `emit` asks before pressing **Emitir**. |

It is written to `~/.sunat-cli/config.toml` with owner-only permissions (`0600`).
Run it again at any time to change the values. Configurations created before
`confirm` existed keep asking for confirmation until you run `rxh config` again
or add `confirm = false` manually.

## Issuing a receipt

```sh
sunat-cli rxh emit \
  --ruc 20123456789 \
  --amount 1500 \
  --description "Software development services, November"
```

| Option | Required | Default | Description |
| --- | --- | --- | --- |
| `--ruc` | yes | | Client RUC (11 digits). |
| `--amount` | yes | | Amount in soles, before withholding. |
| `--description` | yes | | Service description; normalized to a single line and uppercased. |
| `--client-name` | no | empty | Only informational; SUNAT fills the legal name after validating the RUC. |
| `--payment-method` | no | `deposit` | `deposit`, `bank_draft`, `transfer`, `payment_order`, `debit_card`, `credit_card`, `check`, `cash`, or a code `001`–`013`. |
| `--retention` | no | `no` | `no` exempts the receipt (default); `auto` applies 8% only when the amount exceeds S/ 1,500, unless SUNAT exempts the issuer; `yes` forces 8% and stops if SUNAT does not allow it. |
| `--dry-run` | no | off | Fills the form and shows SUNAT's preview, but never emits. |
| `--yes` | no | off | Skips the confirmation prompt. Useful for scripts. |
| `--force` | no | off | Emits even if the same receipt was already issued today. |

The flow is:

1. Log in to SUNAT. Headless by default; the "I'm not a robot" box is clicked
   automatically. If Google asks for the image challenge, the browser is opened
   so you can solve it, and the command continues automatically.
2. Authorize the receipt query module and check today's receipts for duplicates
   (same client RUC and amount). `--force` skips the rejection.
3. Fill the wizard up to SUNAT's preview and print it.
4. Ask for confirmation (unless `--yes` is used or `confirm` is `false` in the
   configuration), press **Emitir**, and read the receipt number from the
   confirmation page.
5. Download the PDF and store the result in the local database.

The client name validated by SUNAT is stored even when `--client-name` is
omitted, so the receipt is complete before the next `rxh list`.

After pressing **Emitir** the receipt may exist even if the confirmation page
fails. In that case the tool searches SUNAT for the new receipt and never
retries blindly. If it still cannot confirm it, it records the attempt with
status `verify` and asks you to run `sunat-cli rxh list` before trying again.

### Dry run

```sh
sunat-cli rxh emit --ruc 20123456789 --amount 2500 \
  --description "Consulting" --dry-run
```

The browser stops at the preview and no receipt is emitted. As a second safety
layer, any request whose URL contains `graba` (the portal saves receipts through
`emisionrhe.do?action=grabaReciboHonorarios`) is aborted at the network level,
so even a manual click on **Emitir** cannot save anything.

## Listing receipts

```sh
sunat-cli rxh list
```

No arguments. It queries SUNAT from January 1 of the current year through today,
merges the result into the local SQLite database and prints a table with the
number, date, client, amounts and status. It also fills any missing service
descriptions and client names from SUNAT, once per receipt.

If the saved SOL session is missing or expired, the command logs in first (with
the same captcha fallback) and retries.

## Showing one receipt

```sh
sunat-cli rxh show E001-119
```

It reads the local database first. If the description is missing (for example,
because the receipt was imported by `rxh list`), it fetches it from SUNAT's
receipt page and caches it, so later runs are local. Use `--offline` to skip
that request. The number is normalized, so `E001-119`, `e001 119`, `E001119`
and `E001 - 119` all address the same receipt.

The detail includes the status, issue date, client, description, amount,
withholding, net, payment method, income clause, PDF path (with an `exists` or
`missing` marker), creation time and, when present, the recorded error.

For scripts, print the same record as JSON:

```sh
sunat-cli rxh show E001-119 --json
```

The JSON adds `payment_method_name` and `pdf_exists`. If the receipt is not in
the local database, the command exits with an error and suggests running
`sunat-cli rxh list` first.

## Business rules

- Withholding is disabled by default (`--retention no`). With
  `--retention auto` it is **8%** and applies only when the amount is **greater
  than S/ 1,500**, unless SUNAT exempts the issuer. SUNAT can exempt an issuer
  whose annual fourth-category income is below the threshold; the tool follows
  that decision, verifies the portal's amount, and stores the actual
  withholding (which may be `0`).
- Payment methods map to SUNAT's codes; the default is `deposit` (`001`).
  Cash is available as `cash` or `009`.
- Receipts can only be issued with **today's date**. If the portal proposes a
  different date, the emission stops.
- A duplicate (same client RUC and amount, issued today) is rejected unless
  `--force` is used.
- Income clause: `A` (fourth-category independent income).

## Local state

Everything lives under `~/.sunat-cli/`:

| Path | Contents |
| --- | --- |
| `config.toml` | RUC, SOL user, SOL password, browser and confirmation preferences (`0600`). |
| `rhe.db` | SQLite database with the receipts seen so far. |
| `sesion_sol.json` | SUNAT session cookies (`0600`). |
| `salida/E001-XX/` | Downloaded PDFs, one directory per receipt. |
| `perfil/` | Chromium user profile (keeps the login between runs). |

Delete `sesion_sol.json` to force a fresh login. Delete `perfil/` only if the
profile gets corrupted.

## Troubleshooting

- **`no Chromium/Chrome binary found`** — install Chromium, run
  `npx playwright install chromium`, or set `CHROME_PATH=/path/to/chrome`.
- **`SUNAT did not log in: ...`** — the message includes the visible portal
  error. Wrong credentials, an unsolved captcha or a changed portal page are the
  usual causes.
- **`the emission form did not load ... SUNAT may have changed the portal`** —
  SUNAT changed its form. The selectors live in `src/portal.rs` (`prepare`,
  `complete_login`, and the `#...` ids in the same file).
- **`SUNAT still reports an expired session after logging in`** — log in once
  from a normal browser, or delete `~/.sunat-cli/perfil/` and try again.
- **The PDF was not downloaded** — the receipt is already emitted and recorded.
  You can download it again from the SUNAT portal.

## Security

`config.toml` and `sesion_sol.json` contain credentials/session tokens and are
created with `0600`. Do not commit them or copy them into a repository. If the
SOL password has ever been stored in plain text anywhere else (for example in a
script or an old project), rotate it from the SUNAT portal.
