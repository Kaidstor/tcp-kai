//! Безопасное маскирование JSON-ответов и ограничение размера тела вывода.
//!
//! Правила имён полей согласованы с `sql-kai/redact.rs` (+ `cookie` для HTTP/TCP
//! заголовков и токенов): сравнение без учёта регистра, `null` не трогаем,
//! заменяем только не-`Null` скалярные значения.

use serde_json::Value;

pub const REDACTED: &str = "[redacted]";

/// Лимит тела по умолчанию при отображении в `replay` (16 КБ).
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024;

/// Имя поля похоже на секрет/учётные данные?
/// Сравнение без учёта регистра (дефисы приводятся к `_`): вхождения
/// `password`/`passwd`/`pwd`/`secret`/`passphrase`/`credential`/`privatekey`/
/// `authorization`/`cookie`, суффиксы `token`/`tokens`/`_key`/`_keys`/
/// `apikey`/`apikeys`/`_salt`/`_jwt`/`_hash`, точные `salt`/`jwt`.
pub fn is_sensitive_field(name: &str) -> bool {
    let n = name.to_ascii_lowercase().replace('-', "_");
    const CONTAINS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "secret",
        "passphrase",
        "credential",
        "privatekey",
        "authorization",
        "cookie",
    ];
    const SUFFIXES: &[&str] = &[
        "token", "tokens", "_key", "_keys", "apikey", "apikeys", "_salt", "_jwt", "_hash",
    ];
    const EXACT: &[&str] = &["salt", "jwt"];

    CONTAINS.iter().any(|p| n.contains(p))
        || SUFFIXES.iter().any(|s| n.ends_with(s))
        || EXACT.contains(&n.as_str())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSeg {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathMatcherSeg {
    Key(String),
    Index(usize),
    AnyIndex,
}

fn format_path(segs: &[PathSeg]) -> String {
    let mut out = String::new();
    for seg in segs {
        match seg {
            PathSeg::Key(k) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(k);
            }
            PathSeg::Index(i) => {
                out.push('[');
                out.push_str(&i.to_string());
                out.push(']');
            }
        }
    }
    out
}

/// Разбирает путь вида `response.items[0].apiKey`, `response.items.0.apiKey`,
/// `response.items[].apiKey` или `response.items.*.apiKey`.
fn parse_matcher(path: &str) -> Vec<PathMatcherSeg> {
    let mut out = Vec::new();
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return out;
    }

    for part in trimmed.split('.') {
        if part.is_empty() {
            continue;
        }
        if part == "*" {
            out.push(PathMatcherSeg::AnyIndex);
            continue;
        }
        if !part.contains('[') {
            if let Ok(idx) = part.parse::<usize>() {
                out.push(PathMatcherSeg::Index(idx));
            } else {
                out.push(PathMatcherSeg::Key(part.to_string()));
            }
            continue;
        }

        // Разбираем фрагменты вида `items[0][1]` или `items[]`
        let mut rest = part;
        if let Some(bracket) = rest.find('[') {
            let head = &rest[..bracket];
            if !head.is_empty() {
                out.push(PathMatcherSeg::Key(head.to_string()));
            }
            rest = &rest[bracket..];
        }
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                break;
            };
            let inner = after_open[..close].trim();
            if inner.is_empty() || inner == "*" {
                out.push(PathMatcherSeg::AnyIndex);
            } else if let Ok(idx) = inner.parse::<usize>() {
                out.push(PathMatcherSeg::Index(idx));
            } else {
                out.push(PathMatcherSeg::Key(inner.to_string()));
            }
            rest = &after_open[close + 1..];
        }
    }
    out
}

fn seg_matches(pattern: &PathMatcherSeg, seg: &PathSeg) -> bool {
    match (pattern, seg) {
        (PathMatcherSeg::Key(a), PathSeg::Key(b)) => a.eq_ignore_ascii_case(b),
        (PathMatcherSeg::Index(a), PathSeg::Index(b)) => a == b,
        // `items.0` также может встретиться как строковый ключ `"0"` в объекте
        (PathMatcherSeg::Index(a), PathSeg::Key(b)) => b.parse::<usize>().ok() == Some(*a),
        (PathMatcherSeg::AnyIndex, PathSeg::Index(_)) => true,
        _ => false,
    }
}

