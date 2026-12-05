use logq::{Level, Query, Record};

fn record(level: Level, service: &str, message: &str, latency_ms: u64) -> Record {
    Record {
        level,
        service: service.to_string(),
        message: message.to_string(),
        latency_ms,
    }
}

#[test]
fn conjunction() {
    let query = Query::parse("level>=warn and service=api and latency>1.5s").unwrap();
    assert!(query.matches(&record(Level::Error, "api", "boom", 1501)));
    assert!(!query.matches(&record(Level::Error, "api", "boom", 1500)));
    assert!(!query.matches(&record(Level::Info, "api", "boom", 2000)));
}

#[test]
fn quoted_values() {
    let query = Query::parse(r#"message~"connection \"reset\"""#).unwrap();
    assert!(query.matches(&record(Level::Info, "db", "tcp connection \"reset\" by peer", 0)));
    assert!(!query.matches(&record(Level::Info, "db", "connection reset", 0)));
}

#[test]
fn errors_point_at_the_token() {
    assert_eq!(Query::parse("level>=warn and").unwrap_err().pos, 15);
    assert_eq!(Query::parse("level>=warn service=api").unwrap_err().pos, 12);
    assert_eq!(Query::parse("colour=red").unwrap_err().pos, 0);
    assert_eq!(Query::parse("service>api").unwrap_err().pos, 7);
}
