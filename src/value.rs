use crate::error::{Error, Result};
use crate::wire::{as_i64, text, Date};
use serde_json::{Map, Value as Json};
use std::collections::HashMap;

/// A value read from an entity.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Date(Date),
    /// An N->1 relation that was not fetched: only the related key is known.
    Ref { dataclass: String, key: String },
    /// An image, BLOB or 1->N relation left on the server. Read files with `Client::download`.
    Deferred(String),
    /// A fetched N->1 relation.
    Row(Box<Row>),
    /// A fetched 1->N relation.
    Rows(Vec<Row>),
    /// One value for each entity of a 1->N relation.
    List(Vec<Value>),
    /// An object attribute, or a number that does not fit in `i64`.
    Json(Json),
}

/// One entity: its columns, and what 4D needs to write it back.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub dataclass: String,
    pub key: String,
    pub stamp: i64,
    /// In the order asked for.
    pub columns: Vec<(String, Value)>,
}

impl Row {
    pub fn get(&self, column: &str) -> Option<&Value> {
        self.columns.iter().find(|(n, _)| n == column).map(|(_, v)| v)
    }
    pub fn text(&self, column: &str) -> Option<&str> {
        match self.get(column)? { Value::Text(s) => Some(s), _ => None }
    }
    pub fn int(&self, column: &str) -> Option<i64> {
        match self.get(column)? { Value::Int(n) => Some(*n), _ => None }
    }
    /// Also accepts integers.
    pub fn float(&self, column: &str) -> Option<f64> {
        match self.get(column)? { Value::Float(n) => Some(*n), Value::Int(n) => Some(*n as f64), _ => None }
    }
    pub fn bool(&self, column: &str) -> Option<bool> {
        match self.get(column)? { Value::Bool(b) => Some(*b), _ => None }
    }
    pub fn date(&self, column: &str) -> Option<Date> {
        match self.get(column)? { Value::Date(d) => Some(*d), _ => None }
    }
    /// As a value for `insert` or `update`: sets a relation to this entity.
    pub fn reference(&self) -> Json {
        reference(&self.key)
    }
}

/// As a value for `insert` or `update`: sets a relation to the entity with this key.
pub fn reference(key: &str) -> Json {
    serde_json::json!({ "__KEY": key })
}

/// One exposed table.
#[derive(Debug, Clone)]
pub struct Dataclass {
    pub key: Vec<String>,
    pub attributes: HashMap<String, Attribute>,
}

/// One exposed field, relation or computed attribute.
#[derive(Debug, Clone)]
pub struct Attribute {
    pub kind: String,
    pub r#type: String,
}

impl Attribute {
    /// The dataclass that a relation leads to.
    fn target(&self) -> &str {
        self.r#type.strip_suffix("Selection").unwrap_or(&self.r#type)
    }
}

/// The exposed dataclasses, by name.
#[derive(Debug, Clone)]
pub struct Catalog {
    pub dataclasses: HashMap<String, Dataclass>,
    pub(crate) bracket: bool,
}

fn list(v: &Json) -> impl Iterator<Item = &Json> {
    v.as_array().into_iter().flatten()
}

