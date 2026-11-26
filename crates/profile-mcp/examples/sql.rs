//! Run read-only SQL against a profile store and print the rows (debugging aid).
//! Usage: cargo run -p profile-mcp --example sql -- <store.duckdb> "<sql>" ["<sql>" …]
use duckdb::{AccessMode, Config, Connection};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("store path");
    let conn = Connection::open_with_flags(&path, Config::default().access_mode(AccessMode::ReadOnly).unwrap()).expect("open store");
    for sql in args {
        println!("== {sql}");
        let mut st = conn.prepare(&sql).expect("prepare");
        let mut rows = st.query([]).expect("query");
        let n = rows.as_ref().map(|s| s.column_count()).unwrap_or(0);
        let names: Vec<String> = (0..n).map(|i| rows.as_ref().unwrap().column_name(i).map(|s| s.to_string()).unwrap_or_default()).collect();
        println!("{}", names.join("\t"));
        while let Some(r) = rows.next().expect("row") {
            let vals: Vec<String> = (0..n)
                .map(|i| match r.get_ref(i).unwrap() {
                    duckdb::types::ValueRef::Null => "NULL".into(),
                    v => format!("{:?}", v.to_owned()).trim_start_matches(|c: char| c.is_alphabetic() || c == '(').trim_end_matches(')').to_string(),
                })
                .collect();
            println!("{}", vals.join("\t"));
        }
    }
}
