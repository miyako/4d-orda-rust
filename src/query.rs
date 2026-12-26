use crate::client::{Client, Request};
use crate::error::{Error, Result};
use crate::value::Row;
use crate::wire::{as_i64, attributes, bind, name, order_by, set_id};
use serde_json::{json, Value as Json};
use std::collections::VecDeque;

/// What to read. Only the filter uses 4D's query syntax.
///
/// ```
/// # use orda::{Query, json};
/// let q = Query::new("salary > :min").params(json!({"min": 20000}))
///     .columns(["lastName", "employer.name"]).order("lastName desc").limit(20);
/// ```
#[derive(Debug, Clone)]
pub struct Query {
    filter: String,
    params: Json,
    columns: Vec<String>,
    order: String,
    limit: Option<usize>,
    offset: usize,
    page: usize,
    timeout: u32,
}

impl Default for Query {
    fn default() -> Self {
        Query::new("")
    }
}

impl Query {
    /// An empty filter matches every entity.
    pub fn new(filter: impl Into<String>) -> Self {
        Query { filter: filter.into(), params: Json::Null, columns: vec![], order: String::new(), limit: None, offset: 0, page: 100, timeout: 600 }
    }
    /// An object for `:name` placeholders, or an array for `:1`, `:2`.
    pub fn params(mut self, params: Json) -> Self { self.params = params; self }
    /// Such as `lastName`, `employer.name` or `employer.*`. All storage attributes by default.
    pub fn columns<S: Into<String>>(mut self, columns: impl IntoIterator<Item = S>) -> Self {
        self.columns = columns.into_iter().map(Into::into).collect();
        self
    }
    /// Such as `lastName desc, ID`.
    pub fn order(mut self, order: impl Into<String>) -> Self { self.order = order.into(); self }
    pub fn limit(mut self, limit: usize) -> Self { self.limit = Some(limit); self }
    pub fn offset(mut self, offset: usize) -> Self { self.offset = offset; self }
    /// Entities per request; 100 by default.
    pub fn page(mut self, page: usize) -> Self { self.page = page.max(1); self }
    /// How many seconds the server keeps an unused result; 600 by default.
    pub fn timeout(mut self, seconds: u32) -> Self { self.timeout = seconds; self }

    fn filter_and_order(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        if !self.filter.is_empty() {
            out.push(bind(&self.filter, &self.params)?);
        } else if !self.params.is_null() {
            return Err(Error::usage("values were bound but there is no filter"));
        }
        out.extend(order_by(&self.order)?);
        Ok(out)
    }
}

/// A forward-only cursor, and an iterator of `Result<Row>`.
///
/// Pages after the first come from an entity set held by the server, so the result does not shift while it
/// is being read. It is released at the end, or when this is dropped.
pub struct Rows<'a> {
    client: &'a Client,
    dataclass: String,
    columns: Vec<String>,
    attrs: Option<String>,
    set: Option<String>,
    owned: bool,
    page: usize,
    next: usize,
    end: usize,
    count: usize,
    buffer: VecDeque<Json>,
}

impl<'a> Rows<'a> {
    pub(crate) fn open(client: &'a Client, dataclass: &str, q: &Query, from: Option<&str>) -> Result<Self> {
        let class = name(dataclass)?;
        let attrs = attributes(&q.columns)?;
        let (path, mut query) = match from {
            Some(id) => (format!("{class}/$entityset/{id}"), vec![]),
            None => {
                let mut query = q.filter_and_order()?;
                query.extend(["$method=entityset".into(), format!("$timeout={}", q.timeout)]);
                (class, query)
            }
        };
        let limit = q.limit.unwrap_or(usize::MAX);
        let size = q.page.min(limit).max(1);
        query.extend(attrs.clone());
        query.extend([format!("$skip={}", q.offset), format!("$top={size}")]);
        let body = client.request(Request::get(path, query))?;
        let count = as_i64(&body["__COUNT"]) as usize;
        let mut rows = Rows {
            client, dataclass: dataclass.into(), columns: q.columns.clone(), attrs, page: q.page,
            set: from.map(Into::into).or_else(|| set_id(&body)), owned: from.is_none(),
            next: q.offset, end: count.min(q.offset.saturating_add(limit)), count, buffer: VecDeque::new(),
        };
        rows.accept(body);
        if limit == 0 {
            rows.buffer.clear();
        }
        Ok(rows)
    }

    /// The number of matching entities, whatever the limit.
    pub fn count_all(&self) -> usize {
        self.count
    }

    fn accept(&mut self, mut body: Json) {
        let list = match body["__ENTITIES"].take() { Json::Array(list) => list, _ => vec![] };
        self.next = if list.is_empty() { self.end } else { self.next + list.len() };
        // Entities deleted since the set was built come back null.
        self.buffer.extend(list.into_iter().filter(|e| !e["__KEY"].is_null()));
        if self.next >= self.end {
            self.release();
        }
    }

