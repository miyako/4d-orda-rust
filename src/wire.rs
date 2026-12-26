//! Encoding rules shared by every ORDA client; checked against tests/spec/vectors.json.
use crate::error::{Error, Result};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// A calendar day without a time zone, the way 4D stores dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl Date {
    pub const fn new(year: u16, month: u8, day: u8) -> Self {
        Date { year, month, day }
    }
    pub(crate) fn wire(self) -> String {
        format!("{}!{}!{}", self.day, self.month, self.year)
    }
    pub(crate) fn parse(s: &str) -> Option<Self> {
        let whole = |p: &str| p.bytes().all(|b| b.is_ascii_digit()).then(|| p.parse::<u16>().ok()).flatten();
        let (y, m, d) = if let [d, m, y] = s.split('!').collect::<Vec<_>>()[..] {
            (whole(y)?, whole(m)?, whole(d)?)
        } else {
            let s = s.trim_matches('!');
            let mut p = s.get(..10)?.split('-').map(whole);
            (p.next()??, p.next()??, p.next()??)
        };
        (y > 0 && (1..=12).contains(&m) && (1..=31).contains(&d)).then(|| Date::new(y, m as u8, d as u8))
    }
}
impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}
/// The form used for filter values and function arguments.
impl From<Date> for Json {
    fn from(d: Date) -> Json {
        Json::String(format!("{d}T00:00:00Z"))
    }
}
impl serde::Serialize for Date {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(&format_args!("{self}T00:00:00Z"))
    }
}

/// Percent-encode everything but RFC 3986 unreserved characters.
pub(crate) fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// JSON in plain ASCII. 4D wraps `$params` in '...', so quotes inside strings must be \u escapes.
pub(crate) fn param_json(v: &Json) -> String {
    let mut out = String::new();
    let mut escaped = false;
    for c in v.to_string().chars() {
        match c {
            '"' if escaped => out.push_str("u0022"),
            '\'' => out.push_str("\\u0027"),
            c if c > '~' => {
                for u in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{u:04x}");
                }
            }
            c => out.push(c),
        }
        escaped = c == '\\' && !escaped;
    }
    out
}

/// The `$filter`/`$params` query string. `params` is null, a list, or an object of named values.
pub(crate) fn bind(filter: &str, params: &Json) -> Result<String> {
    let (mut values, named) = match params {
        Json::Null => (vec![], None),
        Json::Array(list) => (list.clone(), None),
        Json::Object(map) => (vec![], Some(map)),
        _ => return Err(Error::usage("params must be a JSON array or object")),
    };
    let given = named.map_or(values.len(), |m| m.len());
    let (mut slots, mut used) = (HashMap::<&str, usize>::new(), HashSet::new());
    let mut text = String::new();
    let mut rest = filter;
    while let Some(c) = rest.chars().next() {
        let mut len = c.len_utf8();
        let mut replacement = None;
        if c == '\'' || c == '"' {
            len = rest[1..].find(c).map_or(1, |end| end + 2);
        } else if c == ':' {
            let word = &rest[1..];
            let digits = word.starts_with(|c: char| c.is_ascii_digit());
            let end = word.find(|c: char| !(c.is_ascii_digit() || !digits && (c == '_' || c.is_alphanumeric()))).unwrap_or(word.len());
            let name = &word[..end];
            if !name.is_empty() {
                len += end;
                let missing = || Error::usage(format!("no value for placeholder :{name}"));
                if digits {
                    let n: usize = name.parse().map_err(|_| missing())?;
                    if named.is_some() || n < 1 || n > given {
                        return Err(missing());
                    }
                    used.insert(n);
                } else {
                    let value = named.and_then(|m| m.get(name)).ok_or_else(missing)?;
                    let slot = *slots.entry(name).or_insert_with(|| {
                        values.push(value.clone());
                        values.len()
                    });
                    replacement = Some(format!(":{slot}"));
                }
            }
        }
        text.push_str(replacement.as_deref().unwrap_or(&rest[..len]));
        rest = &rest[len..];
    }
    if slots.len() + used.len() != given {
        return Err(Error::usage("some bound values are not used by the filter"));
    }
    let mut out = format!("$filter='{}'", pct(&text.replace('\'', "\\u0027").replace('"', "\\u0022")));
    if !values.is_empty() {
        let _ = write!(out, "&$params='{}'", pct(&param_json(&Json::Array(values))));
    }
    Ok(out)
}

pub(crate) fn entity_path(dataclass: &str, key: &str, bracket: bool) -> String {
    if !bracket {
        return format!("{dataclass}({})", pct(key));
    }
    let mut esc = String::new();
    for c in key.chars() {
        if c < ' ' || c == '\x7f' || "'&\"()[]/\\".contains(c) {
            let _ = write!(esc, "\\u{:04X}", c as u32);
        } else {
            esc.push(c);
        }
    }
    format!("{dataclass}[{}]", pct(&esc))
}

