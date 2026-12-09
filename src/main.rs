use std::fmt::Display;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Local, TimeZone, Utc};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const FIVE_HOUR_MINUTES: u64 = 300;
const WEEKLY_MINUTES: u64 = 10_080;
// Undocumented endpoint behind Claude Code's `/usage`; it may change without notice.
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const CLAUDE_LOGIN_HINT: &str =
    "Run `claude` in Terminal and sign in with your Claude subscription (`/login`), then try again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Codex,
    Claude,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Provider::Codex => "Codex",
            Provider::Claude => "Claude",
        }
    }
}

fn parse_provider<I: IntoIterator<Item = String>>(args: I) -> Result<Provider> {
    let mut args = args.into_iter();
    let mut provider = Provider::Codex;
    while let Some(arg) = args.next() {
        let value = if arg == "--provider" {
            args.next()
                .context("--provider needs a value: codex or claude")?
        } else if let Some(value) = arg.strip_prefix("--provider=") {
            value.to_owned()
        } else {
            continue;
        };
        provider = match value.to_ascii_lowercase().as_str() {
            "codex" => Provider::Codex,
            "claude" => Provider::Claude,
            other => bail!("Unknown provider `{other}`. Use codex or claude."),
        };
    }
    Ok(provider)
}

async fn send_message(input: &mut ChildStdin, message: Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(&message)?;
    bytes.push(b'\n');
    input.write_all(&bytes).await?;
    input.flush().await?;
    Ok(())
}

async fn read_response(lines: &mut Lines<BufReader<ChildStdout>>, id: u64) -> Result<Value> {
    // One deadline for the whole request, even if notifications keep arriving.
    timeout(RESPONSE_TIMEOUT, async {
        while let Some(line) = lines.next_line().await? {
            let message: Value =
                serde_json::from_str(&line).context("Invalid JSON from codex app-server")?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!("Codex returned: {error}");
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow!("Response has no result"));
        }
        bail!("Codex closed stdout before replying")
    })
    .await
    .with_context(|| {
        format!(
            "Codex request timed out after {} seconds",
            RESPONSE_TIMEOUT.as_secs()
        )
    })?
}

async fn fetch_rate_limits() -> Result<Value> {
    // CODEX_BIN can be an absolute executable path for a macOS GUI app.
    let executable = std::env::var_os("CODEX_BIN").unwrap_or_else(|| "codex".into());
    let mut child = Command::new(executable)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start Codex. Install Codex CLI and run `codex login` first.")?;
    let mut input = child.stdin.take().context("Missing stdin")?;
    let mut lines = BufReader::new(child.stdout.take().context("Missing stdout")?).lines();

    let result = async {
        send_message(
            &mut input,
            json!({
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {
                        "name": "rust_usage",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )
        .await?;
        read_response(&mut lines, 1).await?;
        send_message(&mut input, json!({"method": "initialized", "params": {}})).await?;
        send_message(
            &mut input,
            json!({"id": 2, "method": "account/rateLimits/read"}),
        )
        .await?;
        read_response(&mut lines, 2).await
    }
    .await;

    // Stop and reap the process on success and on protocol errors.
    drop(input);
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

async fn read_claude_credentials() -> Result<String> {
    // Claude Code stores its sign-in in the login keychain via `security`, so
    // the same tool can read it without an extra access prompt.
    if cfg!(target_os = "macos") {
        let output = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", CLAUDE_KEYCHAIN_SERVICE, "-w"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .await;
        if let Ok(output) = output {
            if output.status.success() {
                return String::from_utf8(output.stdout)
                    .context("Claude Code credentials are not valid UTF-8");
            }
        }
    }

    // Linux and older installs keep the same JSON in a file.
    let directory = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".claude"))
        })
        .context("Cannot locate Claude Code credentials")?;
    std::fs::read_to_string(directory.join(".credentials.json"))
        .map_err(|_| anyhow!("Claude Code is not signed in. {CLAUDE_LOGIN_HINT}"))
}

