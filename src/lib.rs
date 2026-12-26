//! Query and update a 4D datastore over REST. PDO-style API, 4D query syntax, no SQL.
//! Unofficial; not affiliated with 4D.
//!
//! ```no_run
//! use orda::{json, Client, Options, Query};
//!
//! let db = Client::connect("https://host", Options::default()
//!     .credentials(json!({"name": "Henry", "password": "..."}))
//!     .session("4d-session"))?;
//! let q = Query::new("salary > :min").params(json!({"min": 20000})).order("lastName");
//! for row in db.query("Employee", &q)? {
//!     println!("{:?}", row?.text("lastName"));
//! }
//! # Ok::<(), orda::Error>(())
//! ```
#![forbid(unsafe_code)]

mod client;
mod error;
mod query;
mod session;
mod value;
mod wire;

pub use client::{Change, Client, On, Options, Plan};
pub use error::{Error, Kind, Result, ServerMessage};
pub use query::{Query, Rows, Selection};
pub use serde_json::json;
pub use value::{reference, Attribute, Catalog, Dataclass, Row, Value};
pub use wire::Date;
