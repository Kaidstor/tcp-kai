//! `tcp-kai replay <file.json>` — воспроизведение декларативных локальных
//! read-only сценариев на синтетических данных с обязательным маскированием
//! ответов и жёсткой проверкой loopback-адреса.
//!
//! Неотключаемые предохранители:
//! - `version == 1` и `mode == "local_read_only"`;
//! - адрес после подстановки переменных — строго loopback (`127.0.0.1`,
//!   `localhost`, `[::1]`);
//! - `emit` запрещён (события не являются сценарием чтения);
//! - в `history` (`app.db`) ничего не пишется, неизвестные запросы не создаются;
//! - `--from-sec` не поддерживается.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv6Addr;
use std::time::{Duration, Instant};

use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;
use tcp_kai_lib::db::{self, EnvVar};
use tcp_kai_lib::tcp;

use crate::output::{code, CliError, Done, Printer};
use crate::{redact, vars};

const EXPECTED_VERSION: u32 = 1;
const EXPECTED_MODE: &str = "local_read_only";
const DEFAULT_TIMEOUT_SECS: u64 = 60;

#[derive(Args)]
pub struct ReplayArgs {
    /// Путь к JSON-файлу сценария
    #[arg(value_name = "FILE")]
    pub file: String,

    /// Синтетическая переменная: --var port=18011 (можно несколько)
    #[arg(long = "var", value_name = "K=V")]
    pub var: Vec<String>,

    /// Проверить сценарий, БД и адреса без отправки TCP-кадров
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Печатать замаскированные тела ответов в текстовом режиме
    #[arg(long = "show-bodies")]
    pub show_bodies: bool,

