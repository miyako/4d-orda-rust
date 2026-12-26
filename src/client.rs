use crate::error::{check, Error, Kind, Result};
use crate::query::{Query, Rows, Selection};
use crate::session::{Cookies, SessionFile};
use crate::value::{Catalog, Row};
use crate::wire::{attribute_path, attributes, bind, entity_path, name};
use serde_json::{json, Value as Json};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How to connect. Start from `Options::default()`, which does not log in.
#[derive(Clone)]
pub struct Options {
    login: String,
    credentials: Json,
    session: Option<PathBuf>,
    timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options { login: "authentify".into(), credentials: Json::Null, session: None, timeout: Duration::from_secs(30) }
    }
}

impl Options {
    /// The argument given to the login function.
    pub fn credentials(mut self, credentials: Json) -> Self {
        self.credentials = credentials;
        self
    }
    /// The exposed datastore function that logs in; `authentify` by default. `directory` uses the deprecated
    /// `$directory/login`, with `username` and `password` in the credentials.
    pub fn login(mut self, function: &str) -> Self {
        self.login = function.into();
        self
    }
    /// Share one 4D session between processes. Each server and login gets its own file beside `path`.
    /// Login then happens at the first request that needs it, and only if no usable session is stored.
    pub fn session(mut self, path: impl Into<PathBuf>) -> Self {
        self.session = Some(path.into());
        self
    }
    /// For a whole request. 30 seconds by default.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Default)]
struct State {
    cookies: Cookies,
    saved: Cookies,
    locks: HashSet<(String, String)>,
    catalog: Option<Arc<Catalog>>,
    old_release: bool,
    login_result: Json,
}

/// One 4D session. Blocking; can be shared between threads.
pub struct Client {
    base: String,
    options: Options,
    agent: ureq::Agent,
    store: Option<SessionFile>,
    renewing: Mutex<()>, // held while logging in
    state: Mutex<State>,
}

pub(crate) trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

pub(crate) enum Body<'a> {
    Empty,
    Json(Json),
    File(&'a mut dyn ReadSeek),
}

pub(crate) struct Request<'a> {
    pub post: bool,
    pub path: String,
    pub query: Vec<String>,
    pub body: Body<'a>,
    pub sink: Option<&'a mut dyn Write>,
    /// Log in on a 401, and save a session that has proved to work.
    pub renew: bool,
    pub headers: Vec<(&'static str, String)>,
}

impl Request<'_> {
    pub fn get(path: impl Into<String>, query: Vec<String>) -> Self {
        Request { post: false, path: path.into(), query, body: Body::Empty, sink: None, renew: true, headers: vec![] }
    }
    pub fn post(path: impl Into<String>, query: Vec<String>, body: Json) -> Self {
        let body = if body.is_null() { Body::Empty } else { Body::Json(body) };
        Request { post: true, body, ..Request::get(path, query) }
    }
}

/// One item of [`Client::save_many`].
pub enum Change<'a> {
    Insert(Json),
    Update(&'a Row, Json),
}