fn is_ident(s: &str) -> bool {
    s.starts_with(|c: char| c == '_' || c.is_alphabetic()) && s.chars().all(|c| c == '_' || c.is_alphanumeric())
}
fn is_path(s: &str) -> bool {
    s.split('.').all(is_ident)
}

pub(crate) fn name(s: &str) -> Result<String> {
    if is_ident(s) { Ok(pct(s)) } else { Err(Error::usage(format!("invalid name {s:?}"))) }
}
pub(crate) fn attribute_path(s: &str) -> Result<String> {
    if is_path(s) { Ok(pct(s)) } else { Err(Error::usage(format!("invalid attribute {s:?}"))) }
}

pub(crate) fn attributes(columns: &[String]) -> Result<Option<String>> {
    if let Some(bad) = columns.iter().find(|c| *c != "*" && !is_path(c.strip_suffix(".*").unwrap_or(c))) {
        return Err(Error::usage(format!("invalid column {bad:?}")));
    }
    if columns.is_empty() || columns == ["*"] {
        return Ok(None);
    }
    Ok(Some(format!("$attributes={}", columns.iter().map(|c| pct(c)).collect::<Vec<_>>().join(","))))
}

pub(crate) fn order_by(order: &str) -> Result<Option<String>> {
    if order.is_empty() {
        return Ok(None);
    }
    for part in order.split(',') {
        let words: Vec<_> = part.split(' ').filter(|w| !w.is_empty()).collect();
        let ok = match words[..] {
            [path] => is_path(path),
            [path, way] => is_path(path) && ["asc", "desc"].contains(&way.to_ascii_lowercase().as_str()),
            _ => false,
        };
        if !ok {
            return Err(Error::usage(format!("invalid order {part:?}")));
        }
    }
    Ok(Some(format!("$orderby='{}'", pct(order))))
}

pub(crate) fn text(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        Json::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
pub(crate) fn as_i64(v: &Json) -> i64 {
    v.as_i64().unwrap_or_else(|| v.as_f64().unwrap_or(0.0) as i64)
}
/// The entity set id in a response.
pub(crate) fn set_id(body: &Json) -> Option<String> {
    let uri = body["__ENTITYSET"].as_str()?.split('?').next()?;
    uri.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{check, Kind};

    #[test]
    fn vectors() {
        let v: Json = serde_json::from_str(include_str!("../tests/spec/vectors.json")).unwrap();
        let list = |k: &str| v[k].as_array().unwrap().clone();
        let s = |v: &Json| v.as_str().unwrap().to_owned();
        for c in list("bind") {
            assert_eq!(bind(&s(&c["filter"]), &c["params"]).unwrap(), s(&c["query"]), "{}", c["name"]);
        }
        for c in list("bind_errors") {
            assert_eq!(bind(&s(&c["filter"]), &c["params"]).unwrap_err().kind, Kind::Usage, "{}", c["name"]);
        }
        for c in list("entity_path") {
            assert_eq!(entity_path(&s(&c["dataclass"]), &text(&c["key"]), c["style"] == "bracket"), s(&c["path"]), "{}", c["name"]);
        }
        for c in list("decode_date") {
            let got = c["in"].as_str().and_then(Date::parse).map(|d| d.to_string());
            assert_eq!(got.as_deref(), c["out"].as_str(), "{}", c["in"]);
        }
        for c in list("encode_date") {
            assert_eq!(Date::parse(&s(&c["in"])).unwrap().wire(), s(&c["out"]));
        }
        for c in list("errors") {
            let want = match c["raises"].as_str() {
                None => None,
                Some("ServerError") => Some(Kind::Server),
                Some("StaleEntityError") => Some(Kind::Stale),
                Some("LockedError") => Some(Kind::Locked),
                Some("AuthError") => Some(Kind::Auth),
                Some("NoLicenseError") => Some(Kind::NoLicense),
                Some(other) => panic!("{other}"),
            };
            assert_eq!(check(c["status"].as_u64().unwrap() as u16, &c["body"]).err().map(|e| e.kind), want, "{}", c["name"]);
        }
    }

    #[test]
    fn odd_filters() {
        assert!(bind("a = 'unclosed", &Json::Null).is_ok());
        assert!(bind("é = :é", &serde_json::json!({"é": 1})).is_ok());
        assert!(bind("a = :", &Json::Null).is_ok());
        for bad in ["", "a b", "a.", "1a", "a/b", "é;"] {
            assert!(name(bad).is_err(), "{bad}");
        }
        assert!(order_by("a desc, b.c  ASC,d").is_ok());
        assert!(order_by("a desc x").is_err());
    }
}