fn claude_access_token(credentials: &str, now: DateTime<Utc>) -> Result<String> {
    let credentials: Value = serde_json::from_str(credentials.trim())
        .context("Claude Code credentials are unreadable")?;
    let oauth = credentials
        .get("claudeAiOauth")
        .filter(|oauth| oauth.is_object());
    let token = oauth
        .and_then(|oauth| oauth.get("accessToken"))
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            anyhow!("Claude Code is not signed in with a Claude subscription. {CLAUDE_LOGIN_HINT}")
        })?;
    let expires_at = oauth
        .and_then(|oauth| oauth.get("expiresAt"))
        .and_then(Value::as_i64);
    if expires_at.is_some_and(|millis| millis <= now.timestamp_millis()) {
        bail!("Your Claude sign-in has expired. Run `claude` once in Terminal to renew it, then try again.");
    }
    Ok(token.to_owned())
}

async fn fetch_claude_usage() -> Result<Value> {
    let token = match std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        Ok(token) if !token.is_empty() => token,
        _ => claude_access_token(&read_claude_credentials().await?, Utc::now())?,
    };
    // The token is quoted in curl's config syntax; refuse anything that could break out.
    if token
        .chars()
        .any(|c| c == '"' || c == '\\' || c.is_control() || c.is_whitespace())
    {
        bail!("Claude Code credentials contain an unexpected token format");
    }

    // Pass headers on stdin so the token never appears in the process list.
    let max_time = RESPONSE_TIMEOUT.as_secs().to_string();
    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            &max_time,
            "--config",
            "-",
            "--write-out",
            "\n%{http_code} %header{retry-after}",
            CLAUDE_USAGE_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start curl to fetch Claude usage")?;
    let config = format!(
        "header = \"Authorization: Bearer {token}\"\n\
         header = \"anthropic-beta: oauth-2025-04-20\"\n\
         header = \"Accept: application/json\"\n\
         header = \"User-Agent: ai-usage/{}\"\n",
        env!("CARGO_PKG_VERSION")
    );
    let mut input = child.stdin.take().context("Missing stdin")?;
    input.write_all(config.as_bytes()).await?;
    drop(input);

    let output = child.wait_with_output().await?;
    if !output.status.success() {
        bail!(
            "Cannot reach Claude: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body, status_line) = stdout
        .rsplit_once('\n')
        .context("Unexpected response from curl")?;
    let (status, retry_after) = parse_curl_status(status_line);
    match status {
        "200" => serde_json::from_str(body).context("Invalid JSON from Claude usage endpoint"),
        "401" | "403" => bail!("Claude rejected the saved sign-in. {CLAUDE_LOGIN_HINT}"),
        "429" => Err(RateLimited { retry_after }.into()),
        status => {
            let snippet: String = body.chars().take(300).collect();
            bail!("Claude usage request failed with HTTP {status}: {snippet}")
        }
    }
}

/// Exit status for a temporary rate limit (BSD `EX_TEMPFAIL`), so the menu bar
/// app can back off instead of treating it as a sign-in problem.
const EXIT_RATE_LIMITED: u8 = 75;

#[derive(Debug)]
struct RateLimited {
    retry_after: Option<u64>,
}

impl Display for RateLimited {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Claude is limiting how often usage can be checked (HTTP 429)."
        )?;
        if let Some(seconds) = self.retry_after {
            write!(formatter, " Retry after {seconds} seconds.")?;
        }
        Ok(())
    }
}

impl std::error::Error for RateLimited {}

/// Splits curl's `--write-out` line into the status code and a numeric Retry-After.
fn parse_curl_status(line: &str) -> (&str, Option<u64>) {
    let mut parts = line.split_whitespace();
    let status = parts.next().unwrap_or("");
    let retry_after = parts.next().and_then(|value| value.parse().ok());
    (status, retry_after)
}

/// Reshapes Claude's response into the window format shared with Codex.
fn claude_bucket(usage: &Value) -> Value {
    let window = |key: &str, minutes: u64| {
        let Some(window) = usage.get(key).filter(|window| window.is_object()) else {
            return Value::Null;
        };
        let resets_at = window
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.timestamp());
        // `utilization` is rounded to whole percents; prefer the precise value.
        let used = ["utilization_precise", "utilization"]
            .into_iter()
            .find_map(|key| window.get(key).and_then(Value::as_f64));
        json!({
            "windowDurationMins": minutes,
            "usedPercent": used,
            "resetsAt": resets_at,
        })
    };
    json!({
        "primary": window("five_hour", FIVE_HOUR_MINUTES),
        "secondary": window("seven_day", WEEKLY_MINUTES),
    })
}