/// Совпадает ли `segs` с шаблоном `pattern` (или лежит внутри него).
fn path_matches_pattern(segs: &[PathSeg], pattern: &[PathMatcherSeg]) -> bool {
    if pattern.is_empty() || segs.len() < pattern.len() {
        return false;
    }
    pattern
        .iter()
        .zip(segs.iter())
        .all(|(p, s)| seg_matches(p, s))
}

fn parse_concrete_path(path: &str) -> Vec<PathSeg> {
    parse_matcher(path)
        .into_iter()
        .filter_map(|seg| match seg {
            PathMatcherSeg::Key(k) => Some(PathSeg::Key(k)),
            PathMatcherSeg::Index(i) => Some(PathSeg::Index(i)),
            PathMatcherSeg::AnyIndex => None,
        })
        .collect()
}

/// Проверяет, считается ли JSON-путь чувствительным (по имени любого сегмента
/// или по совпадению с `extra_paths`).
pub fn is_sensitive_path(path: &str, extra_paths: &[String]) -> bool {
    let segs = parse_concrete_path(path);
    if segs
        .iter()
        .any(|s| matches!(s, PathSeg::Key(k) if is_sensitive_field(k)))
    {
        return true;
    }
    let patterns: Vec<Vec<PathMatcherSeg>> = extra_paths
        .iter()
        .map(|p| parse_matcher(p))
        .filter(|p| !p.is_empty())
        .collect();
    patterns.iter().any(|pat| path_matches_pattern(&segs, pat))
}

/// Рекурсивно маскирует не-`Null` скалярные значения чувствительных полей и
/// дополнительных путей `extra_paths`, заменяя их на `"[redacted]"`.
///
/// Возвращает список уникальных замаскированных JSON-путей в порядке обхода
/// (например, `response.sessionToken`, `response.items[0].apiKey`).
pub fn redact_value(value: &mut Value, extra_paths: &[String]) -> Vec<String> {
    let patterns: Vec<Vec<PathMatcherSeg>> = extra_paths
        .iter()
        .map(|p| parse_matcher(p))
        .filter(|p| !p.is_empty())
        .collect();
    let mut current = Vec::new();
    let mut masked = Vec::new();
    walk(value, false, &patterns, &mut current, &mut masked);
    masked
}

fn walk(
    value: &mut Value,
    inherited_sensitive: bool,
    patterns: &[Vec<PathMatcherSeg>],
    current: &mut Vec<PathSeg>,
    masked: &mut Vec<String>,
) {
    let is_sensitive =
        inherited_sensitive || patterns.iter().any(|p| path_matches_pattern(current, p));

    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                current.push(PathSeg::Key(k.clone()));
                let child_sensitive = is_sensitive || is_sensitive_field(k);
                walk(v, child_sensitive, patterns, current, masked);
                current.pop();
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter_mut().enumerate() {
                current.push(PathSeg::Index(i));
                walk(v, is_sensitive, patterns, current, masked);
                current.pop();
            }
        }
        Value::Null => {}
        Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            if is_sensitive {
                *value = Value::String(REDACTED.to_string());
                let path = format_path(current);
                if !path.is_empty() && !masked.contains(&path) {
                    masked.push(path);
                }
            }
        }
    }
}