impl Catalog {
    pub(crate) fn new(raw: &Json) -> Self {
        let dataclasses = list(&raw["dataClasses"]).map(|d| {
            let attributes = list(&d["attributes"])
                .map(|a| (text(&a["name"]), Attribute { kind: text(&a["kind"]), r#type: text(&a["type"]) })).collect();
            (text(&d["name"]), Dataclass { key: list(&d["key"]).map(|k| text(&k["name"])).collect(), attributes })
        }).collect();
        Catalog { dataclasses, bracket: raw["properties"]["supportJSONEntityKey"] == true }
    }

    /// Follow relations along a dotted path.
    fn attribute(&self, dataclass: &str, path: &str) -> Option<&Attribute> {
        let mut class = dataclass;
        let mut found = None;
        for part in path.split('.') {
            let a = self.dataclasses.get(class)?.attributes.get(part)?;
            class = a.target();
            found = Some(a);
        }
        found
    }

    pub(crate) fn row(&self, dataclass: &str, raw: &Json, columns: &[String]) -> Row {
        let mut names: Vec<String> = columns.iter().filter(|c| !c.ends_with('*')).cloned().collect();
        if names.len() != columns.len() || columns.is_empty() {
            for n in raw.as_object().into_iter().flat_map(Map::keys) {
                if !n.starts_with("__") && n != "uri" && !names.contains(n) {
                    names.push(n.clone());
                }
            }
        }
        let columns = names.into_iter().map(|n| {
            let v = n.split('.').fold(raw.clone(), |v, part| step(&v, part));
            let v = self.value(self.attribute(dataclass, &n), v);
            (n, v)
        }).collect();
        Row { dataclass: dataclass.into(), key: text(&raw["__KEY"]), stamp: as_i64(&raw["__STAMP"]), columns }
    }

    fn value(&self, a: Option<&Attribute>, v: Json) -> Value {
        let (kind, ty) = a.map_or(("", ""), |a| (a.kind.as_str(), a.r#type.as_str()));
        match v {
            Json::Null => Value::Null,
            Json::Bool(b) => Value::Bool(b),
            Json::Number(n) if ty == "number" => n.as_f64().map_or(Value::Json(n.into()), Value::Float),
            Json::Number(n) => match n.as_i64() {
                Some(i) => Value::Int(i),
                None if n.is_f64() => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
                None => Value::Json(n.into()),
            },
            Json::String(s) if ty == "date" => Date::parse(&s).map_or(Value::Null, Value::Date),
            Json::String(s) => Value::Text(s),
            Json::Array(list) if !kind.is_empty() && ty != "object" => Value::List(list.into_iter().map(|v| self.value(a, v)).collect()),
            Json::Object(o) => {
                if let Some(d) = o.get("__deferred") {
                    match d.get("__KEY") {
                        Some(key) => Value::Ref { dataclass: ty.into(), key: text(key) },
                        None => Value::Deferred(text(&d["uri"])),
                    }
                } else if let Some(rows) = o.get("__ENTITIES") {
                    let class = a.map_or("", Attribute::target);
                    Value::Rows(list(rows).filter(|r| r.is_object()).map(|r| self.row(class, r, &[])).collect())
                } else if kind == "relatedEntity" {
                    Value::Row(Box::new(self.row(ty, &Json::Object(o), &[])))
                } else {
                    Value::Json(Json::Object(o))
                }
            }
            other => Value::Json(other),
        }
    }

    /// Check attribute names, and give dates their time-zone-free form.
    pub(crate) fn encode(&self, dataclass: &str, values: &Json) -> Result<Map<String, Json>> {
        let values = values.as_object().ok_or_else(|| Error::usage("values must be a JSON object"))?;
        values.iter().map(|(n, v)| {
            let a = self.dataclasses.get(dataclass).and_then(|d| d.attributes.get(n))
                .ok_or_else(|| Error::usage(format!("{dataclass} has no attribute {n:?}")))?;
            let date = if a.r#type == "date" { v.as_str().and_then(Date::parse) } else { None };
            Ok((n.clone(), date.map_or_else(|| v.clone(), |d| Json::String(d.wire()))))
        }).collect()
    }
}

/// Go into an object, or into every entity of a 1->N relation.
fn step(v: &Json, part: &str) -> Json {
    match v.get("__ENTITIES").unwrap_or(v) {
        Json::Array(items) => items.iter().filter(|e| e.is_object())
            .flat_map(|e| match e.get("__ENTITIES") {
                Some(inner) => list(inner).collect::<Vec<_>>(),
                None => vec![e],
            })
            .map(|e| e[part].clone()).collect(),
        other => other[part].clone(),
    }
}
