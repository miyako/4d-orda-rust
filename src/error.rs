use crate::wire::{as_i64, text};
use serde_json::Value as Json;

/// What went wrong. Match on [`Error::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// The call was wrong; nothing was sent.
    Usage,
    /// No usable response. A write may or may not have been applied.
    Network,
    /// 4D reported a failure that has no kind of its own.
    Server,
    /// 401: guest session, expired session, or missing privilege.
    Auth,
    /// 402: no free session or licence on the server.
    NoLicense,
    /// Someone else saved the entity first (optimistic lock).
    Stale,
    /// The entity is locked by another session or process.
    Locked,
}

/// One entry of 4D's `__ERROR` list.
#[derive(Debug, Clone)]
pub struct ServerMessage {
    pub message: String,
    pub component: String,
    pub code: i64,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    pub http_status: Option<u16>,
    /// Everything 4D said, most general cause last.
    pub errors: Vec<ServerMessage>,
    /// The decoded response, if there was one.
    pub payload: Option<Box<Json>>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn new(kind: Kind, message: impl Into<String>) -> Self {
        Error { kind, message: message.into(), http_status: None, errors: vec![], payload: None }
    }
    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self::new(Kind::Usage, message)
    }
    pub(crate) fn network(e: impl std::fmt::Display) -> Self {
        Self::new(Kind::Network, e.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} error: {}", self.kind, self.message)?;
        self.http_status.map_or(Ok(()), |s| write!(f, " (HTTP {s})"))
    }
}
impl std::error::Error for Error {}

/// Report a failure held in a response. An HTTP 200 can still carry `__ERROR`.
pub(crate) fn check(status: u16, body: &Json) -> Result<()> {
    let mut items: Vec<&Json> = match body {
        Json::Array(list) => list.iter().collect(),
        other => vec![other],
    };
    if let Some(list) = body.get("__ENTITIES").and_then(Json::as_array) {
        items.extend(list);
    }
    let http_kind = match status {
        401 => Kind::Auth,
        402 => Kind::NoLicense,
        _ => Kind::Server,
    };
    let fail = |kind, message: String, errors| {
        Err(Error { kind, message, http_status: Some(status), errors, payload: Some(Box::new(body.clone())) })
    };
    for item in items {
        let errors: Vec<ServerMessage> = item["__ERROR"].as_array().into_iter().flatten()
            .map(|e| ServerMessage { message: text(&e["message"]), component: text(&e["componentSignature"]), code: as_i64(&e["errCode"]) })
            .collect();
        let st = &item["__STATUS"];
        if errors.is_empty() && st["success"].as_bool().unwrap_or(st.get("status").is_none()) {
            continue;
        }
        let kind = match as_i64(&st["status"]) {
            2 => Kind::Stale,
            _ if errors.iter().any(|e| e.code == 1263) => Kind::Stale,
            3 => Kind::Locked,
            _ => http_kind,
        };
        let mut message = errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("; ");
        if message.is_empty() {
            message = st["statusText"].as_str().unwrap_or("4D error").into();
        }
        return fail(kind, message, errors);
    }
    if status != 200 {
        return fail(http_kind, "request refused".into(), vec![]);
    }
    Ok(())
}