/// Ограничивает размер текста для отображения по числу байт (с безопасной
/// обрезкой по границе UTF-8 символа). Возвращает `(текст, был_обрезан)`.
pub fn truncate_body(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = format!(
        "{}\n... [truncated: {} of {} bytes]",
        &text[..end],
        end,
        text.len()
    );
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_nested_objects_arrays_preserves_null_and_blocks_canaries() {
        let canary_tok = "CANARY_SESSION_TOKEN_98765";
        let canary_key = "CANARY_API_KEY_54321";
        let canary_cookie = "CANARY_COOKIE_VALUE";
        let canary_extra = "CANARY_CUSTOM_TAX_ID";

        let mut payload = json!({
            "response": {
                "org": {
                    "id": "org-42",
                    "taxId": canary_extra,
                    "author": "alice",
                    "token_count": 3
                },
                "sessionToken": canary_tok,
                "refresh_token": null,
                "items": [
                    { "name": "first", "apiKey": canary_key, "cookie": canary_cookie },
                    { "name": "second", "apiKey": null, "password": null }
                ],
                "credentials": {
                    "pin": 1234,
                    "note": null
                }
            }
        });

        let extra = vec!["response.org.taxId".to_string()];
        let masked = redact_value(&mut payload, &extra);

        assert_eq!(
            masked,
            vec![
                "response.org.taxId",
                "response.sessionToken",
                "response.items[0].apiKey",
                "response.items[0].cookie",
                "response.credentials.pin",
            ]
        );

        // null и нечувствительные поля сохраняются как есть
        assert_eq!(payload["response"]["org"]["id"], "org-42");
        assert_eq!(payload["response"]["org"]["author"], "alice");
        assert_eq!(payload["response"]["org"]["token_count"], 3);
        assert!(payload["response"]["refresh_token"].is_null());
        assert!(payload["response"]["items"][1]["apiKey"].is_null());
        assert!(payload["response"]["items"][1]["password"].is_null());
        assert!(payload["response"]["credentials"]["note"].is_null());

        // ни один canary-секрет не просочился в итоговый JSON
        let serialized = serde_json::to_string(&payload).unwrap();
        for canary in [canary_tok, canary_key, canary_cookie, canary_extra, "1234"] {
            assert!(
                !serialized.contains(canary),
                "canary «{canary}» просочился: {serialized}"
            );
        }
    }

    #[test]
    fn extra_paths_match_dot_index_bracket_index_and_wildcard() {
        let mut payload = json!({
            "response": {
                "items": [
                    { "ssn": "111", "code": "A" },
                    { "ssn": "222", "code": "B" }
                ]
            }
        });
        let masked = redact_value(
            &mut payload,
            &[
                "response.items.0.code".to_string(),
                "response.items[].ssn".to_string(),
            ],
        );
        assert_eq!(
            masked,
            vec![
                "response.items[0].ssn",
                "response.items[0].code",
                "response.items[1].ssn",
            ]
        );
        assert_eq!(payload["response"]["items"][1]["code"], "B");
    }

    #[test]
    fn sensitive_path_detects_field_names_and_extra_paths() {
        let extra = vec!["response.org.taxId".to_string()];
        assert!(is_sensitive_path("response.sessionToken", &extra));
        assert!(is_sensitive_path("response.items.0.apiKey", &extra));
        assert!(is_sensitive_path("response.org.taxId", &extra));
        assert!(!is_sensitive_path("response.org.id", &extra));
        assert!(!is_sensitive_path("response.org.token_count", &extra));
    }

    #[test]
    fn sensitive_field_handles_plurals_and_hyphens_without_false_positives() {
        for sensitive in [
            "tokens",
            "sessionTokens",
            "apiKeys",
            "api_keys",
            "x-api-key",
            "x-auth-token",
            "private-key",
        ] {
            assert!(
                is_sensitive_field(sensitive),
                "«{sensitive}» должен считаться чувствительным"
            );
        }
        for safe in ["token_count", "monkey", "monkeys", "keyboard", "author"] {
            assert!(
                !is_sensitive_field(safe),
                "«{safe}» не должен маскироваться"
            );
        }
    }

    #[test]
    fn truncate_body_respects_utf8_boundaries() {
        let text = "привет мир 🇷🇺";
        let (short, cut) = truncate_body(text, 7);
        assert!(cut);
        // 7 байт попадает внутрь 4-й кириллической буквы — отрезаем ровно по 6 байт ("при")
        assert!(short.starts_with("при\n... [truncated: 6 of "));

        let (full, cut_full) = truncate_body(text, text.len());
        assert!(!cut_full);
        assert_eq!(full, text);
    }
}
