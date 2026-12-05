use logq::{Level, Query, Record};

fn record(level: Level, service: &str, message: &str, latency_ms: u64) -> Record {
    Record {
        level,
        service: service.to_string(),
        message: message.to_string(),
        latency_ms,
    }
}

fn sample() -> Vec<Record> {
    let levels = [Level::Trace, Level::Debug, Level::Info, Level::Warn, Level::Error];
    let services = ["api", "db", "or", "healthcheck"];
    let messages = ["timeout reached", "ok", "not found", "and then"];
    let latencies = [0, 250, 1500, 2001];
    let mut records = Vec::new();
    for (i, level) in levels.iter().enumerate() {
        for (j, service) in services.iter().enumerate() {
            for (k, latency) in latencies.iter().enumerate() {
                let message = messages[(i + j + k) % messages.len()];
                records.push(record(*level, service, message, *latency));
            }
        }
    }
    records
}

fn check(query: &str, expected: impl Fn(&Record) -> bool) {
    let parsed = Query::parse(query).unwrap_or_else(|e| panic!("{query:?}: {e}"));
    for r in sample() {
        assert_eq!(parsed.matches(&r), expected(&r), "{query:?} on {r:?}");
    }
}

fn error_pos(query: &str) -> usize {
    match Query::parse(query) {
        Ok(_) => panic!("{query:?} should not parse"),
        Err(e) => {
            assert!(!e.message.is_empty());
            e.pos
        }
    }
}

#[test]
fn or_and_precedence() {
    check("service=api or service=db and latency>1s", |r| {
        r.service == "api" || (r.service == "db" && r.latency_ms > 1000)
    });
    check("level=error and service=api or level=trace", |r| {
        (r.level == Level::Error && r.service == "api") || r.level == Level::Trace
    });
}

#[test]
fn not_binds_tightest() {
    check("not level>=warn and service=api or latency=0", |r| {
        (r.level < Level::Warn && r.service == "api") || r.latency_ms == 0
    });
    check("not not service=db", |r| r.service == "db");
    check("not not not service=db", |r| r.service != "db");
}

#[test]
fn parentheses() {
    check("(level>=warn or latency>2s) and not service=healthcheck", |r| {
        (r.level >= Level::Warn || r.latency_ms > 2000) && r.service != "healthcheck"
    });
    check("not (service=api or service=db)", |r| r.service != "api" && r.service != "db");
    check("((((service=api))))", |r| r.service == "api");
    check("(service=api)and(latency<1s)", |r| r.service == "api" && r.latency_ms < 1000);
    check("not(service=api or (level=info and not message~ok))", |r| {
        !(r.service == "api" || (r.level == Level::Info && !r.message.contains("ok")))
    });
}

#[test]
fn keywords_are_values_after_an_operator() {
    check("service=or", |r| r.service == "or");
    check("service=or or service=and", |r| r.service == "or");
    check("message~not and service!=or", |r| r.message.contains("not") && r.service != "or");
    check("message~and or message~\"not found\"", |r| {
        r.message.contains("and") || r.message.contains("not found")
    });
}

#[test]
fn existing_syntax_keeps_its_meaning() {
    check("level>=warn and service=api and latency>1.5s", |r| {
        r.level >= Level::Warn && r.service == "api" && r.latency_ms > 1500
    });
    check("latency<=250ms and level!=trace", |r| r.latency_ms <= 250 && r.level != Level::Trace);
    check("  message=ok  ", |r| r.message == "ok");
}

#[test]
fn error_positions() {
    assert_eq!(error_pos("service=api)"), 11);
    assert_eq!(error_pos("(service=api"), 12);
    assert_eq!(error_pos("(service=api   "), 15);
    assert_eq!(error_pos("()"), 1);
    assert_eq!(error_pos("service=api and ()"), 17);
    assert_eq!(error_pos("service=api or"), 14);
    assert_eq!(error_pos("not"), 3);
    assert_eq!(error_pos("not not   "), 10);
    assert_eq!(error_pos("service=api (level=info)"), 12);
    assert_eq!(error_pos("(service=api) service=db"), 14);
    assert_eq!(error_pos("((service=api)"), 14);
    assert_eq!(error_pos("(service=api))"), 13);
    assert_eq!(error_pos("service=(api)"), 8);
    assert_eq!(error_pos("not service"), 11);
    assert_eq!(error_pos("level>=warn and"), 15);
    assert_eq!(error_pos("level>=warn service=api"), 12);
}

#[test]
fn nesting_limit() {
    let ok = format!("{}service=api{}", "(".repeat(32), ")".repeat(32));
    check(&ok, |r| r.service == "api");
    let deep = format!("{}service=api{}", "(".repeat(33), ")".repeat(33));
    assert_eq!(error_pos(&deep), 32);
    let mixed = format!("{}service=api{}", "not (".repeat(40), ")".repeat(40));
    assert_eq!(error_pos(&mixed), 5 * 32 + 4);
    let flood = "(".repeat(1_000_000);
    assert_eq!(error_pos(&flood), 32);
}

#[test]
fn long_not_chain() {
    let even = format!("{}service=api", "not ".repeat(100_000));
    check(&even, |r| r.service == "api");
    let odd = format!("{}service=api", "not ".repeat(100_001));
    check(&odd, |r| r.service != "api");
}

#[test]
fn long_and_or_chains() {
    let all: Vec<String> = (0..100_000).map(|i| format!("latency!={}", i + 3000)).collect();
    check(&all.join(" and "), |_| true);
    let any: Vec<String> = (0..100_000).map(|i| format!("service=s{i}")).collect();
    let query = format!("{} or service=db", any.join(" or "));
    check(&query, |r| r.service == "db");
    let parsed = Query::parse(&query).unwrap();
    drop(parsed);
}
