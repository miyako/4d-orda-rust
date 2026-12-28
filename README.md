# ORDA for Rust

Query and update a 4D datastore from Rust, over REST. PDO-style API, 4D query syntax, no SQL.
**Unofficial; not affiliated with 4D.** Prototype: not yet verified against a real 4D server.

Rust 1.89 or later. Blocking; a `Client` can be shared between threads. In async code, call it from
`spawn_blocking`. Uses `ureq`, `serde_json`, `pbkdf2`, `sha2` and `getrandom`. The package is called `orda`; check
that the name is free on crates.io, and remove `publish = false`, before publishing.

```rust
use orda::{json, Client, Kind, Options, Query};

let db = Client::connect("https://host", Options::default()
    .credentials(json!({"name": "Henry", "password": "..."}))
    .session("4d-session"))?;
let q = Query::new("salary > :min AND employer.name === :co").params(json!({"min": 20000, "co": "Acme"}))
    .columns(["ID", "lastName", "employer.name"]).order("lastName");
for row in db.query("Employee", &q)? {
    println!("{:?}", row?.text("lastName"));
}

let row = db.get("Employee", 42, &[])?;
match db.update(&row, json!({"salary": 52000})) {
    Err(e) if e.kind == Kind::Stale => { /* someone saved it first */ }
    other => { other?; }
}

let rich = db.select("Employee", &Query::new("salary > 20000"))?;   // kept on the server until dropped
let both = rich.intersection(&paris)?;     // also union, difference, filter, order_by, intersects
```

- `Options::timeout` covers a whole request, 30 seconds by default. Raise it for large files.
- In 4D: enable *Expose as REST server*, use force login, and write an exposed `authentify()` that calls
  `Session.setPrivileges()`. Without force login, every exposed table is open to anyone.
- `=` treats `@` as a wildcard, even in bound values. Use `===` for exact matches.
- 4D has no standard "wrong password" reply. Check the login result, or expect an authentication error from the first
  read.
- In services, pass a saved session, so that workers share one 4D session and licence. Each server and login gets its
  own file beside the path you give. Keep that folder private: the files are logins. With a saved session, login
  happens at the first request that needs it, not when connecting.
- The protocol rules, limits and open questions are in [`4d-orda-spec`](https://github.com/miyako/4d-orda-spec).

## Tests

    cargo test        # also needs python3, for the mock server

`tests/spec/` is a copy of `conformance/` from [`4d-orda-spec`](https://github.com/miyako/4d-orda-spec).
