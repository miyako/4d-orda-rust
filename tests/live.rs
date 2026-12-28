//! Scenarios against the mock server, as a current and as an older 4D. Needs python3.
use orda::*;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::process::{Child, Command, Stdio};

struct Mock(Child, String);
impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Mock {
    fn start(flag: Option<&str>) -> Mock {
        let mut child = Command::new("python3").arg("tests/spec/mock4d.py").arg("0").args(flag).stdout(Stdio::piped()).spawn().unwrap();
        let line = first_line(&mut child);
        Mock(child, line[line.find("http").unwrap()..].trim().into())
    }
    fn control(&self, what: &str) -> serde_json::Value {
        let host = self.1.strip_prefix("http://").unwrap();
        let mut s = std::net::TcpStream::connect(host).unwrap();
        write!(s, "GET /mock/{what} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }
    fn sets(&self) -> i64 { self.control("state")["sets"].as_i64().unwrap() }
    fn seats(&self) -> i64 { self.control("state")["seats"].as_i64().unwrap() }
    fn open(&self) -> Client { Client::connect(&self.1, login("Henry", "123")).unwrap() }
}

fn first_line(child: &mut Child) -> String {
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    line
}
fn login(name: &str, password: &str) -> Options {
    Options::default().credentials(json!({"name": name, "password": password}))
}
fn live(f: impl Fn(&Mock, &Client)) {
    for flag in [None, Some("--legacy")] {
        let mock = Mock::start(flag);
        f(&mock, &mock.open());
    }
}
fn ids(rows: Rows) -> Vec<i64> {
    rows.map(|r| r.unwrap().int("ID").unwrap()).collect()
}
fn kind<T>(r: Result<T>) -> Kind {
    r.err().expect("should have failed").kind
}
fn all() -> Query { Query::default() }

#[test]
fn reading() {
    live(|mock, db| {
        let q = Query::new("salary > :min").params(json!({"min": 2000})).page(10).order("salary desc")
            .columns(["ID", "lastName", "employer.name", "hired"]);
        let mut rows = db.query("Employee", &q).unwrap();
        assert_eq!(rows.count_all(), 23);
        let first = rows.next().unwrap().unwrap();
        assert_eq!((first.int("ID"), first.text("lastName"), first.text("employer.name"), first.date("hired")),
                   (Some(25), Some("Smith"), Some("Globex"), Some(Date::new(2020, 2, 25))));
        assert_eq!(ids(rows), (3..25).rev().collect::<Vec<_>>());
        assert_eq!(mock.sets(), 0);
        assert_eq!(ids(db.query("Employee", &all().order("ID").limit(10).offset(3).page(4)).unwrap()), (4..14).collect::<Vec<_>>());
        assert_eq!(ids(db.query("Employee", &all().limit(0)).unwrap()), Vec::<i64>::new());
        db.query("Employee", &all().page(3)).unwrap().next();
        assert_eq!(mock.sets(), 0, "dropped early");

        for name in ["O'Reilly", "Quote\"d", "Élan", "Back\\"] {
            let row = db.query("Employee", &Query::new("lastName = :1").params(json!([name])).limit(1)).unwrap().next().unwrap().unwrap();
            assert_eq!(row.text("lastName"), Some(name));
        }
        let count = |f: &str, p| db.query("Employee", &Query::new(f).params(p)).unwrap().count_all();
        assert_eq!((count("email = :1", json!(["@"])), count("email === :1", json!(["@"]))), (25, 0));
        assert_eq!(ids(db.query("Employee", &Query::new("hired = :d").params(json!({"d": Date::new(2020, 2, 7)}))).unwrap()), [7]);

        let row = db.get("Employee", 1, &[]).unwrap();
        assert_eq!(row.get("employer"), Some(&Value::Ref { dataclass: "Company".into(), key: "2".into() }));
        assert_eq!(row.get("photo"), Some(&Value::Null));
        match db.get("Employee", 1, &["employer.*"]).unwrap().get("employer") {
            Some(Value::Row(r)) => assert_eq!(r.text("name"), Some("Globex")),
            other => panic!("{other:?}"),
        }
        match db.get("Company", 1, &["staff.lastName"]).unwrap().get("staff.lastName") {
            Some(Value::List(names)) => assert_eq!(names.len(), 12),
            other => panic!("{other:?}"),
        }
        match db.get("Company", 1, &["staff.hired"]).unwrap().get("staff.hired") {
            Some(Value::List(days)) => assert_eq!(days[0], Value::Date(Date::new(2020, 2, 2))),
            other => panic!("{other:?}"),
        }
        assert!(matches!(db.get("Company", 1, &[]).unwrap().get("staff"), Some(Value::Deferred(_))));

        assert_eq!(db.compute("Employee", "salary", "sum", "salary <= :1", json!([3000])).unwrap(), 6000);
        assert_eq!(db.distinct("Company", "name", "", json!(null), None).unwrap(), ["Acme", "Globex"]);
        assert_eq!(db.explain("Employee", "salary > :1", json!([1000])).unwrap().path["steps"][0]["recordsfounds"], 24);
        assert_eq!(kind(db.query("Employee", &Query::new("nope = 1"))), Kind::Server);
        assert_eq!(kind(db.query("Emp/loyee", &all())), Kind::Usage);
        assert_eq!(kind(db.query("Employee", &all().params(json!([1])))), Kind::Usage);
    });
}

#[test]
fn writing() {
    live(|mock, db| {
        let row = db.insert("Employee", json!({"lastName": "New", "hired": Date::new(2026, 12, 26), "employer": reference("1")})).unwrap();
        assert_eq!(row.date("hired"), Some(Date::new(2026, 12, 26)));
        assert_eq!(row.get("employer"), Some(&Value::Ref { dataclass: "Company".into(), key: "1".into() }));
        let newer = db.update(&row, json!({"lastName": "Newer"})).unwrap();
        assert_eq!(kind(db.update(&row, json!({"lastName": "Lost"}))), Kind::Stale);
        db.delete(&newer).unwrap();
        assert_eq!(kind(db.insert("Employee", json!({"nope": 1}))), Kind::Usage);

        let one = db.get("Employee", 1, &[]).unwrap();
        let failed = db.save_many("Employee", &[Change::Update(&one, json!({"salary": 9})), Change::Update(&newer, json!({"salary": 9}))], true);
        assert_eq!(kind(failed), Kind::Server);
        assert_eq!(db.get("Employee", 1, &[]).unwrap().float("salary"), Some(1000.0));
        let saved = db.save_many("Employee", &[Change::Update(&one, json!({"salary": 1000})), Change::Insert(json!({"lastName": "Extra"}))], true);
        assert_eq!(saved.unwrap().len(), 2);
        let one = db.update(&db.get("Employee", 1, &[]).unwrap(), json!({"badge": i64::MAX})).unwrap();
        assert_eq!(one.int("badge"), Some(i64::MAX));
        assert_eq!(db.query("Employee", &Query::new("badge = :1").params(json!([9007199254740995i64]))).unwrap().count_all(), 1);
        db.delete_where("Employee", "salary > :1", json!([20000])).unwrap();
        assert_eq!(db.query("Employee", &all()).unwrap().count_all(), 21);
        assert_eq!(kind(db.delete_where("Employee", " ", json!(null))), Kind::Usage);

        assert_eq!(db.call(On::Dataclass("Employee"), "headcount", json!([])).unwrap(), 21);
        assert_eq!(db.call(On::Entity(&one), "describe", json!([])).unwrap(), "Employee 1");
        assert_eq!(db.call(On::Datastore, "echo", json!([one.as_argument()])).unwrap(), json!([one.as_argument()]));

        let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let mut source = Cursor::new([b"skip", &data[..]].concat());
        source.seek(SeekFrom::Start(4)).unwrap();
        mock.control("expire"); // the first upload is refused, and must be sent again whole
        let photo = db.upload(&mut source, true).unwrap();
        let one = db.update(&one, json!({"photo": photo})).unwrap();
        let Some(Value::Deferred(uri)) = one.get("photo") else { panic!("{one:?}") };
        let mut got = vec![];
        db.download(uri, &mut got).unwrap();
        assert!(got == data);
        assert_eq!(kind(db.download("/rest/Employee(999)/photo", &mut got)), Kind::Server);
        assert_eq!(got.len(), data.len(), "no error page in the file");
    });
}

#[test]
fn selections() {
    live(|mock, db| {
        let read = |s: &Selection| ids(s.rows(&all().columns(["ID"]).page(4)).unwrap());
        let rich = db.select("Employee", &Query::new("salary > :1").params(json!([15000])).order("ID")).unwrap();
        let acme = db.select("Employee", &Query::new("employer.name === :1").params(json!(["Acme"]))).unwrap();
        for _ in 0..2 {
            assert_eq!(read(&rich), (16..26).collect::<Vec<_>>());
        }
        assert_eq!(read(&rich.intersection(&acme).unwrap()), [16, 18, 20, 22, 24]);
        assert_eq!(read(&rich.difference(&acme).unwrap()), [17, 19, 21, 23, 25]);
        assert_eq!(rich.union(&acme).unwrap().len(), 17);
        assert!(rich.intersects(&acme).unwrap());
        assert!(!rich.intersects(&db.select("Employee", &Query::new("salary < 3000")).unwrap()).unwrap());
        assert_eq!(ids(rich.order_by("ID desc").unwrap().rows(&all().limit(3).offset(2).page(2)).unwrap()), [23, 22, 21]);
        assert_eq!(read(&rich.filter("ID <= :max", json!({"max": 17})).unwrap()), [16, 17]);
        assert_eq!(db.call(On::Selection(&rich), "headcount", json!([])).unwrap(), 10);
        db.delete(&db.get("Employee", 20, &[]).unwrap()).unwrap();
        assert_eq!((rich.len(), read(&rich).len(), rich.clean().unwrap().len()), (10, 9, 9));
        assert_eq!(kind(acme.union(&db.select("Company", &all()).unwrap())), Kind::Usage);
        assert_eq!(mock.sets(), 2, "only rich and acme are still held");
    });
}

#[test]
fn sessions() {
    let dir = std::env::temp_dir().join(format!("orda-rust-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    live(|mock, db| {
        let saved = || std::fs::read_dir(&dir).unwrap().filter(|f| f.as_ref().unwrap().file_name().len() == 34).count();
        let with = |name, password| Client::connect(&mock.1, login(name, password).session(dir.join("s"))).unwrap();
        with("Henry", "123").catalog().unwrap();
        assert_eq!(saved(), 0, "a guest read is not a login");
        for _ in 0..5 {
            with("Henry", "123").get("Employee", 1, &[]).unwrap();
        }
        assert_eq!((saved(), mock.seats()), (1, 2));
        assert_eq!(kind(with("Henry", "wrong").get("Employee", 1, &[])), Kind::Auth);
        assert_eq!(saved(), 1, "a failed login leaves nothing behind");
        assert_eq!(kind(with("Alice", "123").get("Employee", 1, &[])), Kind::NoLicense);

        let row = db.get("Employee", 1, &[]).unwrap();
        db.lock(&row).unwrap();
        assert_eq!(kind(with("Henry", "123").update(&row, json!({"salary": 5}))), Kind::Locked);
        mock.control("expire");
        assert_eq!(kind(db.get("Employee", 1, &[])), Kind::Auth, "lost locks are reported");

        for shared in [true, false] {
            mock.control("reset");
            let one = mock.open();
            let many: Vec<Client> = (0..12).map(|_| with("Henry", "123")).collect();
            mock.control("expire");
            std::thread::scope(|s| {
                for c in &many {
                    let c = if shared { c } else { &one };
                    s.spawn(move || c.get("Employee", 1, &[]).unwrap());
                }
            });
            assert_eq!(mock.seats(), 1, "one login for all threads");
        }
        mock.control("reset");
        let last = with("Henry", "123");
        last.get("Employee", 1, &[]).unwrap();
        last.logout().unwrap();
        assert_eq!(saved(), 0);
        assert_eq!(Client::connect(&mock.1, login("x", "no")).unwrap().login_result(), "Wrong password");
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The server drops a kept-alive connection without answering: a write must be sent once, and reported.
#[test]
fn lost_writes() {
    let mut child = Command::new("python3").arg("tests/spec/drop.py").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let url = format!("http://127.0.0.1:{}", first_line(&mut child).trim());
    let mut server = Mock(child, url);
    let writes: [fn(Client) -> Result<()>; 3] = [
        |db| db.call(On::Datastore, "write", json!([1])).map(drop),
        |db| db.logout(),
        |db| db.upload(Cursor::new(b"data"), false).map(drop),
    ];
    for write in writes {
        let db = Client::connect(&server.1, Options::default()).unwrap();
        db.catalog().unwrap(); // leaves a connection open
        assert_eq!(kind(write(db)), Kind::Network);
    }
    server.0.kill().unwrap();
    let mut log = String::new();
    server.0.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    assert_eq!(log.matches("POST ").count(), writes.len());
}

#[test]
fn network_failure() {
    assert_eq!(kind(Client::connect("http://127.0.0.1:1", login("a", "b"))), Kind::Network);
    assert_eq!(kind(Client::connect("http://user:pass@host", Options::default())), Kind::Usage);
}