/// What an exposed function is called on.
pub enum On<'a> {
    Datastore,
    /// A dataclass, or the selection of all its entities.
    Dataclass(&'a str),
    Singleton(&'a str),
    Entity(&'a Row),
    Selection(&'a Selection<'a>),
}

/// What [`Client::explain`] returns.
pub struct Plan {
    pub plan: Json,
    /// As executed, with times and counts.
    pub path: Json,
}

impl Client {
    /// Connect to a 4D web server such as `https://host:443`.
    pub fn connect(url: &str, options: Options) -> Result<Client> {
        let host = url.strip_prefix("https://").or(url.strip_prefix("http://")).unwrap_or("");
        if host.is_empty() || host.contains(['@', '?', '#']) {
            return Err(Error::usage("the URL must look like https://host:port, without credentials in it"));
        }
        let base = format!("{}/rest/", url.trim_end_matches('/'));
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false).max_redirects(0).max_redirects_will_error(false)
            .timeout_global(Some(options.timeout)).build().into();
        let store = match &options.session {
            Some(path) => Some(SessionFile::open(path, &json!([base, options.login, sorted(&options.credentials)]).to_string())?),
            None => None,
        };
        let saved = store.as_ref().map(SessionFile::load).unwrap_or_default();
        let state = Mutex::new(State { cookies: saved.clone(), saved, ..State::default() });
        let client = Client { base, options, agent, store, renewing: Mutex::new(()), state };
        if client.store.is_none() && !client.options.credentials.is_null() {
            client.log_in()?;
        }
        Ok(client)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What the login function returned, or null if a stored session was used. 4D has no standard "wrong
    /// password" reply, so check it yourself or expect `Kind::Auth` from the first read.
    pub fn login_result(&self) -> Json {
        self.state().login_result.clone()
    }

    // ---- transport

    fn send(&self, r: &mut Request) -> Result<(u16, Json)> {
        let mut url = format!("{}{}", self.base, r.path);
        if !r.query.is_empty() {
            url += "?";
            url += &r.query.join("&");
        }
        let sent = self.state().cookies.clone();
        let cookie = sent.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
        let mut headers = std::mem::take(&mut r.headers);
        if !cookie.is_empty() {
            headers.push(("Cookie", cookie));
        }
        let call = |r: &mut Request| -> std::result::Result<_, ureq::Error> {
            if !r.post {
                return headers.iter().fold(self.agent.get(&url), |q, (k, v)| q.header(*k, v)).call();
            }
            let q = headers.iter().fold(self.agent.post(&url), |q, (k, v)| q.header(*k, v));
            match &mut r.body {
                Body::Empty => q.send_empty(),
                Body::Json(v) => q.header("Content-Type", "application/json").send(v.to_string()),
                Body::File(f) => {
                    let start = f.stream_position()?;
                    let size = f.seek(SeekFrom::End(0))? - start;
                    f.seek(SeekFrom::Start(start))?;
                    q.header("Content-Type", "application/octet-stream").header("Content-Length", size.to_string())
                        .send(ureq::SendBody::from_reader(f))
                }
            }
        };
        // A kept-alive socket may have been dropped. Only a read is safe to repeat.
        let mut result = call(r);
        if !r.post && matches!(result, Err(ureq::Error::Io(_))) {
            result = call(r);
        }
        headers.retain(|(k, _)| *k != "Cookie");
        r.headers = headers;
        let mut response = result.map_err(Error::network)?;
        let status = response.status().as_u16();
        {
            let mut st = self.state();
            if st.cookies == sent { // else another thread has logged in meanwhile, and this is a late guest cookie
                for h in response.headers().get_all("set-cookie") {
                    if let Some((k, v)) = h.to_str().ok().and_then(|h| h.split(';').next()?.split_once('=')) {
                        st.cookies.insert(k.trim().into(), v.trim().into());
                    }
                }
            }
        }
        let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
        if let (Some(sink), 200) = (r.sink.as_deref_mut(), status) {
            std::io::copy(&mut reader, sink).map_err(Error::network)?;
            return Ok((status, Json::Null));
        }
        let mut data = Vec::new();
        reader.read_to_end(&mut data).map_err(Error::network)?;
        if data.trim_ascii().is_empty() {
            return Ok((status, json!({})));
        }
        let body = serde_json::from_slice(&data).unwrap_or_else(|_| String::from_utf8_lossy(&data).into());
        Ok((status, body))
    }

    pub(crate) fn request(&self, mut r: Request) -> Result<Json> {
        let start = match &mut r.body {
            Body::File(f) => Some(f.stream_position().map_err(|e| Error::usage(e.to_string()))?),
            _ => None,
        };
        let mut used = Cookies::new();
        let mut attempt = |used: &mut Cookies| -> Result<(u16, Json)> {
            if let (Body::File(f), Some(start)) = (&mut r.body, start) {
                f.seek(SeekFrom::Start(start)).map_err(|e| Error::usage(format!("cannot rewind the upload: {e}")))?;
            }
            *used = self.state().cookies.clone();
            let (status, out) = self.send(&mut r)?;
            // Save a session only after a request that a guest could not have made. A 401 hands out a guest
            // cookie, and $catalog answers guests too; neither proves that the login worked.
            if let (Some(store), 200, true) = (&self.store, status, r.renew && !r.path.starts_with("$catalog/$")) {
                let mut st = self.state();
                if st.cookies != st.saved {
                    st.saved = st.cookies.clone();
                    store.save(&st.saved);
                }
            }
            Ok((status, out))
        };
        let (mut status, mut out) = attempt(&mut used)?;
        let renew = status == 401 && !self.options.credentials.is_null();
        if renew && self.wants_renewal(&out)? {
            // one login at a time, in this process and in others
            let _thread = self.renewing.lock().unwrap_or_else(|e| e.into_inner());
            let _process = self.store.as_ref().map(SessionFile::lock).transpose()?;
            let changed = {
                let mut st = self.state();
                let shared = self.store.as_ref().map(SessionFile::load).unwrap_or_default();
                if !shared.is_empty() {
                    (st.cookies, st.saved) = (shared.clone(), shared);
                }
                st.cookies != used
            };
            if changed { // someone has just opened a session: try it before opening another
                (status, out) = attempt(&mut used)?;
            }
            if status == 401 {
                self.log_in()?;
                self.state().saved.clear();
                (status, out) = attempt(&mut used)?;
            }
        }
        check(status, &out)?;
        Ok(out)
    }

    /// Lost locks are reported, not papered over with a new session.
    fn wants_renewal(&self, out: &Json) -> Result<bool> {
        let mut st = self.state();
        if st.locks.is_empty() {
            return Ok(true);
        }
        st.locks.clear();
        Err(Error {
            http_status: Some(401), payload: Some(Box::new(out.clone())),
            ..Error::new(Kind::Auth, "the 4D session ended and its record locks are gone")
        })
    }

    fn log_in(&self) -> Result<()> {
        let Options { login, credentials, .. } = &self.options;
        let mut r;
        if login == "directory" {
            r = Request::post("$directory/login", vec![], Json::Null);
            for (header, field) in [("username-4D", "username"), ("password-4D", "password")] {
                r.headers.push((header, credentials[field].as_str().unwrap_or("").into()));
            }
        } else {
            r = Request::post(format!("$catalog/{}", name(login)?), vec![], json!([credentials]));
        }
        let (status, out) = self.send(&mut r)?;
        check(status, &out)?;
        self.state().login_result = unwrap_result(out);
        Ok(())
    }

    /// End the server session. Undocumented: it is the request 4D's own web client sends.
    /// Dropping a `Client` leaves the session open, for reuse, until it times out.
    pub fn logout(self) -> Result<()> {
        let (status, out) = self.send(&mut Request::post("$infos", vec![], Json::Null))?;
        if let Some(store) = &self.store {
            let _ = std::fs::remove_file(&store.path);
        }
        check(status, &out)
    }

    // ---- schema

    /// The exposed dataclasses. Read once.
    pub fn catalog(&self) -> Result<Arc<Catalog>> {
        if let Some(c) = &self.state().catalog {
            return Ok(c.clone());
        }
        let c = Arc::new(Catalog::new(&self.request(Request::get("$catalog/$all", vec![]))?));
        self.state().catalog = Some(c.clone());
        Ok(c)
    }

    fn entity(&self, dataclass: &str, key: &str) -> Result<String> {
        Ok(entity_path(&name(dataclass)?, key, self.catalog()?.bracket))
    }

    fn row(&self, dataclass: &str, raw: &Json, columns: &[String]) -> Result<Row> {
        Ok(self.catalog()?.row(dataclass, raw, columns))
    }

    // ---- reading

    /// Run a filter and iterate over the result.
    pub fn query(&self, dataclass: &str, query: &Query) -> Result<Rows<'_>> {
        Rows::open(self, dataclass, query, None)
    }

    /// Keep a result on the server, to use more than once.
    /// The query's columns, limit, offset and page are not used.
    pub fn select(&self, dataclass: &str, query: &Query) -> Result<Selection<'_>> {
        Selection::open(self, dataclass, query)
    }

    /// Read one entity by primary key. Without `columns`, all storage attributes.
    pub fn get(&self, dataclass: &str, key: impl std::fmt::Display, columns: &[&str]) -> Result<Row> {
        let columns: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
        let query = attributes(&columns)?.into_iter().collect();
        let out = self.request(Request::get(self.entity(dataclass, &key.to_string())?, query))?;
        self.row(dataclass, &out, &columns)
    }

    /// `sum`, `average`, `min`, `max` or `count` of one attribute. `filter` may be empty.
    pub fn compute(&self, dataclass: &str, attribute: &str, function: &str, filter: &str, params: Json) -> Result<Json> {
        if !["sum", "average", "min", "max", "count"].contains(&function) {
            return Err(Error::usage(format!("unknown function {function:?}")));
        }
        let mut query = vec![format!("$compute={function}")];
        query.extend(optional_bind(filter, &params)?);
        self.request(Request::get(format!("{}/{}", name(dataclass)?, attribute_path(attribute)?), query))
    }

    /// The different values of one attribute. Without `limit`, 4D's default applies.
    pub fn distinct(&self, dataclass: &str, attribute: &str, filter: &str, params: Json, limit: Option<usize>) -> Result<Vec<Json>> {
        let mut query = vec!["$distinct=true".to_string()];
        query.extend(optional_bind(filter, &params)?);
        query.extend(limit.map(|n| format!("$top={n}")));
        match self.request(Request::get(format!("{}/{}", name(dataclass)?, attribute_path(attribute)?), query))? {
            Json::Array(list) => Ok(list),
            other => Ok(vec![other]),
        }
    }

    /// Run a filter and return its plan.
    pub fn explain(&self, dataclass: &str, filter: &str, params: Json) -> Result<Plan> {
        let query = vec![bind(filter, &params)?, "$queryplan=true".into(), "$querypath=true".into(), "$top=1".into()];
        let mut out = self.request(Request::get(name(dataclass)?, query))?;
        Ok(Plan { plan: out["__queryPlan"].take(), path: out["__queryPath"].take() })
    }

    // ---- writing

    fn save(&self, dataclass: &str, body: Json, atomic: bool) -> Result<Json> {
        let mut query = vec!["$method=update".to_string()];
        if atomic {
            query.push("$atomic=true".into());
        }
        self.request(Request::post(name(dataclass)?, query, body))
    }

    fn change(&self, dataclass: &str, c: &Change) -> Result<Json> {
        let catalog = self.catalog()?;
        Ok(match c {
            Change::Insert(values) => catalog.encode(dataclass, values)?.into(),
            Change::Update(row, values) => {
                if row.key.is_empty() || row.dataclass != dataclass {
                    return Err(Error::usage(format!("the row to update must have been read from {dataclass}")));
                }
                let mut item = catalog.encode(dataclass, values)?;
                item.insert("__KEY".into(), row.key.clone().into());
                item.insert("__STAMP".into(), row.stamp.into());
                item.into()
            }
        })
    }

    /// Create an entity and return it as saved. Set a relation with [`crate::reference`].
    pub fn insert(&self, dataclass: &str, values: Json) -> Result<Row> {
        let out = self.save(dataclass, self.change(dataclass, &Change::Insert(values))?, false)?;
        self.row(dataclass, &out, &[])
    }

    /// Save changes to a row read earlier. `Kind::Stale` if someone changed it since.
    pub fn update(&self, row: &Row, values: Json) -> Result<Row> {
        let out = self.save(&row.dataclass, self.change(&row.dataclass, &Change::Update(row, values))?, false)?;
        self.row(&row.dataclass, &out, &[])
    }

    /// Insert and update entities of one dataclass in one request. If `atomic`, all or none are saved.
    /// Otherwise an error does not mean that nothing was saved; look at its payload.
    pub fn save_many(&self, dataclass: &str, changes: &[Change], atomic: bool) -> Result<Vec<Row>> {
        if changes.is_empty() {
            return Ok(vec![]);
        }
        let body = changes.iter().map(|c| self.change(dataclass, c)).collect::<Result<Vec<_>>>()?;
        let out = self.save(dataclass, body.into(), atomic)?;
        let one = [out.clone()];
        let items = out.as_array().or(out["__ENTITIES"].as_array()).map_or(&one[..], |v| v);
        items.iter().map(|i| self.row(dataclass, i, &[])).collect()
    }

    pub fn delete(&self, row: &Row) -> Result<()> {
        let path = self.entity(&row.dataclass, &row.key)?;
        self.request(Request::post(path, vec!["$method=delete".into()], Json::Null)).map(drop)
    }

    /// Delete every entity that matches. The filter must not be empty.
    pub fn delete_where(&self, dataclass: &str, filter: &str, params: Json) -> Result<()> {
        if filter.trim().is_empty() {
            return Err(Error::usage("delete_where needs a filter"));
        }
        let query = vec![bind(filter, &params)?, "$method=delete".into()];
        self.request(Request::post(name(dataclass)?, query, Json::Null)).map(drop)
    }

    /// Lock an entity for other sessions and 4D processes until `unlock` or the end of the session.
    pub fn lock(&self, row: &Row) -> Result<()> {
        self.request(Request::get(self.entity(&row.dataclass, &row.key)?, vec!["$lock=true".into()]))?;
        self.state().locks.insert((row.dataclass.clone(), row.key.clone()));
        Ok(())
    }

    pub fn unlock(&self, row: &Row) -> Result<()> {
        self.request(Request::get(self.entity(&row.dataclass, &row.key)?, vec!["$lock=false".into()]))?;
        self.state().locks.remove(&(row.dataclass.clone(), row.key.clone()));
        Ok(())
    }

    /// Stream a file, from its current position to the end. The result can be saved into an image or BLOB
    /// attribute. For bytes in memory, pass `std::io::Cursor::new(bytes)`.
    pub fn upload(&self, mut data: impl Read + Seek, image: bool) -> Result<Json> {
        let query = vec![if image { "$rawPict=true" } else { "$binary=true" }.to_string()];
        let out = self.request(Request { body: Body::File(&mut data), ..Request::post("$upload", query, Json::Null) })?;
        Ok(json!({ "ID": out["ID"] }))
    }

    /// Stream an image or BLOB, given the URI in `Value::Deferred`. Nothing is written if 4D reports an error.
    pub fn download(&self, uri: &str, mut to: impl Write) -> Result<()> {
        let (_, path) = uri.split_once("/rest/").ok_or_else(|| Error::usage(format!("unexpected URI {uri:?}")))?;
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query = if query.is_empty() { vec![] } else { vec![query.to_string()] };
        self.request(Request { sink: Some(&mut to), ..Request::get(path, query) }).map(drop)
    }

    // ---- server functions

    /// Run an exposed 4D function. `args` is a JSON array; see [`Row::as_argument`] and [`Selection::as_argument`].
    pub fn call(&self, on: On, function: &str, args: Json) -> Result<Json> {
        if !args.is_array() {
            return Err(Error::usage("args must be a JSON array"));
        }
        let f = name(function)?;
        let path = match on {
            On::Datastore => format!("$catalog/{f}"),
            On::Dataclass(class) => format!("{}/{f}", name(class)?),
            On::Singleton(class) => format!("$singleton/{}/{f}", name(class)?),
            On::Entity(row) => format!("{}/{f}", self.entity(&row.dataclass, &row.key)?),
            On::Selection(s) => format!("{}/{f}/$entityset/{}", name(s.dataclass())?, s.id()),
        };
        self.request(Request::post(path, vec![], args)).map(unwrap_result)
    }

    /// Turn an entity returned by [`Client::call`] into a `Row`.
    pub fn to_row(&self, entity: &Json) -> Result<Row> {
        let class = entity["__DATACLASS"].as_str().or(entity["__entityModel"].as_str())
            .filter(|_| entity.get("__KEY").is_some()).ok_or_else(|| Error::usage("this is not an entity"))?;
        self.row(class, entity, &[])
    }

    /// Cleanup only: a set that is not released expires by itself.
    pub(crate) fn release_set(&self, class: &str, id: &str) {
        let quiet = |r: Request| self.request(Request { renew: false, ..r });
        if !self.state().old_release {
            match quiet(Request::post(format!("{class}/$entityset/$release"), vec![], json!([id]))) {
                Err(e) if e.http_status.is_some() && e.kind != Kind::Auth => self.state().old_release = true, // added in 4D 21 R4
                _ => return,
            }
        }
        let _ = quiet(Request::get(format!("{class}/$entityset/{id}"), vec!["$method=release".into()]));
    }
}

impl Row {
    /// As an argument for `Client::call`.
    pub fn as_argument(&self) -> Json {
        json!({ "__DATACLASS": self.dataclass, "__ENTITY": true, "__KEY": self.key })
    }
}

fn unwrap_result(mut out: Json) -> Json {
    match out.as_object() {
        Some(o) if o.len() == 1 && o.contains_key("result") => out["result"].take(),
        _ => out,
    }
}

fn optional_bind(filter: &str, params: &Json) -> Result<Option<String>> {
    match (filter.is_empty(), params.is_null()) {
        (false, _) => bind(filter, params).map(Some),
        (true, true) => Ok(None),
        (true, false) => Err(Error::usage("values were bound but there is no filter")),
    }
}

/// The same credentials must give the same session, whatever the order of their fields.
fn sorted(v: &Json) -> Json {
    match v {
        Json::Object(o) => {
            let mut keys: Vec<_> = o.keys().collect();
            keys.sort();
            keys.into_iter().map(|k| (k.clone(), sorted(&o[k]))).collect()
        }
        Json::Array(list) => list.iter().map(sorted).collect(),
        other => other.clone(),
    }
}