    fn release(&mut self) {
        if let (Some(id), true) = (self.set.take(), self.owned) {
            if let Ok(class) = name(&self.dataclass) {
                self.client.release_set(&class, &id);
            }
        }
    }

    fn fetch(&mut self) -> Result<()> {
        let id = self.set.as_ref().ok_or_else(|| Error::usage("the server did not return an entity set; use limit and page"))?;
        let mut query: Vec<String> = self.attrs.iter().cloned().collect();
        query.extend([format!("$skip={}", self.next), format!("$top={}", self.page.min(self.end - self.next))]);
        let body = self.client.request(Request::get(format!("{}/$entityset/{id}", name(&self.dataclass)?), query))?;
        self.accept(body);
        Ok(())
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Row>;
    /// After an error the iterator ends.
    fn next(&mut self) -> Option<Result<Row>> {
        while self.buffer.is_empty() {
            if self.next >= self.end {
                return None;
            }
            if let Err(e) = self.fetch() {
                self.next = self.end;
                self.release();
                return Some(Err(e));
            }
        }
        let raw = self.buffer.pop_front()?;
        Some(self.client.catalog().map(|c| c.row(&self.dataclass, &raw, &self.columns)))
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// A result held on the server, to be read, narrowed, sorted and combined many times.
///
/// Every operation returns a new `Selection` and leaves this one as it was. Dropping one releases it.
pub struct Selection<'a> {
    client: &'a Client,
    dataclass: String,
    id: String,
    len: usize,
    timeout: u32,
}

impl<'a> Selection<'a> {
    pub(crate) fn open(client: &'a Client, dataclass: &str, q: &Query) -> Result<Self> {
        Self::create(client, dataclass, name(dataclass)?, q.timeout, q.filter_and_order()?)
    }

    fn create(client: &'a Client, dataclass: &str, path: String, timeout: u32, mut query: Vec<String>) -> Result<Self> {
        query.extend(["$method=entityset".into(), format!("$timeout={timeout}"), "$skip=0".into(), "$top=1".into()]);
        let body = client.request(Request::get(path, query))?;
        let id = set_id(&body).ok_or_else(|| Error::usage("the server did not return an entity set"))?;
        Ok(Selection { client, dataclass: dataclass.into(), id, len: as_i64(&body["__COUNT"]) as usize, timeout })
    }

    fn path(&self) -> Result<String> {
        Ok(format!("{}/$entityset/{}", name(&self.dataclass)?, self.id))
    }
    fn derive(&self, query: Vec<String>) -> Result<Selection<'a>> {
        Self::create(self.client, &self.dataclass, self.path()?, self.timeout, query)
    }
    fn with(&self, operator: &str, other: &Selection) -> Result<Vec<String>> {
        if !std::ptr::eq(self.client, other.client) || self.dataclass != other.dataclass {
            return Err(Error::usage(format!("both selections must come from this client and from {}", self.dataclass)));
        }
        Ok(vec![format!("$logicOperator={operator}"), format!("$otherCollection={}", other.id)])
    }

    /// The entity set's id on the server.
    pub fn id(&self) -> &str { &self.id }
    pub fn dataclass(&self) -> &str { &self.dataclass }
    /// Entities when the selection was made. Includes any deleted since; see [`Selection::clean`].
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }

    /// Keep the entities that also match.
    pub fn filter(&self, filter: &str, params: Json) -> Result<Selection<'a>> { self.derive(vec![bind(filter, &params)?]) }
    pub fn order_by(&self, order: &str) -> Result<Selection<'a>> { self.derive(order_by(order)?.into_iter().collect()) }
    /// Without the entities deleted since it was made.
    pub fn clean(&self) -> Result<Selection<'a>> { self.derive(vec!["$clean=true".into()]) }
    pub fn intersection(&self, other: &Selection) -> Result<Selection<'a>> { self.derive(self.with("AND", other)?) }
    pub fn union(&self, other: &Selection) -> Result<Selection<'a>> { self.derive(self.with("OR", other)?) }
    pub fn difference(&self, other: &Selection) -> Result<Selection<'a>> { self.derive(self.with("EXCEPT", other)?) }

    /// Whether both hold at least one common entity. Creates nothing on the server.
    pub fn intersects(&self, other: &Selection) -> Result<bool> {
        let out = self.client.request(Request::get(self.path()?, self.with("INTERSECT", other)?))?;
        Ok(out == true || out["result"] == true)
    }

    /// Read the entities in the selection's order. Only the query's columns, limit, offset and page are used.
    /// The selection must outlive the rows, because dropping it releases them on the server.
    pub fn rows<'s>(&'s self, query: &Query) -> Result<Rows<'s>> {
        Rows::open(self.client, &self.dataclass, query, Some(&self.id))
    }

    /// As an argument for `Client::call`.
    pub fn as_argument(&self) -> Json {
        json!({ "__DATASET": self.id, "__ENTITIES": true })
    }
}

impl Drop for Selection<'_> {
    fn drop(&mut self) {
        if let Ok(class) = name(&self.dataclass) {
            self.client.release_set(&class, &self.id);
        }
    }
}