fn codex_bucket(result: &Value) -> Option<&Value> {
    if let Some(bucket) = result
        .pointer("/rateLimitsByLimitId/codex")
        .filter(|bucket| bucket.is_object())
    {
        return Some(bucket);
    }

    result.get("rateLimits").filter(|bucket| {
        bucket.is_object()
            && bucket
                .get("limitId")
                .and_then(Value::as_str)
                .is_none_or(|id| id == "codex")
    })
}

fn find_window(bucket: &Value, minutes: u64) -> Option<&Value> {
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| bucket.get(key))
        .find(|window| window.get("windowDurationMins").and_then(Value::as_u64) == Some(minutes))
}

fn format_window<Tz: TimeZone>(window: Option<&Value>, label: &str, timezone: &Tz) -> String
where
    Tz::Offset: Display,
{
    let Some(window) = window else {
        return format!("{label}: unavailable");
    };

    let remaining = window
        .get("usedPercent")
        .and_then(Value::as_f64)
        .map(|used| format!("{:.1}% remaining", (100.0 - used).clamp(0.0, 100.0)))
        .unwrap_or_else(|| "remaining usage unavailable".into());
    let reset = window
        .get("resetsAt")
        .and_then(Value::as_i64)
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
        .map(|date| {
            date.with_timezone(timezone)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| "unavailable".into());

    format!("{label}: {remaining}; resets {reset}")
}

fn menu_bar_snapshot(bucket: &Value, provider: Provider) -> Value {
    let five_hour = find_window(bucket, FIVE_HOUR_MINUTES);
    let weekly = find_window(bucket, WEEKLY_MINUTES);
    let percent = |window: Option<&Value>| {
        window
            .and_then(|value| value.get("usedPercent"))
            .and_then(Value::as_f64)
            .map(|used| format!("{:.0}%", (100.0 - used).clamp(0.0, 100.0)))
            .unwrap_or_else(|| "—".into())
    };
    json!({
        "title": format!("{} 5h {} · W {}", provider.name(), percent(five_hour), percent(weekly)),
        "details": [
            format_window(five_hour, "5-hour", &Local),
            format_window(weekly, "Weekly", &Local),
        ],
        "fiveHour": widget_window(five_hour),
        "weekly": widget_window(weekly),
    })
}

fn widget_window(window: Option<&Value>) -> Value {
    let remaining = window
        .and_then(|value| value.get("usedPercent"))
        .and_then(Value::as_f64)
        .map(|used| (100.0 - used).clamp(0.0, 100.0));
    let resets_at = window
        .and_then(|value| value.get("resetsAt"))
        .and_then(Value::as_i64)
        .filter(|seconds| DateTime::<Utc>::from_timestamp(*seconds, 0).is_some());
    json!({ "remainingPercent": remaining, "resetsAt": resets_at })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Same format anyhow uses when main returns an error.
            eprintln!("Error: {error:?}");
            if let Some(limited) = error.downcast_ref::<RateLimited>() {
                // Machine-readable for the menu bar app, which schedules the retry.
                if std::env::args().any(|arg| arg == "--menu-bar-json") {
                    println!(
                        "{}",
                        json!({"rateLimited": true, "retryAfter": limited.retry_after})
                    );
                }
                std::process::ExitCode::from(EXIT_RATE_LIMITED)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

async fn run() -> Result<()> {
    let provider = parse_provider(std::env::args().skip(1))?;
    let result = match provider {
        Provider::Codex => fetch_rate_limits().await?,
        Provider::Claude => fetch_claude_usage().await?,
    };
    if std::env::args().any(|arg| arg == "--json") {
        println!("{}", serde_json::to_string_pretty(&result)?);
        return Ok(());
    }

    let bucket = match provider {
        Provider::Codex => codex_bucket(&result).cloned().context(
            "No Codex quota returned. Check `codex login status`; use --json to inspect all buckets.",
        )?,
        Provider::Claude => claude_bucket(&result),
    };
    if std::env::args().any(|arg| arg == "--menu-bar-json") {
        println!("{}", menu_bar_snapshot(&bucket, provider));
        return Ok(());
    }
    for (minutes, label) in [(FIVE_HOUR_MINUTES, "5-hour"), (WEEKLY_MINUTES, "Weekly")] {
        let window = find_window(&bucket, minutes);
        println!("{}", format_window(window, label, &Local));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn widget_windows_use_numeric_values_and_preserve_unknown_fields() {
        let snapshot = menu_bar_snapshot(
            &json!({
                "primary": {"windowDurationMins": 10080, "usedPercent": 110, "resetsAt": 1234},
                "secondary": {"windowDurationMins": 300, "usedPercent": 12.34}
            }),
            Provider::Codex,
        );
        assert_eq!(
            snapshot["weekly"],
            json!({"remainingPercent": 0.0, "resetsAt": 1234})
        );
        assert_eq!(
            snapshot["fiveHour"],
            json!({"remainingPercent": 87.66, "resetsAt": null})
        );
        assert_eq!(
            widget_window(None),
            json!({"remainingPercent": null, "resetsAt": null})
        );
        assert_eq!(
            widget_window(Some(&json!({"usedPercent": "0", "resetsAt": i64::MAX}))),
            json!({"remainingPercent": null, "resetsAt": null})
        );
        assert_eq!(
            widget_window(Some(&json!({"usedPercent": -10, "resetsAt": 0}))),
            json!({"remainingPercent": 100.0, "resetsAt": 0})
        );
    }

    #[test]
    fn menu_bar_shows_remaining_usage_and_matches_cli_details() {
        let bucket = json!({
            "primary": {"windowDurationMins": 10080, "usedPercent": 110},
            "secondary": {"windowDurationMins": 300, "usedPercent": 12.34}
        });
        let snapshot = menu_bar_snapshot(&bucket, Provider::Codex);
        assert_eq!(snapshot["title"], "Codex 5h 88% · W 0%");
        assert_eq!(
            menu_bar_snapshot(&bucket, Provider::Claude)["title"],
            "Claude 5h 88% · W 0%"
        );
        assert_eq!(
            snapshot["details"][0],
            format_window(find_window(&bucket, FIVE_HOUR_MINUTES), "5-hour", &Local)
        );
        assert_eq!(
            snapshot["details"][1],
            format_window(find_window(&bucket, WEEKLY_MINUTES), "Weekly", &Local)
        );
    }

    #[test]
    fn menu_bar_does_not_treat_missing_usage_as_unused() {
        for bucket in [
            json!({}),
            json!({"primary": {"windowDurationMins": 300, "usedPercent": null}}),
        ] {
            assert_eq!(
                menu_bar_snapshot(&bucket, Provider::Codex)["title"],
                "Codex 5h — · W —"
            );
        }
        let bucket = json!({"primary": {"windowDurationMins": 300, "usedPercent": -10}});
        assert_eq!(
            menu_bar_snapshot(&bucket, Provider::Codex)["title"],
            "Codex 5h 100% · W —"
        );
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn provider_defaults_to_codex_and_accepts_both_flag_forms() {
        assert_eq!(parse_provider(args(&[])).unwrap(), Provider::Codex);
        assert_eq!(
            parse_provider(args(&["--menu-bar-json"])).unwrap(),
            Provider::Codex
        );
        assert_eq!(
            parse_provider(args(&["--provider", "claude", "--json"])).unwrap(),
            Provider::Claude
        );
        assert_eq!(
            parse_provider(args(&["--provider=Claude"])).unwrap(),
            Provider::Claude
        );
        assert_eq!(
            parse_provider(args(&["--provider=codex"])).unwrap(),
            Provider::Codex
        );
    }

    #[test]
    fn unknown_or_missing_provider_is_rejected() {
        assert!(parse_provider(args(&["--provider", "gemini"])).is_err());
        assert!(parse_provider(args(&["--provider"])).is_err());
        assert!(parse_provider(args(&["--provider="])).is_err());
    }

    #[test]
    fn curl_status_line_yields_code_and_numeric_retry_after() {
        assert_eq!(parse_curl_status("200 "), ("200", None));
        assert_eq!(parse_curl_status("429 120"), ("429", Some(120)));
        // HTTP-date Retry-After values aren't used; the app backs off on its own.
        assert_eq!(
            parse_curl_status("429 Wed, 09 Dec 2026 10:00:00 GMT"),
            ("429", None)
        );
        assert_eq!(parse_curl_status(""), ("", None));
    }

    #[test]
    fn rate_limits_are_distinguishable_from_other_errors() {
        let error: anyhow::Error = RateLimited {
            retry_after: Some(60),
        }
        .into();
        assert!(error.is::<RateLimited>());
        assert!(error.to_string().contains("Retry after 60 seconds"));
        assert!(!anyhow!("Claude rejected the saved sign-in").is::<RateLimited>());
    }

    #[test]
    fn claude_usage_maps_to_shared_windows() {
        let bucket = claude_bucket(&json!({
            "five_hour": {
                "utilization": 13,
                "utilization_precise": 12.5,
                "resets_at": "2025-01-01T05:00:00.000000+00:00"
            },
            "seven_day": {"utilization": 40, "resets_at": null},
            "seven_day_opus": {"utilization": 90, "resets_at": null}
        }));
        assert_eq!(
            find_window(&bucket, FIVE_HOUR_MINUTES),
            Some(&json!({"windowDurationMins": 300, "usedPercent": 12.5, "resetsAt": 1735707600}))
        );
        assert_eq!(
            find_window(&bucket, WEEKLY_MINUTES),
            Some(&json!({"windowDurationMins": 10080, "usedPercent": 40.0, "resetsAt": null}))
        );
        assert_eq!(
            menu_bar_snapshot(&bucket, Provider::Claude)["title"],
            "Claude 5h 88% · W 60%"
        );
    }

    #[test]
    fn missing_or_malformed_claude_windows_stay_unknown() {
        for usage in [
            json!({}),
            json!({"five_hour": null, "seven_day": []}),
            json!({"five_hour": {"utilization": "12", "resets_at": "soon"}}),
        ] {
            let bucket = claude_bucket(&usage);
            assert_eq!(
                menu_bar_snapshot(&bucket, Provider::Claude)["title"],
                "Claude 5h — · W —",
                "{usage}"
            );
        }
    }

    #[test]
    fn claude_token_is_read_from_credentials_and_expiry_is_enforced() {
        let now = DateTime::<Utc>::from_timestamp(1_000, 0).unwrap();
        let credentials = |expires: Value| {
            json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-abc", "expiresAt": expires}})
                .to_string()
        };
        assert_eq!(
            claude_access_token(&credentials(json!(1_000_001)), now).unwrap(),
            "sk-ant-oat01-abc"
        );
        assert_eq!(
            claude_access_token(&credentials(Value::Null), now).unwrap(),
            "sk-ant-oat01-abc"
        );
        let expired = claude_access_token(&credentials(json!(1_000_000)), now).unwrap_err();
        assert!(expired.to_string().contains("expired"), "{expired}");

        for invalid in [
            "not json",
            "{}",
            r#"{"claudeAiOauth": {"accessToken": ""}}"#,
            r#"{"claudeAiOauth": "token"}"#,
        ] {
            assert!(claude_access_token(invalid, now).is_err(), "{invalid}");
        }
    }

    #[test]
    fn named_codex_bucket_takes_precedence_over_legacy_bucket() {
        let result = json!({
            "rateLimitsByLimitId": {
                "codex": {"primary": {"usedPercent": 20}}
            },
            "rateLimits": {"limitId": "codex", "primary": {"usedPercent": 80}}
        });

        assert_eq!(
            codex_bucket(&result),
            result.pointer("/rateLimitsByLimitId/codex")
        );
    }

    #[test]
    fn missing_or_non_object_named_bucket_falls_back_to_legacy() {
        let mut result = json!({"rateLimits": {"limitId": "codex"}});
        assert_eq!(codex_bucket(&result), result.get("rateLimits"));

        for invalid_bucket in [Value::Null, json!([]), json!("invalid"), json!(42)] {
            result["rateLimitsByLimitId"] = json!({"codex": invalid_bucket});
            assert_eq!(codex_bucket(&result), result.get("rateLimits"));
        }
    }

    #[test]
    fn legacy_bucket_preserves_permissive_limit_id_handling() {
        for bucket in [
            json!({}),
            json!({"limitId": "codex"}),
            json!({"limitId": null}),
            json!({"limitId": 42}),
        ] {
            let result = json!({"rateLimits": bucket});
            assert_eq!(codex_bucket(&result), result.get("rateLimits"));
        }
    }

    #[test]
    fn missing_invalid_or_unrelated_legacy_bucket_is_rejected() {
        assert!(codex_bucket(&json!({})).is_none());

        for bucket in [
            Value::Null,
            json!([]),
            json!("invalid"),
            json!({"limitId": "other"}),
        ] {
            let result = json!({"rateLimits": bucket});
            assert!(codex_bucket(&result).is_none(), "{result}");
        }
    }

    #[test]
    fn windows_are_identified_by_duration_not_position() {
        let bucket = json!({
            "primary": {"windowDurationMins": 10080},
            "secondary": {"windowDurationMins": 300}
        });

        assert_eq!(
            find_window(&bucket, FIVE_HOUR_MINUTES),
            bucket.get("secondary")
        );
        assert_eq!(find_window(&bucket, WEEKLY_MINUTES), bucket.get("primary"));
    }

    #[test]
    fn primary_window_wins_when_durations_match() {
        let bucket = json!({
            "primary": {"windowDurationMins": 300, "usedPercent": 20},
            "secondary": {"windowDurationMins": 300, "usedPercent": 80}
        });

        assert_eq!(
            find_window(&bucket, FIVE_HOUR_MINUTES),
            bucket.get("primary")
        );
    }

    #[test]
    fn invalid_window_durations_are_skipped() {
        for primary in [
            Value::Null,
            json!({}),
            json!({"windowDurationMins": null}),
            json!({"windowDurationMins": "300"}),
            json!({"windowDurationMins": -300}),
        ] {
            let bucket = json!({
                "primary": primary,
                "secondary": {"windowDurationMins": 300}
            });
            assert_eq!(
                find_window(&bucket, FIVE_HOUR_MINUTES),
                bucket.get("secondary")
            );
        }
    }

    #[test]
    fn missing_or_unrelated_windows_are_not_selected() {
        for bucket in [
            json!({}),
            json!({"primary": null}),
            json!({"primary": {"windowDurationMins": 60}}),
        ] {
            assert!(
                find_window(&bucket, FIVE_HOUR_MINUTES).is_none(),
                "{bucket}"
            );
        }
    }

    #[test]
    fn missing_windows_are_formatted_as_unavailable() {
        assert_eq!(format_window(None, "5-hour", &Utc), "5-hour: unavailable");
        assert_eq!(format_window(None, "Weekly", &Utc), "Weekly: unavailable");
    }

    #[test]
    fn window_formatting_rounds_usage_and_uses_the_given_timezone() {
        let window = json!({"usedPercent": 12.34, "resetsAt": 0});

        for (offset_seconds, expected_reset) in [
            (7200, "1970-01-01 02:00:00 +02:00"),
            (-18000, "1969-12-31 19:00:00 -05:00"),
        ] {
            let timezone = FixedOffset::east_opt(offset_seconds).unwrap();
            assert_eq!(
                format_window(Some(&window), "5-hour", &timezone),
                format!("5-hour: 87.7% remaining; resets {expected_reset}")
            );
        }
    }

    #[test]
    fn missing_or_invalid_usage_does_not_hide_the_reset_time() {
        for mut window in [
            json!({}),
            json!({"usedPercent": null}),
            json!({"usedPercent": "0"}),
            json!({"usedPercent": true}),
        ] {
            window["resetsAt"] = json!(0);
            assert_eq!(
                format_window(Some(&window), "Weekly", &Utc),
                "Weekly: remaining usage unavailable; resets 1970-01-01 00:00:00 +00:00"
            );
        }
    }

    #[test]
    fn remaining_percentage_is_clamped_to_zero_through_one_hundred() {
        for (used, expected_remaining) in [
            (-10.0, "100.0"),
            (0.0, "100.0"),
            (100.0, "0.0"),
            (110.0, "0.0"),
        ] {
            let window = json!({"usedPercent": used});
            assert_eq!(
                format_window(Some(&window), "5-hour", &Utc),
                format!("5-hour: {expected_remaining}% remaining; resets unavailable")
            );
        }
    }

    #[test]
    fn invalid_reset_times_do_not_hide_remaining_usage() {
        for reset in [
            Value::Null,
            json!("0"),
            json!(0.5),
            json!(true),
            json!(i64::MIN),
            json!(i64::MAX),
        ] {
            let window = json!({"usedPercent": 25, "resetsAt": reset});
            assert_eq!(
                format_window(Some(&window), "Weekly", &Utc),
                "Weekly: 75.0% remaining; resets unavailable"
            );
        }
    }
}