    /// Максимальный размер отображаемого тела ответа в байтах
    #[arg(
        long = "max-body-bytes",
        value_name = "N",
        default_value_t = redact::DEFAULT_MAX_BODY_BYTES
    )]
    pub max_body_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Scenario {
    version: u32,
    mode: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    #[serde(default)]
    redact_paths: Vec<String>,
    steps: Vec<ScenarioStep>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScenarioStep {
    id: String,
    collection: String,
    request: String,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    capture: BTreeMap<String, String>,
    #[serde(default)]
    expect: Option<StepExpect>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepExpect {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    has_path: Vec<String>,
    #[serde(default)]
    equals: BTreeMap<String, Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayReport {
    mode: String,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    steps: Vec<StepReport>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StepReport {
    id: String,
    collection: String,
    request: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    captured: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    redacted_paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    checks: Vec<CheckReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    body_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckReport {
    name: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

struct PreparedStep {
    step: ScenarioStep,
    collection_name: String,
    request_name: String,
    pattern: String,
    url_tpl: String,
    body_tpl: String,
    static_env: Vec<EnvVar>,
    static_target: Option<String>,
}

/// Проверяет, что адрес `HOST:PORT` указывает строго на loopback
/// (`127.0.0.1`, `localhost`, `[::1]`) и содержит валидный порт `1..=65535`.
pub fn is_loopback_target(target: &str) -> bool {
    if target.is_empty() || target.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }

    let (host, port_str) = if let Some(rest) = target.strip_prefix('[') {
        let Some((h, p)) = rest.split_once("]:") else {
            return false;
        };
        if !is_valid_port(p) {
            return false;
        }
        return h.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    } else {
        let Some((h, p)) = target.rsplit_once(':') else {
            return false;
        };
        (h, p)
    };

    if !is_valid_port(port_str) || host.contains(':') {
        return false;
    }
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Валидирует безопасный точечный JSON-путь (`response.org.id`,
/// `response.items.0.name`): только ключи и числовые индексы через точку,
/// без скобок, выражений и скриптов.
fn validate_json_path(path: &str) -> Result<Vec<&str>, CliError> {
    if path.is_empty() {
        return Err(CliError::usage("пустой JSON-путь в сценарии"));
    }
    let mut segs = Vec::new();
    for seg in path.split('.') {
        if seg.is_empty()
            || !seg
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            return Err(CliError::usage(format!(
                "недопустимый JSON-путь «{path}»: разрешены только точечные ключи и числовые индексы"
            )));
        }
        segs.push(seg);
    }
    Ok(segs)
}

fn resolve_json_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for seg in path.split('.') {
        match current {
            Value::Object(map) => {
                current = map.get(seg)?;
            }
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn value_to_var_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn step_body_template(step_body: Option<&Value>, saved_body: Option<&str>) -> String {
    match step_body {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => saved_body.unwrap_or_default().to_string(),
    }
}

fn local_only_err(message: impl Into<String>) -> CliError {
    CliError::new(code::TOOL, "local_only", message)
}

fn expect_failed_err(message: impl Into<String>) -> CliError {
    CliError::new(code::NOT_APPLIED, "expect_failed", message)
}

fn transport_error(message: &str) -> CliError {
    let timed_out = message.starts_with("No response within")
        || (message.starts_with("Connection to ") && message.contains("timed out"));
    if timed_out {
        CliError::timeout(message)
    } else {
        CliError::network(message)
    }
}

fn reply_value(message: &str) -> Value {
    serde_json::from_str(message).unwrap_or_else(|_| Value::String(message.into()))
}

fn service_error_message(reply: &Value) -> Option<String> {
    let err = reply.get("err").filter(|e| !e.is_null())?;
    let message = err
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::to_string)
        .or_else(|| err.as_str().map(str::to_string))
        .unwrap_or_else(|| err.to_string());
    Some(message)
}

fn validate_scenario(scenario: &Scenario) -> Result<(), CliError> {
    if scenario.version != EXPECTED_VERSION {
        return Err(CliError::usage(format!(
            "неподдерживаемая версия сценария {}: ожидается {EXPECTED_VERSION}",
            scenario.version
        )));
    }
    if scenario.mode != EXPECTED_MODE {
        return Err(CliError::usage(format!(
            "недопустимый режим сценария «{}»: replay поддерживает только mode=\"{EXPECTED_MODE}\"",
            scenario.mode
        )));
    }
    if scenario.steps.is_empty() {
        return Err(CliError::usage(
            "в сценарии нет ни одного шага (steps пуст)",
        ));
    }

    let mut ids = BTreeSet::new();
    for step in &scenario.steps {
        if step.id.trim().is_empty() {
            return Err(CliError::usage("у шага сценария не задан id"));
        }
        if !ids.insert(step.id.clone()) {
            return Err(CliError::usage(format!(
                "повторяющийся id шага «{}»",
                step.id
            )));
        }
        if step.collection.trim().is_empty() || step.request.trim().is_empty() {
            return Err(CliError::usage(format!(
                "шаг «{}»: collection и request обязательны",
                step.id
            )));
        }
        for (var_name, path) in &step.capture {
            if var_name.trim().is_empty()
                || var_name.contains('}')
                || var_name.chars().any(char::is_whitespace)
            {
                return Err(CliError::usage(format!(
                    "шаг «{}»: некорректное имя переменной capture «{var_name}»",
                    step.id
                )));
            }
            validate_json_path(path)?;
        }
        if let Some(expect) = &step.expect {
            for path in &expect.has_path {
                validate_json_path(path)?;
            }
            for path in expect.equals.keys() {
                validate_json_path(path)?;
            }
        }
    }
    Ok(())
}

async fn prepare_steps(
    pool: &SqlitePool,
    scenario: Scenario,
    cli_vars: &[(String, String)],
    dry_run: bool,
) -> Result<(Option<String>, Vec<String>, Vec<PreparedStep>), CliError> {
    let mut prepared = Vec::with_capacity(scenario.steps.len());
    let mut prior_captures: BTreeSet<String> = BTreeSet::new();

    for step in scenario.steps {
        // replay никогда не создаёт отсутствующие запросы (жёсткий no_create)
        let collection = super::collection(pool, &step.collection).await?;
        let requests = db::requests(pool, collection.id).await?;
        let request = super::request(&requests, &step.request)?.clone();

        if request.emit {
            return Err(local_only_err(format!(
                "шаг «{}»: запрос «{}/{}» помечен как emit (@EventPattern) — события запрещены в local_read_only replay",
                step.id, collection.name, request.name
            )));
        }

        let pattern = request
            .cmd
            .clone()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| {
                CliError::config(format!(
                    "шаг «{}»: у запроса «{}» не задан cmd",
                    step.id, request.name
                ))
            })?;

        let url_tpl = step
            .url
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| request.url.clone())
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                CliError::config(format!(
                    "шаг «{}»: у запроса «{}» не задана строка подключения",
                    step.id, request.name
                ))
            })?;

        let packs = db::packs(pool, collection.id).await?;
        let pack = super::pack(&packs, &collection, step.env.as_deref())?;
        let body_tpl = step_body_template(step.body.as_ref(), request.body.as_deref());

        // Приоритет статических переменных: пак БД → scenario.vars → step.vars → --var
        let mut static_env: Vec<EnvVar> = pack.map(|p| p.vars.clone()).unwrap_or_default();
        for (k, v) in &scenario.vars {
            static_env.push(EnvVar {
                key: k.clone(),
                value: v.clone(),
            });
        }
        for (k, v) in &step.vars {
            static_env.push(EnvVar {
                key: k.clone(),
                value: v.clone(),
            });
        }
        for (k, v) in cli_vars {
            static_env.push(EnvVar {
                key: k.clone(),
                value: v.clone(),
            });
        }

        let static_connection = vars::substitute(&url_tpl, &static_env);
        let unresolved = vars::placeholders(&static_connection);
        let static_target = if unresolved.is_empty() {
            if !is_loopback_target(&static_connection) {
                return Err(local_only_err(format!(
                    "шаг «{}»: адрес «{static_connection}» не является loopback (разрешены только 127.0.0.1, localhost, [::1])",
                    step.id
                )));
            }
            Some(static_connection)
        } else {
            let missing: Vec<&String> = unresolved
                .iter()
                .filter(|name| !prior_captures.contains(*name))
                .collect();
            if !missing.is_empty() || dry_run {
                return Err(CliError::config(format!(
                    "шаг «{}»: в адресе «{static_connection}» остались неразрешённые переменные: {}",
                    step.id,
                    unresolved
                        .iter()
                        .map(|n| format!("{{{{{n}}}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
            None
        };

        for k in step.capture.keys() {
            prior_captures.insert(k.clone());
        }

        prepared.push(PreparedStep {
            step,
            collection_name: collection.name,
            request_name: request.name,
            pattern,
            url_tpl,
            body_tpl,
            static_env,
            static_target,
        });
    }

    Ok((scenario.description, scenario.redact_paths, prepared))
}

fn bound_json_body(safe_reply: &Value, max_body_bytes: usize) -> (Value, bool) {
    let compact = serde_json::to_string(safe_reply).unwrap_or_default();
    if compact.len() <= max_body_bytes {
        (safe_reply.clone(), false)
    } else {
        let (truncated, _) = redact::truncate_body(&compact, max_body_bytes);
        (Value::String(truncated), true)
    }
}

fn print_step_text(step: &StepReport, show_body: Option<&str>) {
    let mark = match step.status {
        "ok" => "✓",
        "failed" => "✗",
        "skipped" => "○",
        "dry_run" => "·",
        _ => "?",
    };
    let dur = step
        .duration_ms
        .map(|ms| format!(" · {:.0}ms", ms))
        .unwrap_or_default();
    let target = step
        .target
        .as_deref()
        .map(|t| format!(" @ {t}"))
        .unwrap_or_default();
    println!(
        "{mark} [{}] {}/{}{target} ({}{dur})",
        step.id, step.collection, step.request, step.status
    );

    if !step.checks.is_empty() {
        let passed = step.checks.iter().filter(|c| c.ok).count();
        println!("  expect: {passed}/{}", step.checks.len());
        for c in step.checks.iter().filter(|c| !c.ok) {
            let detail = c
                .detail
                .as_deref()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            println!("    ✗ {}{detail}", c.name);
        }
    }
    if !step.captured.is_empty() {
        let pairs: Vec<String> = step
            .captured
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("  capture: {}", pairs.join(", "));
    }
    if !step.redacted_paths.is_empty() {
        println!("  redacted: {}", step.redacted_paths.join(", "));
    }
    if let Some(err) = &step.error {
        println!("  error: {err}");
    }
    if let Some(body) = show_body {
        println!("  body:");
        for line in body.lines() {
            println!("    {line}");
        }
    }
}

pub async fn run(args: ReplayArgs, p: &mut Printer) -> Result<Done, CliError> {
    let pool = super::open_db().await?;
    run_with_pool(args, &pool, p).await
}

pub async fn run_with_pool(
    args: ReplayArgs,
    pool: &SqlitePool,
    p: &mut Printer,
) -> Result<Done, CliError> {
    let raw_file = super::read_file(&args.file)?;
    let scenario: Scenario = serde_json::from_str(&raw_file)
        .map_err(|e| CliError::usage(format!("невалидный JSON сценария {}: {e}", args.file)))?;
    validate_scenario(&scenario)?;

    let mut cli_vars = Vec::with_capacity(args.var.len());
    for kv in &args.var {
        cli_vars.push(super::split_var(kv)?);
    }

    let (description, redact_paths, prepared) =
        prepare_steps(pool, scenario, &cli_vars, args.dry_run).await?;

    if args.dry_run {
        let steps: Vec<StepReport> = prepared
            .into_iter()
            .map(|ps| StepReport {
                id: ps.step.id,
                collection: ps.collection_name,
                request: ps.request_name,
                target: ps.static_target,
                status: "dry_run",
                duration_ms: None,
                captured: BTreeMap::new(),
                redacted_paths: Vec::new(),
                checks: Vec::new(),
                body: None,
                body_truncated: false,
                error: None,
            })
            .collect();

        if !p.json {
            for s in &steps {
                print_step_text(s, None);
            }
            eprintln!(
                "✓ replay (dry-run) · {} шагов проверено, кадры не отправлялись",
                steps.len()
            );
        }

        let report = ReplayReport {
            mode: EXPECTED_MODE.to_string(),
            dry_run: true,
            description,
            steps,
        };
        return Ok(Done::ok(report));
    }

    let total_started = Instant::now();
    let mut captured_runtime: BTreeMap<String, String> = BTreeMap::new();
    let mut step_reports: Vec<StepReport> = Vec::with_capacity(prepared.len());
    let mut first_failure: Option<(String, CliError)> = None;

    for ps in prepared {
        if let Some((failed_id, _)) = &first_failure {
            let skipped = StepReport {
                id: ps.step.id,
                collection: ps.collection_name,
                request: ps.request_name,
                target: ps.static_target,
                status: "skipped",
                duration_ms: None,
                captured: BTreeMap::new(),
                redacted_paths: Vec::new(),
                checks: Vec::new(),
                body: None,
                body_truncated: false,
                error: Some(format!("пропущен из-за ошибки на шаге «{failed_id}»")),
            };
            if !p.json {
                print_step_text(&skipped, None);
            }
            step_reports.push(skipped);
            continue;
        }

        let mut env = ps.static_env;
        for (k, v) in &captured_runtime {
            env.push(EnvVar {
                key: k.clone(),
                value: v.clone(),
            });
        }

        let connection = vars::substitute(&ps.url_tpl, &env);
        let unresolved_url = vars::placeholders(&connection);
        if !unresolved_url.is_empty() {
            let err = CliError::config(format!(
                "шаг «{}»: в адресе остались неразрешённые переменные: {}",
                ps.step.id,
                unresolved_url.join(", ")
            ));
            let rep = StepReport {
                id: ps.step.id.clone(),
                collection: ps.collection_name,
                request: ps.request_name,
                target: Some(connection),
                status: "failed",
                duration_ms: None,
                captured: BTreeMap::new(),
                redacted_paths: Vec::new(),
                checks: Vec::new(),
                body: None,
                body_truncated: false,
                error: Some(err.message.clone()),
            };
            if !p.json {
                print_step_text(&rep, None);
            }
            first_failure = Some((ps.step.id, err));
            step_reports.push(rep);
            continue;
        }

        // Повторная неотключаемая проверка loopback после подстановки capture-переменных
        if !is_loopback_target(&connection) {
            let err = local_only_err(format!(
                "шаг «{}»: адрес «{connection}» не является loopback (разрешены только 127.0.0.1, localhost, [::1])",
                ps.step.id
            ));
            let rep = StepReport {
                id: ps.step.id.clone(),
                collection: ps.collection_name,
                request: ps.request_name,
                target: Some(connection),
                status: "failed",
                duration_ms: None,
                captured: BTreeMap::new(),
                redacted_paths: Vec::new(),
                checks: Vec::new(),
                body: None,
                body_truncated: false,
                error: Some(err.message.clone()),
            };
            if !p.json {
                print_step_text(&rep, None);
            }
            first_failure = Some((ps.step.id, err));
            step_reports.push(rep);
            continue;
        }

        let body_sent = vars::substitute(&ps.body_tpl, &env);
        for name in vars::placeholders(&body_sent) {
            p.warn(format!(
                "шаг «{}»: {{{{{name}}}}} в теле осталась без значения",
                ps.step.id
            ));
        }

        let timeout_secs = ps.step.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS);
        let opts = tcp::ExchangeOpts {
            timeout: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
            emit: false,
            trace: false,
        };

        // Прямой обмен без keep-alive демона и без записи в app.db/history
        let started = Instant::now();
        let exchange_res = tcp::exchange(&connection, &ps.pattern, &body_sent, &opts).await;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

        let response = match exchange_res {
            Ok(resp) if resp.ok => resp,
            Ok(resp) => {
                let err = transport_error(&resp.message);
                let rep = StepReport {
                    id: ps.step.id.clone(),
                    collection: ps.collection_name,
                    request: ps.request_name,
                    target: Some(connection),
                    status: "failed",
                    duration_ms: Some(elapsed_ms),
                    captured: BTreeMap::new(),
                    redacted_paths: Vec::new(),
                    checks: Vec::new(),
                    body: None,
                    body_truncated: false,
                    error: Some(err.message.clone()),
                };
                if !p.json {
                    print_step_text(&rep, None);
                }
                first_failure = Some((ps.step.id, err));
                step_reports.push(rep);
                continue;
            }
            Err(e) => {
                let err = CliError::network(e);
                let rep = StepReport {
                    id: ps.step.id.clone(),
                    collection: ps.collection_name,
                    request: ps.request_name,
                    target: Some(connection),
                    status: "failed",
                    duration_ms: Some(elapsed_ms),
                    captured: BTreeMap::new(),
                    redacted_paths: Vec::new(),
                    checks: Vec::new(),
                    body: None,
                    body_truncated: false,
                    error: Some(err.message.clone()),
                };
                if !p.json {
                    print_step_text(&rep, None);
                }
                first_failure = Some((ps.step.id, err));
                step_reports.push(rep);
                continue;
            }
        };

        let raw_reply = reply_value(&response.message);
        let mut safe_reply = raw_reply.clone();
        let redacted_paths = redact::redact_value(&mut safe_reply, &redact_paths);
        if !redacted_paths.is_empty() {
            p.warn(format!(
                "шаг «{}»: замаскированы поля: {}",
                ps.step.id,
                redacted_paths.join(", ")
            ));
        }

        let mut checks = Vec::new();
        let mut step_failure: Option<CliError> = None;

        // 1. Проверка ok (по умолчанию ожидаем отсутствие err в NestJS-конверте)
        let api_err = service_error_message(&safe_reply);
        let actual_ok = api_err.is_none();
        let explicit_ok = ps.step.expect.as_ref().and_then(|e| e.ok);
        let expected_ok = explicit_ok.unwrap_or(true);
        if explicit_ok.is_some() || !actual_ok {
            let passed = actual_ok == expected_ok;
            let detail = if passed {
                None
            } else if expected_ok {
                Some(format!(
                    "ожидался ok=true, сервис вернул err: {}",
                    api_err.unwrap_or_default()
                ))
            } else {
                Some("ожидалась ошибка сервиса (ok=false), но err отсутствует".to_string())
            };
            if !passed && step_failure.is_none() {
                step_failure = Some(expect_failed_err(format!(
                    "шаг «{}»: {}",
                    ps.step.id,
                    detail.as_deref().unwrap_or("проверка ok не прошла")
                )));
            }
            checks.push(CheckReport {
                name: format!("ok=={expected_ok}"),
                ok: passed,
                detail,
            });
        }

        // 2. expect.hasPath и expect.equals
        if let Some(expect) = &ps.step.expect {
            for path in &expect.has_path {
                let found = resolve_json_path(&raw_reply, path).is_some();
                let detail = (!found).then(|| format!("путь «{path}» не найден"));
                if !found && step_failure.is_none() {
                    step_failure = Some(expect_failed_err(format!(
                        "шаг «{}»: путь «{path}» не найден",
                        ps.step.id
                    )));
                }
                checks.push(CheckReport {
                    name: format!("hasPath:{path}"),
                    ok: found,
                    detail,
                });
            }

            for (path, expected) in &expect.equals {
                let (passed, detail) = match resolve_json_path(&raw_reply, path) {
                    Some(actual) if actual == expected => (true, None),
                    Some(actual) => {
                        let actual_display = if redact::is_sensitive_path(path, &redact_paths) {
                            redact::REDACTED.to_string()
                        } else {
                            actual.to_string()
                        };
                        (
                            false,
                            Some(format!("ожидалось {expected}, получено {actual_display}")),
                        )
                    }
                    None => (false, Some(format!("путь «{path}» не найден"))),
                };
                if !passed && step_failure.is_none() {
                    step_failure = Some(expect_failed_err(format!(
                        "шаг «{}»: equals:{path} — {}",
                        ps.step.id,
                        detail.as_deref().unwrap_or("не совпало")
                    )));
                }
                checks.push(CheckReport {
                    name: format!("equals:{path}"),
                    ok: passed,
                    detail,
                });
            }
        }

        // 3. capture из сырого ответа; в лог/отчёт чувствительные пути маскируются
        let mut step_captured_raw = BTreeMap::new();
        let mut step_captured_display = BTreeMap::new();
        for (var_name, path) in &ps.step.capture {
            match resolve_json_path(&raw_reply, path) {
                Some(val) => {
                    let raw_val = value_to_var_string(val);
                    let display_val = if redact::is_sensitive_path(path, &redact_paths)
                        || redact::is_sensitive_field(var_name)
                    {
                        redact::REDACTED.to_string()
                    } else {
                        let (bounded, _) = redact::truncate_body(&raw_val, args.max_body_bytes);
                        bounded
                    };
                    step_captured_raw.insert(var_name.clone(), raw_val);
                    step_captured_display.insert(var_name.clone(), display_val);
                }
                None => {
                    let detail = format!("путь «{path}» не найден");
                    if step_failure.is_none() {
                        step_failure = Some(expect_failed_err(format!(
                            "шаг «{}»: capture «{var_name}» — {detail}",
                            ps.step.id
                        )));
                    }
                    checks.push(CheckReport {
                        name: format!("capture:{var_name}"),
                        ok: false,
                        detail: Some(detail),
                    });
                }
            }
        }

        // raw_reply больше не нужен — далее работаем только с safe_reply
        drop(raw_reply);

        let (bounded_body, body_truncated) = bound_json_body(&safe_reply, args.max_body_bytes);
        let text_body = if args.show_bodies && !p.json {
            let pretty = serde_json::to_string_pretty(&safe_reply)
                .unwrap_or_else(|_| safe_reply.to_string());
            let (bounded, _) = redact::truncate_body(&pretty, args.max_body_bytes);
            Some(bounded)
        } else {
            None
        };

        let status = if step_failure.is_none() {
            captured_runtime.extend(step_captured_raw);
            "ok"
        } else {
            "failed"
        };

        let rep = StepReport {
            id: ps.step.id.clone(),
            collection: ps.collection_name,
            request: ps.request_name,
            target: Some(connection),
            status,
            duration_ms: Some(elapsed_ms),
            captured: step_captured_display,
            redacted_paths,
            checks,
            body: Some(bounded_body),
            body_truncated,
            error: step_failure.as_ref().map(|e| e.message.clone()),
        };

        if !p.json {
            print_step_text(&rep, text_body.as_deref());
        }
        if let Some(err) = step_failure {
            first_failure = Some((ps.step.id, err));
        }
        step_reports.push(rep);
    }

    let total_steps = step_reports.len();
    let ok_steps = step_reports.iter().filter(|s| s.status == "ok").count();
    if !p.json {
        let mark = if first_failure.is_none() {
            "✓"
        } else {
            "✗"
        };
        eprintln!(
            "{mark} replay · {ok_steps}/{total_steps} шагов · {:.2}s",
            total_started.elapsed().as_secs_f64()
        );
    }

    let report = ReplayReport {
        mode: EXPECTED_MODE.to_string(),
        dry_run: false,
        description,
        steps: step_reports,
    };

    Ok(match first_failure {
        Some((_, err)) => Done::partial(report, err),
        None => Done::ok(report),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    static DB_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tcp-kai-replay-{prefix}-{}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: &std::path::Path) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            EnvVarGuard { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    async fn create_temp_db(path: &std::path::Path) -> SqlitePool {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("open temp sqlite");

        sqlx::query(
            r#"
            CREATE TABLE collections (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                pack_id INTEGER
            );
            CREATE TABLE env_packs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                vars TEXT NOT NULL DEFAULT '[]',
                collection_id INTEGER
            );
            CREATE TABLE requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                url TEXT,
                cmd TEXT,
                body TEXT,
                weight REAL,
                emit INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_id INTEGER NOT NULL REFERENCES requests(id) ON DELETE CASCADE,
                sent TEXT,
                received TEXT,
                timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
                execution_time REAL,
                ok INTEGER NOT NULL DEFAULT 1,
                cmd TEXT,
                url TEXT,
                pack TEXT
            );
            CREATE TABLE settings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                key TEXT NOT NULL UNIQUE,
                value TEXT
            );
            "#,
        )
        .execute(&pool)
        .await
        .expect("init schema");
        pool
    }

    fn nest_frame(body: &str) -> String {
        format!("{}#{}", body.encode_utf16().count(), body)
    }

    async fn spawn_mock_nest_server(
        expected_connections: usize,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, Value)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();

        let handle = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..expected_connections {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.expect("read");
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let json_part = text
                    .split_once('#')
                    .map(|(_, b)| b)
                    .expect("length-prefixed frame");
                let frame: Value = serde_json::from_str(json_part).expect("frame json");
                let pattern = frame["pattern"].as_str().unwrap_or_default().to_string();
                let id = frame["id"].as_str().unwrap_or_default().to_string();
                let data = frame["data"].clone();

                let response_payload = match pattern.as_str() {
                    "org.bootstrap" => serde_json::json!({
                        "org": { "id": "org-synthetic-42", "name": "Demo Org" },
                        "sessionToken": "CANARY_SECRET_SESSION_TOKEN",
                        "items": [
                            { "name": "alpha", "apiKey": "CANARY_SECRET_API_KEY" }
                        ]
                    }),
                    "org.get-details" => serde_json::json!({
                        "orgId": data["orgId"],
                        "status": "active",
                        "apiKey": "CANARY_STEP2_API_KEY"
                    }),
                    other => serde_json::json!({ "unknown": other }),
                };

                let envelope = serde_json::json!({
                    "err": null,
                    "response": response_payload,
                    "isDisposed": true,
                    "id": id
                });
                let framed = nest_frame(&serde_json::to_string(&envelope).unwrap());
                socket.write_all(framed.as_bytes()).await.expect("write");
                socket.flush().await.expect("flush");
                received.push((pattern, data));
            }
            received
        });
        (addr, handle)
    }

    #[test]
    fn loopback_target_accepts_only_loopback_hosts() {
        for ok in ["127.0.0.1:18011", "localhost:18011", "[::1]:18011"] {
            assert!(is_loopback_target(ok), "{ok} должен быть разрешён");
        }
        for bad in [
            "10.0.0.1:18011",
            "192.168.1.5:18011",
            "example.com:18011",
            "127.0.0.1.evil.com:18011",
            "0.0.0.0:18011",
            "[::ffff:127.0.0.1]:18011",
            "localhost:0",
            "127.0.0.1",
        ] {
            assert!(!is_loopback_target(bad), "{bad} должен быть отклонён");
        }
    }

    #[tokio::test]
    async fn replay_executes_two_steps_captures_masks_and_leaves_history_empty() {
        let _lock = DB_ENV_LOCK.lock().await;
        let tmp = TempDir::new("e2e");
        let db_file = tmp.join("app.db");
        let pool = create_temp_db(&db_file).await;

        let (addr, server) = spawn_mock_nest_server(2).await;
        let (host, port) = addr.split_once(':').unwrap();

        let col_id = db::insert_collection(&pool, "demo").await.unwrap();
        let pack_id = db::insert_pack(
            &pool,
            "local",
            &[
                EnvVar {
                    key: "host".into(),
                    value: host.into(),
                },
                EnvVar {
                    key: "port".into(),
                    value: port.into(),
                },
            ],
            Some(col_id),
        )
        .await
        .unwrap();
        db::set_collection_pack(&pool, col_id, Some(pack_id))
            .await
            .unwrap();

        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "bootstrap",
                url: "{{host}}:{{port}}",
                cmd: "org.bootstrap",
                body: "{}",
                emit: false,
            },
        )
        .await
        .unwrap();
        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "details",
                url: "{{host}}:{{port}}",
                cmd: "org.get-details",
                body: "{}",
                emit: false,
            },
        )
        .await
        .unwrap();

        let scenario_path = tmp.join("scenario.json");
        let scenario_json = serde_json::json!({
            "version": 1,
            "mode": "local_read_only",
            "description": "Synthetic two-step read-only replay",
            "steps": [
                {
                    "id": "step-1",
                    "collection": "demo",
                    "request": "bootstrap",
                    "capture": {
                        "orgId": "response.org.id",
                        "tok": "response.sessionToken"
                    },
                    "expect": {
                        "ok": true,
                        "hasPath": ["response.org.id", "response.items.0.name"],
                        "equals": {
                            "response.org.name": "Demo Org"
                        }
                    }
                },
                {
                    "id": "step-2",
                    "collection": "demo",
                    "request": "details",
                    "body": { "orgId": "{{orgId}}" },
                    "expect": {
                        "ok": true,
                        "equals": {
                            "response.orgId": "org-synthetic-42",
                            "response.status": "active"
                        }
                    }
                }
            ]
        });
        std::fs::write(
            &scenario_path,
            serde_json::to_string_pretty(&scenario_json).unwrap(),
        )
        .unwrap();

        let _env_guard = EnvVarGuard::set("TCP_KAI_DB", &db_file);
        let mut printer = Printer::new(true);
        let done = run(
            ReplayArgs {
                file: scenario_path.to_string_lossy().into_owned(),
                var: Vec::new(),
                dry_run: false,
                show_bodies: false,
                max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
            },
            &mut printer,
        )
        .await
        .expect("replay must succeed");

        assert_eq!(done.code, code::OK);
        assert!(done.error.is_none());

        // Сервер получил 2 шага, во 2-м — захваченный orgId
        let frames = server.await.expect("server");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0, "org.bootstrap");
        assert_eq!(frames[1].0, "org.get-details");
        assert_eq!(frames[1].1["orgId"], "org-synthetic-42");

        // В итоговом JSON ни один canary-секрет не просочился, captured.tok замаскирован
        let out_str = serde_json::to_string(&done.data).unwrap();
        for canary in [
            "CANARY_SECRET_SESSION_TOKEN",
            "CANARY_SECRET_API_KEY",
            "CANARY_STEP2_API_KEY",
        ] {
            assert!(!out_str.contains(canary), "утечка {canary}: {out_str}");
        }
        assert_eq!(
            done.data["steps"][0]["captured"]["orgId"],
            "org-synthetic-42"
        );
        assert_eq!(done.data["steps"][0]["captured"]["tok"], redact::REDACTED);
        assert_eq!(
            done.data["steps"][0]["body"]["response"]["sessionToken"],
            redact::REDACTED
        );
        assert_eq!(
            done.data["steps"][0]["body"]["response"]["items"][0]["apiKey"],
            redact::REDACTED
        );

        // Таблица history в БД осталась абсолютно пустой
        let history_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM history")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(history_count, 0, "replay не должен писать в history");
    }

    #[tokio::test]
    async fn replay_rejects_non_loopback_emit_and_supports_dry_run() {
        let tmp = TempDir::new("guards");
        let db_file = tmp.join("app.db");
        let pool = create_temp_db(&db_file).await;

        let col_id = db::insert_collection(&pool, "svc").await.unwrap();
        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "read",
                url: "127.0.0.1:18011",
                cmd: "svc.read",
                body: "{}",
                emit: false,
            },
        )
        .await
        .unwrap();
        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "fire-event",
                url: "127.0.0.1:18011",
                cmd: "svc.event",
                body: "{}",
                emit: true,
            },
        )
        .await
        .unwrap();

        // 1. Non-loopback адрес → local_only (код 2), без подключения к сети
        let remote_file = tmp.join("remote.json");
        std::fs::write(
            &remote_file,
            serde_json::json!({
                "version": 1,
                "mode": "local_read_only",
                "steps": [{
                    "id": "s1",
                    "collection": "svc",
                    "request": "read",
                    "url": "10.0.0.1:18011"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut p = Printer::new(true);
        let err = match run_with_pool(
            ReplayArgs {
                file: remote_file.to_string_lossy().into_owned(),
                var: Vec::new(),
                dry_run: false,
                show_bodies: false,
                max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
            },
            &pool,
            &mut p,
        )
        .await
        {
            Ok(_) => panic!("non-loopback должен отклоняться"),
            Err(e) => e,
        };
        assert_eq!((err.code, err.kind), (code::TOOL, "local_only"));

        // 2. emit == true → local_only (код 2)
        let emit_file = tmp.join("emit.json");
        std::fs::write(
            &emit_file,
            serde_json::json!({
                "version": 1,
                "mode": "local_read_only",
                "steps": [{
                    "id": "s1",
                    "collection": "svc",
                    "request": "fire-event"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut p = Printer::new(true);
        let err = match run_with_pool(
            ReplayArgs {
                file: emit_file.to_string_lossy().into_owned(),
                var: Vec::new(),
                dry_run: false,
                show_bodies: false,
                max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
            },
            &pool,
            &mut p,
        )
        .await
        {
            Ok(_) => panic!("emit запрос должен отклоняться"),
            Err(e) => e,
        };
        assert_eq!((err.code, err.kind), (code::TOOL, "local_only"));

        // 3. Неверная версия / режим → usage (код 2); неизвестный запрос → not_found (код 3, не создаётся)
        for (fname, bad_json, expected_code, expected_kind) in [
            (
                "bad-ver.json",
                serde_json::json!({
                    "version": 2,
                    "mode": "local_read_only",
                    "steps": [{ "id": "s1", "collection": "svc", "request": "read" }]
                }),
                code::TOOL,
                "usage",
            ),
            (
                "bad-mode.json",
                serde_json::json!({
                    "version": 1,
                    "mode": "prod_write",
                    "steps": [{ "id": "s1", "collection": "svc", "request": "read" }]
                }),
                code::TOOL,
                "usage",
            ),
            (
                "missing-req.json",
                serde_json::json!({
                    "version": 1,
                    "mode": "local_read_only",
                    "steps": [{ "id": "s1", "collection": "svc", "request": "does-not-exist" }]
                }),
                code::NOT_FOUND,
                "not_found",
            ),
        ] {
            let f = tmp.join(fname);
            std::fs::write(&f, bad_json.to_string()).unwrap();
            let mut p = Printer::new(true);
            let err = match run_with_pool(
                ReplayArgs {
                    file: f.to_string_lossy().into_owned(),
                    var: Vec::new(),
                    dry_run: true,
                    show_bodies: false,
                    max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
                },
                &pool,
                &mut p,
            )
            .await
            {
                Ok(_) => panic!("{fname} должен отклоняться"),
                Err(e) => e,
            };
            assert_eq!(
                (err.code, err.kind),
                (expected_code, expected_kind),
                "{fname}"
            );
        }
        // Автозаведение запросов в replay отключено: в БД всё ещё только 2 запроса
        let req_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(req_count, 2);

        // 4. --dry-run проходит на loopback-адресе даже без запущенного TCP-сервера
        let dry_file = tmp.join("dry.json");
        std::fs::write(
            &dry_file,
            serde_json::json!({
                "version": 1,
                "mode": "local_read_only",
                "steps": [{
                    "id": "s1",
                    "collection": "svc",
                    "request": "read",
                    "url": "127.0.0.1:1"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let mut p = Printer::new(true);
        let done = run_with_pool(
            ReplayArgs {
                file: dry_file.to_string_lossy().into_owned(),
                var: Vec::new(),
                dry_run: true,
                show_bodies: false,
                max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
            },
            &pool,
            &mut p,
        )
        .await
        .expect("dry-run должен пройти без TCP connect");
        assert_eq!(done.code, code::OK);
        assert_eq!(done.data["dryRun"], true);
        assert_eq!(done.data["steps"][0]["status"], "dry_run");
        assert_eq!(done.data["steps"][0]["target"], "127.0.0.1:1");
    }

    #[tokio::test]
    async fn replay_capture_miss_fails_step_and_skips_dependents() {
        let tmp = TempDir::new("capture-miss");
        let db_file = tmp.join("app.db");
        let pool = create_temp_db(&db_file).await;

        // Ожидаем только 1 подключение: шаг 2 не должен запускаться вообще
        let (addr, server) = spawn_mock_nest_server(1).await;
        let col_id = db::insert_collection(&pool, "demo").await.unwrap();
        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "bootstrap",
                url: &addr,
                cmd: "org.bootstrap",
                body: "{}",
                emit: false,
            },
        )
        .await
        .unwrap();
        db::insert_request(
            &pool,
            &db::NewRequest {
                collection_id: col_id,
                name: "details",
                url: &addr,
                cmd: "org.get-details",
                body: "{}",
                emit: false,
            },
        )
        .await
        .unwrap();

        let scenario_path = tmp.join("miss.json");
        std::fs::write(
            &scenario_path,
            serde_json::json!({
                "version": 1,
                "mode": "local_read_only",
                "steps": [
                    {
                        "id": "s1",
                        "collection": "demo",
                        "request": "bootstrap",
                        "capture": { "missingVar": "response.doesNotExist" }
                    },
                    {
                        "id": "s2",
                        "collection": "demo",
                        "request": "details",
                        "body": { "orgId": "{{missingVar}}" }
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let mut p = Printer::new(true);
        let done = run_with_pool(
            ReplayArgs {
                file: scenario_path.to_string_lossy().into_owned(),
                var: Vec::new(),
                dry_run: false,
                show_bodies: false,
                max_body_bytes: redact::DEFAULT_MAX_BODY_BYTES,
            },
            &pool,
            &mut p,
        )
        .await
        .expect("partial result");

        assert_eq!(done.code, code::NOT_APPLIED);
        assert_eq!(done.error.as_ref().unwrap().kind, "expect_failed");
        assert_eq!(done.data["steps"][0]["status"], "failed");
        assert_eq!(done.data["steps"][1]["status"], "skipped");
        let frames = server.await.expect("server");
        assert_eq!(frames.len(), 1);
    }
}
